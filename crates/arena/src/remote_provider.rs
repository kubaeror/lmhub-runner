//! Worker-side [`Provider`] that forwards every turn to the backend proxy.
//!
//! The worker has no TCP network and no provider credentials. `RemoteProvider`
//! speaks HTTP/1 over the read-only `/run/arena/llm.sock` mount, authenticating
//! with the scoped run token from the spec. It never exposes that token in
//! `Debug` output or error messages.

use crate::llm_proxy::{ErrorEnvelope, LLM_ROUTE};
use lmhub_core::{
    ChatRequest, ChatResponse, CoreError, ModelInfo, Provider, ProviderCaps, Result as CoreResult,
};
use std::fmt;
use std::path::PathBuf;
#[cfg(unix)]
use std::time::Duration;

/// Environment variable name reported by [`RemoteProvider`]. It is never read:
/// the proxy owns the real provider keys.
pub const API_KEY_ENV: &str = "ARENA_PROXY";

/// A provider whose upstream is the backend's Unix-socket LLM proxy.
pub struct RemoteProvider {
    socket: PathBuf,
    token: String,
    provider_id: String,
    display_name: String,
    caps: ProviderCaps,
}

impl RemoteProvider {
    /// Build a worker-side provider from the unlinked spec values.
    ///
    /// `model` supplies the display name (the model itself is not re-resolved
    /// in the worker); `caps` are derived from the spec's `ModelInfo`.
    pub fn new(
        socket: PathBuf,
        token: String,
        provider_id: String,
        model: ModelInfo,
        caps: ProviderCaps,
    ) -> Self {
        let display_name = if model.name.trim().is_empty() {
            provider_id.clone()
        } else {
            model.name
        };
        Self {
            socket,
            token,
            provider_id,
            display_name,
            caps,
        }
    }

    fn build_client(&self) -> CoreResult<reqwest::Client> {
        #[cfg(unix)]
        {
            reqwest::Client::builder()
                .unix_socket(self.socket.clone())
                // A hung upstream must not hold a worker turn forever. The
                // backend's own provider timeouts and the run deadline are
                // shorter in practice.
                .timeout(Duration::from_secs(15 * 60))
                .build()
                .map_err(|error| {
                    CoreError::Http(self.sanitize(format!("cannot build proxy client: {error}")))
                })
        }
        #[cfg(not(unix))]
        {
            Err(CoreError::Other(
                "the arena llm proxy requires a Unix domain socket".into(),
            ))
        }
    }

    fn sanitize(&self, message: String) -> String {
        if self.token.is_empty() {
            message
        } else {
            message.replace(&self.token, "[redacted]")
        }
    }
}

impl fmt::Debug for RemoteProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteProvider")
            .field("socket", &self.socket)
            .field("provider_id", &self.provider_id)
            .field("display_name", &self.display_name)
            .field("token", &"[redacted]")
            .field("caps", &self.caps)
            .finish()
    }
}

#[async_trait::async_trait]
impl Provider for RemoteProvider {
    fn id(&self) -> &str {
        &self.provider_id
    }

    fn display_name(&self) -> &str {
        &self.display_name
    }

    fn provider_type(&self) -> &str {
        // Keep the underlying provider identity from the spec; the transport
        // is the arena proxy, but downstream logs/metrics expect `openai`,
        // `anthropic`, etc.
        &self.provider_id
    }

    fn api_key_env(&self) -> &str {
        API_KEY_ENV
    }

    fn requires_credentials(&self) -> bool {
        false
    }

    fn caps(&self) -> ProviderCaps {
        self.caps
    }

    async fn list_models_api(&self) -> CoreResult<Option<Vec<String>>> {
        // The worker must not resolve models itself; the spec pins one.
        Ok(None)
    }

    async fn chat(&self, request: &ChatRequest) -> CoreResult<ChatResponse> {
        let body = serde_json::to_vec(request).map_err(|error| {
            CoreError::Parse(self.sanitize(format!("cannot serialize ChatRequest: {error}")))
        })?;
        let client = self.build_client()?;
        let response = client
            .post(format!("http://localhost{LLM_ROUTE}"))
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", self.token),
            )
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|error| {
                CoreError::Http(self.sanitize(format!("arena proxy request failed: {error}")))
            })?;

        let status = response.status();
        let bytes = response.bytes().await.map_err(|error| {
            CoreError::Http(self.sanitize(format!("cannot read the arena proxy response: {error}")))
        })?;

        if status.is_success() {
            return serde_json::from_slice::<ChatResponse>(&bytes).map_err(|error| {
                CoreError::Parse(self.sanitize(format!(
                    "arena proxy returned an invalid ChatResponse: {error}"
                )))
            });
        }

        Err(self.error_from_response(status, &bytes))
    }
}

impl RemoteProvider {
    fn error_from_response(&self, status: reqwest::StatusCode, bytes: &[u8]) -> CoreError {
        let parsed: Option<ErrorEnvelope> = serde_json::from_slice(bytes).ok();
        let (code, message) = match parsed {
            Some(envelope) => (envelope.error.code, envelope.error.message),
            None => (String::new(), format!("arena proxy returned HTTP {status}")),
        };
        let message = self.sanitize(message);
        match code.as_str() {
            "provider_api" => CoreError::Provider(message),
            // A concurrency slot timeout is a retryable upstream condition,
            // not a permanent proxy/client error: the next turn should back
            // off and retry instead of failing the run.
            "provider_busy" => CoreError::Transient {
                code: Some(503),
                retry_after_secs: Some(5),
                message,
            },
            "http_transport" => CoreError::Http(message),
            "missing_api_key" => CoreError::MissingApiKey(message),
            "response_parsing" => CoreError::Parse(message),
            "sandbox_violation" => CoreError::Sandbox(message),
            "sandbox_unavailable" => CoreError::SandboxUnavailable(message),
            "timeout" => CoreError::Timeout,
            "cancelled" => CoreError::Cancelled,
            "limit_exceeded" => CoreError::LimitExceeded(message),
            "io" => CoreError::Io(std::io::Error::other(message)),
            "other" => CoreError::Other(message),
            "" => CoreError::Http(message),
            // Proxy-only rejections (unauthorized, model_mismatch, budget…)
            // have no dedicated CoreError variant; keep the code visible while
            // preserving the stable `other` kind.
            _ => CoreError::Other(format!("{code}: {message}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> RemoteProvider {
        RemoteProvider::new(
            PathBuf::from("/run/arena/llm.sock"),
            "run-token".into(),
            "openai".into(),
            ModelInfo::bare("gpt-5.5"),
            ProviderCaps::default(),
        )
    }

    #[test]
    fn provider_busy_is_a_retryable_transient_error() {
        let error = provider().error_from_response(
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            br#"{"error":{"code":"provider_busy","message":"timed out waiting for a slot"}}"#,
        );
        match error {
            CoreError::Transient {
                code,
                retry_after_secs,
                message,
            } => {
                assert_eq!(code, Some(503));
                assert_eq!(retry_after_secs, Some(5));
                assert!(message.contains("timed out waiting for a slot"));
            }
            other => panic!("expected transient provider_busy, got {other:?}"),
        }
    }
}
