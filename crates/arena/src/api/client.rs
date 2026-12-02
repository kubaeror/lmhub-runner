//! HTTP client used by `arena create/status/cancel/retry/reindex`.
//!
//! The CLI never opens a database connection, a Docker socket or an S3 client:
//! it only speaks to `ARENA_URL` with `ARENA_TOKEN`. API errors are surfaced
//! with code, status and request id; the bearer token is never printed.

use super::routes::{
    ArenaDetail, CancelArenaResponse, CreateArenaRequest, CreateArenaResponse, ReindexResponse,
    RetryArenaResponse,
};
use crate::config::SecretString;
use serde::de::DeserializeOwned;
use std::time::Duration;

/// Default request timeout. Status polling is a loop of short requests.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Client configuration loaded from `ARENA_URL` + `ARENA_TOKEN`.
#[derive(Clone)]
pub struct ClientConfig {
    pub base_url: String,
    pub token: SecretString,
}

impl ClientConfig {
    pub fn from_env() -> Result<Self, ClientError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Deterministic constructor shared by tests and the env loader.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ClientError> {
        let base_url = lookup("ARENA_URL")
            .filter(|value| !value.trim().is_empty())
            .ok_or(ClientError::MissingConfig("ARENA_URL"))?;
        let token = lookup("ARENA_TOKEN")
            .filter(|value| !value.trim().is_empty())
            .ok_or(ClientError::MissingConfig("ARENA_TOKEN"))?;
        Ok(Self {
            base_url: normalize_base_url(&base_url)?,
            token: SecretString::new(token),
        })
    }
}

impl std::fmt::Debug for ClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientConfig")
            .field("base_url", &self.base_url)
            .field("token", &"[redacted]")
            .finish()
    }
}

/// Normalize a configured base URL.
///
/// A trailing slash is dropped and a trailing `/api` is accepted as a
/// convenience because operators often copy the API root from the docs. The
/// client always appends `/api/...` itself, so `https://host/api` and
/// `https://host` target the same routes.
pub fn normalize_base_url(raw: &str) -> Result<String, ClientError> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(ClientError::InvalidConfig(
            "ARENA_URL must not be empty".into(),
        ));
    }
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
        return Err(ClientError::InvalidConfig(
            "ARENA_URL must start with http:// or https://".into(),
        ));
    }
    let base = trimmed.strip_suffix("/api").unwrap_or(trimmed);
    Ok(base.trim_end_matches('/').to_string())
}

/// Errors returned by the CLI's API client.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("{0} is not set")]
    MissingConfig(&'static str),
    #[error("invalid client configuration: {0}")]
    InvalidConfig(String),
    #[error("arena API transport error: {0}")]
    Transport(String),
    #[error("arena API returned HTTP {status} {code}: {message}{request_id}")]
    Api {
        status: u16,
        code: String,
        message: String,
        /// Formatted ` (request …)` suffix; empty when the server omitted it.
        request_id: String,
    },
    #[error("arena API response could not be decoded: {0}")]
    Decode(String),
}

/// Thin JSON client for the admin API.
#[derive(Clone)]
pub struct ArenaClient {
    http: reqwest::Client,
    base_url: String,
    token: SecretString,
}

impl ArenaClient {
    pub fn new(base_url: &str, token: SecretString) -> Result<Self, ClientError> {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .user_agent("lmhub-runner-arena/0.1")
            .build()
            .map_err(|error| ClientError::InvalidConfig(error.to_string()))?;
        Ok(Self {
            http,
            base_url: normalize_base_url(base_url)?,
            token,
        })
    }

    pub fn from_config(config: &ClientConfig) -> Result<Self, ClientError> {
        Self::new(&config.base_url, config.token.clone())
    }

    /// `POST /api/arenas`
    pub async fn create_arena(
        &self,
        body: &CreateArenaRequest,
        idempotency_key: Option<&str>,
    ) -> Result<CreateArenaResponse, ClientError> {
        let mut request = self
            .http
            .post(format!("{}/api/arenas", self.base_url))
            .bearer_auth(self.token.expose())
            .json(body);
        if let Some(key) = idempotency_key {
            request = request.header("idempotency-key", key);
        }
        self.send(request).await
    }

    /// `GET /api/arenas/{id}`
    pub async fn arena(&self, id: &str) -> Result<ArenaDetail, ClientError> {
        let request = self
            .http
            .get(format!("{}/api/arenas/{id}", self.base_url))
            .bearer_auth(self.token.expose());
        self.send(request).await
    }

    /// `POST /api/arenas/{id}/cancel`
    pub async fn cancel_arena(&self, id: &str) -> Result<CancelArenaResponse, ClientError> {
        let request = self
            .http
            .post(format!("{}/api/arenas/{id}/cancel", self.base_url))
            .bearer_auth(self.token.expose());
        self.send(request).await
    }

    /// `POST /api/arenas/{id}/retry`
    pub async fn retry_arena(&self, id: &str) -> Result<RetryArenaResponse, ClientError> {
        let request = self
            .http
            .post(format!("{}/api/arenas/{id}/retry", self.base_url))
            .bearer_auth(self.token.expose());
        self.send(request).await
    }

    /// `POST /api/reindex`
    pub async fn reindex(&self, force: bool) -> Result<ReindexResponse, ClientError> {
        let request = self
            .http
            .post(format!("{}/api/reindex", self.base_url))
            .bearer_auth(self.token.expose())
            .json(&serde_json::json!({ "force": force }));
        self.send(request).await
    }

    async fn send<T: DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<T, ClientError> {
        let response = request
            .send()
            .await
            .map_err(|error| ClientError::Transport(error.to_string()))?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .map_err(|error| ClientError::Transport(error.to_string()))?;
        if !status.is_success() {
            return Err(parse_error(status.as_u16(), &bytes));
        }
        serde_json::from_slice(&bytes).map_err(|error| ClientError::Decode(error.to_string()))
    }
}

#[derive(Debug, serde::Deserialize)]
struct ErrorEnvelope {
    error: ErrorBody,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ErrorBody {
    code: String,
    message: String,
    #[serde(default)]
    request_id: Option<String>,
}

fn parse_error(status: u16, bytes: &[u8]) -> ClientError {
    match serde_json::from_slice::<ErrorEnvelope>(bytes) {
        Ok(envelope) => {
            let request_id = envelope
                .error
                .request_id
                .as_deref()
                .map(|id| format!(" (request {id})"))
                .unwrap_or_default();
            ClientError::Api {
                status,
                code: envelope.error.code,
                message: envelope.error.message,
                request_id,
            }
        }
        Err(_) => ClientError::Transport(format!("HTTP {status} with a non-JSON body")),
    }
}

/// Re-export the request builder method type for callers that build custom
/// requests (kept private to avoid leaking reqwest into the CLI surface).
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_urls_are_normalized() {
        assert_eq!(
            normalize_base_url("https://arena.test/").unwrap(),
            "https://arena.test"
        );
        assert_eq!(
            normalize_base_url("https://arena.test/api/").unwrap(),
            "https://arena.test"
        );
        assert_eq!(
            normalize_base_url("http://127.0.0.1:8080").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert!(normalize_base_url("arena.test").is_err());
        assert!(normalize_base_url("").is_err());
    }

    #[test]
    fn config_requires_both_environment_values() {
        let missing_url = ClientConfig::from_lookup(|name| match name {
            "ARENA_TOKEN" => Some("token".into()),
            _ => None,
        })
        .unwrap_err();
        assert!(matches!(
            missing_url,
            ClientError::MissingConfig("ARENA_URL")
        ));

        let missing_token = ClientConfig::from_lookup(|name| match name {
            "ARENA_URL" => Some("https://arena.test".into()),
            _ => None,
        })
        .unwrap_err();
        assert!(matches!(
            missing_token,
            ClientError::MissingConfig("ARENA_TOKEN")
        ));
    }

    #[test]
    fn config_debug_never_prints_the_token() {
        let config = ClientConfig {
            base_url: "https://arena.test".into(),
            token: SecretString::new("super-secret-token"),
        };
        let debug = format!("{config:?}");
        assert!(debug.contains("https://arena.test"));
        assert!(!debug.contains("super-secret-token"));
        assert!(debug.contains("redacted"));
    }

    #[test]
    fn api_error_envelopes_are_parsed_with_the_request_id() {
        let error = parse_error(
            422,
            br#"{"error":{"code":"invalid_request","message":"bad model","requestId":"req-1"}}"#,
        );
        match error {
            ClientError::Api {
                status,
                code,
                message,
                request_id,
            } => {
                assert_eq!(status, 422);
                assert_eq!(code, "invalid_request");
                assert_eq!(message, "bad model");
                assert!(request_id.contains("req-1"));
            }
            other => panic!("expected API error, got {other:?}"),
        }
    }

    #[test]
    fn non_json_errors_do_not_echo_the_body() {
        let error = parse_error(500, b"<html>oops</html>");
        let text = error.to_string();
        assert!(text.contains("HTTP 500"));
        assert!(!text.contains("oops"));
    }
}
