//! Object-store clients for the three arena buckets.
//!
//! - **public** — SeaweedFS `lmhub-cache` (the display repo reads it);
//! - **private** — MinIO `lmhub-arena-private` (source/logs/statistics);
//! - **preview** — MinIO `lmhub-arena-preview` (compiled static output).
//!
//! Every client enforces the same `arena/` key prefix. The public guard is a
//! hard security boundary (never write `catalog/…`); private and preview use
//! the stricter shared guard so the three layouts cannot drift.
//!
//! [`MemoryStore`] is a deterministic in-memory fake. Batch 1 tests never hit
//! a live endpoint; production code uses [`S3Store`].

use crate::config::{ArenaConfig, SecretString};
use crate::types::model_slug;
use async_trait::async_trait;
use aws_sdk_s3::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::Client;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// Key prefix shared by all three buckets. Re-exported from config so there is
/// exactly one definition.
pub const PUBLIC_PREFIX: &str = crate::config::PUBLIC_PREFIX;

/// Minimal async object-store surface used by the arena.
#[async_trait]
pub trait ArenaStore: Send + Sync {
    /// Store (or replace) an object.
    async fn put(
        &self,
        key: &str,
        bytes: Vec<u8>,
        content_type: Option<&str>,
    ) -> Result<(), StoreError>;

    /// Fetch an object; `None` when the key does not exist.
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError>;

    /// Fetch an object only when it fits within `max_bytes`.
    ///
    /// This must bound the read itself, not just the buffered result: S3 has to
    /// reject an oversized `Content-Length` before collecting the body and
    /// defensively cap the stream as well. Implementations return
    /// [`StoreError::TooLarge`] without exposing the full key.
    async fn get_bounded(&self, key: &str, max_bytes: usize)
        -> Result<Option<Vec<u8>>, StoreError>;

    /// Delete an object. Deleting a missing key is not an error (S3 semantics).
    async fn delete(&self, key: &str) -> Result<(), StoreError>;

    /// List keys below `prefix`, sorted lexicographically.
    async fn list_prefix(&self, prefix: &str) -> Result<Vec<String>, StoreError>;

    /// Cheap bucket liveness probe used by `/api/health`.
    ///
    /// The default walks the listing API; production S3 overrides it with a
    /// `HeadBucket` call so health never paginates a large bucket.
    async fn health(&self) -> Result<(), StoreError> {
        self.list_prefix(PUBLIC_PREFIX).await.map(|_| ())
    }
}

/// The three stores wired from configuration.
#[derive(Clone)]
pub struct ArenaStores {
    pub public: Arc<dyn ArenaStore>,
    pub private: Arc<dyn ArenaStore>,
    pub preview: Arc<dyn ArenaStore>,
}

impl ArenaStores {
    /// Build real S3 clients from typed configuration.
    pub fn from_config(config: &ArenaConfig) -> Self {
        let public = S3Store::from_settings(S3Settings {
            endpoint: config.public_s3.endpoint.clone(),
            region: config.public_s3.region.clone(),
            bucket: config.public_s3.bucket.clone(),
            access_key_id: config.public_s3.access_key_id.clone(),
            secret_access_key: config.public_s3.secret_access_key.clone(),
            force_path_style: config.public_s3.force_path_style,
        });
        let private = S3Store::from_settings(S3Settings {
            endpoint: config.minio.endpoint.clone(),
            region: config.minio.region.clone(),
            bucket: config.minio.private_bucket.clone(),
            access_key_id: config.minio.access_key_id.clone(),
            secret_access_key: config.minio.secret_access_key.clone(),
            force_path_style: config.minio.force_path_style,
        });
        let preview = S3Store::from_settings(S3Settings {
            endpoint: config.minio.endpoint.clone(),
            region: config.minio.region.clone(),
            bucket: config.minio.preview_bucket.clone(),
            access_key_id: config.minio.access_key_id.clone(),
            secret_access_key: config.minio.secret_access_key.clone(),
            force_path_style: config.minio.force_path_style,
        });
        Self {
            public: Arc::new(public),
            private: Arc::new(private),
            preview: Arc::new(preview),
        }
    }

    /// Three independent in-memory stores for tests and dry runs.
    pub fn in_memory() -> Self {
        Self {
            public: Arc::new(MemoryStore::new()),
            private: Arc::new(MemoryStore::new()),
            preview: Arc::new(MemoryStore::new()),
        }
    }
}

/// Connection settings for one S3-compatible bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3Settings {
    pub endpoint: Option<String>,
    pub region: String,
    pub bucket: String,
    pub access_key_id: Option<String>,
    /// Redacted in `Debug`; exposed only when building the SDK client.
    pub secret_access_key: Option<SecretString>,
    pub force_path_style: bool,
}

/// Production client backed by `aws-sdk-s3`.
///
/// Missing credentials do not fail construction: the client is still valid
/// for local tooling that never performs a request, and credential errors
/// surface at call time instead of preventing `arena --help`.
pub struct S3Store {
    client: Client,
    bucket: String,
}

impl S3Store {
    pub fn from_settings(settings: S3Settings) -> Self {
        let mut builder = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(settings.region))
            .force_path_style(settings.force_path_style);
        if let Some(endpoint) = settings.endpoint {
            builder = builder.endpoint_url(endpoint);
        }
        if let (Some(access_key_id), Some(secret_access_key)) =
            (settings.access_key_id, settings.secret_access_key)
        {
            builder = builder.credentials_provider(Credentials::new(
                access_key_id,
                secret_access_key.expose().to_string(),
                None,
                None,
                "lmhub-arena",
            ));
        }
        Self {
            client: Client::from_conf(builder.build()),
            bucket: settings.bucket,
        }
    }

    pub fn bucket(&self) -> &str {
        &self.bucket
    }
}

#[async_trait]
impl ArenaStore for S3Store {
    async fn put(
        &self,
        key: &str,
        bytes: Vec<u8>,
        content_type: Option<&str>,
    ) -> Result<(), StoreError> {
        validate_key(key)?;
        let body = ByteStream::from(bytes);
        let mut request = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .body(body);
        if let Some(content_type) = content_type {
            request = request.content_type(content_type);
        }
        request.send().await.map_err(|err| StoreError::Backend {
            operation: "put_object",
            key: key.to_string(),
            message: err.to_string(),
        })?;
        Ok(())
    }

    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        validate_key(key)?;
        match self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
        {
            Ok(output) => {
                let data = output
                    .body
                    .collect()
                    .await
                    .map_err(|err| StoreError::Backend {
                        operation: "get_object body",
                        key: key.to_string(),
                        message: err.to_string(),
                    })?;
                Ok(Some(data.into_bytes().to_vec()))
            }
            Err(err) => {
                if err
                    .as_service_error()
                    .map(|service| service.is_no_such_key())
                    .unwrap_or(false)
                {
                    Ok(None)
                } else {
                    Err(StoreError::Backend {
                        operation: "get_object",
                        key: key.to_string(),
                        message: err.to_string(),
                    })
                }
            }
        }
    }

    async fn get_bounded(
        &self,
        key: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        use tokio::io::AsyncReadExt as _;

        validate_key(key)?;
        match self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
        {
            Ok(output) => {
                // Reject before touching the body when S3 reports an oversized
                // object; the stream cap below covers a missing/incorrect
                // Content-Length as well.
                if output
                    .content_length()
                    .is_some_and(|length| length >= 0 && length as u64 > max_bytes as u64)
                {
                    return Err(StoreError::TooLarge {
                        key: key.to_string(),
                        max_bytes,
                    });
                }
                let mut reader = output.body.into_async_read().take(max_bytes as u64 + 1);
                let mut data = Vec::new();
                reader
                    .read_to_end(&mut data)
                    .await
                    .map_err(|err| StoreError::Backend {
                        operation: "get_object body",
                        key: key.to_string(),
                        message: err.to_string(),
                    })?;
                if data.len() > max_bytes {
                    return Err(StoreError::TooLarge {
                        key: key.to_string(),
                        max_bytes,
                    });
                }
                Ok(Some(data))
            }
            Err(err) => {
                if err
                    .as_service_error()
                    .map(|service| service.is_no_such_key())
                    .unwrap_or(false)
                {
                    Ok(None)
                } else {
                    Err(StoreError::Backend {
                        operation: "get_object",
                        key: key.to_string(),
                        message: err.to_string(),
                    })
                }
            }
        }
    }

    async fn delete(&self, key: &str) -> Result<(), StoreError> {
        validate_key(key)?;
        self.client
            .delete_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map_err(|err| StoreError::Backend {
                operation: "delete_object",
                key: key.to_string(),
                message: err.to_string(),
            })?;
        Ok(())
    }

    async fn list_prefix(&self, prefix: &str) -> Result<Vec<String>, StoreError> {
        validate_prefix(prefix)?;
        let mut keys = Vec::new();
        let mut continuation: Option<String> = None;
        loop {
            let mut request = self
                .client
                .list_objects_v2()
                .bucket(&self.bucket)
                .prefix(prefix);
            if let Some(token) = &continuation {
                request = request.continuation_token(token);
            }
            let output = request.send().await.map_err(|err| StoreError::Backend {
                operation: "list_objects_v2",
                key: prefix.to_string(),
                message: err.to_string(),
            })?;
            keys.extend(
                output
                    .contents()
                    .iter()
                    .filter_map(|object| object.key().map(str::to_string)),
            );
            if output.is_truncated().unwrap_or(false) {
                continuation = output.next_continuation_token().map(str::to_string);
                if continuation.is_none() {
                    break;
                }
            } else {
                break;
            }
        }
        keys.sort();
        Ok(keys)
    }

    /// `HeadBucket` is the only S3 call that tests the endpoint, credentials
    /// and bucket without reading or listing anything.
    async fn health(&self) -> Result<(), StoreError> {
        self.client
            .head_bucket()
            .bucket(&self.bucket)
            .send()
            .await
            .map(|_| ())
            .map_err(|err| StoreError::Backend {
                operation: "head_bucket",
                key: self.bucket.clone(),
                message: err.to_string(),
            })
    }
}

/// Deterministic in-memory fake with the same prefix guard as production.
#[derive(Debug, Default)]
pub struct MemoryStore {
    objects: Mutex<BTreeMap<String, Vec<u8>>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of stored objects (test helper).
    pub fn len(&self) -> usize {
        self.objects.lock().expect("memory store mutex").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[async_trait]
impl ArenaStore for MemoryStore {
    async fn put(
        &self,
        key: &str,
        bytes: Vec<u8>,
        _content_type: Option<&str>,
    ) -> Result<(), StoreError> {
        validate_key(key)?;
        self.objects
            .lock()
            .expect("memory store mutex")
            .insert(key.to_string(), bytes);
        Ok(())
    }

    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        validate_key(key)?;
        Ok(self
            .objects
            .lock()
            .expect("memory store mutex")
            .get(key)
            .cloned())
    }

    async fn get_bounded(
        &self,
        key: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        validate_key(key)?;
        let objects = self.objects.lock().expect("memory store mutex");
        match objects.get(key) {
            None => Ok(None),
            Some(bytes) if bytes.len() > max_bytes => Err(StoreError::TooLarge {
                key: key.to_string(),
                max_bytes,
            }),
            Some(bytes) => Ok(Some(bytes.clone())),
        }
    }

    async fn delete(&self, key: &str) -> Result<(), StoreError> {
        validate_key(key)?;
        self.objects.lock().expect("memory store mutex").remove(key);
        Ok(())
    }

    async fn list_prefix(&self, prefix: &str) -> Result<Vec<String>, StoreError> {
        validate_prefix(prefix)?;
        let objects = self.objects.lock().expect("memory store mutex");
        Ok(objects
            .keys()
            .filter(|key| key.starts_with(prefix))
            .cloned()
            .collect())
    }
}

/// Errors from any store implementation.
///
/// `Display` deliberately prints only the key's final segment: full private
/// object keys must not reach API error logs or diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    InvalidKey {
        key: String,
    },
    InvalidPrefix {
        key: String,
    },
    TooLarge {
        key: String,
        max_bytes: usize,
    },
    Backend {
        operation: &'static str,
        key: String,
        message: String,
    },
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidKey { key } => write!(
                f,
                "invalid object key {:?}: keys must start with {PUBLIC_PREFIX:?} and be relative",
                short_key(key)
            ),
            Self::InvalidPrefix { key } => write!(
                f,
                "invalid list prefix {:?}: prefixes must start with {PUBLIC_PREFIX:?}",
                short_key(key)
            ),
            Self::TooLarge { key, max_bytes } => write!(
                f,
                "object {:?} exceeds the {max_bytes}-byte read cap",
                short_key(key)
            ),
            Self::Backend {
                operation,
                key,
                message,
            } => write!(
                f,
                "s3 {operation} failed for {:?}: {message}",
                short_key(key)
            ),
        }
    }
}

impl std::error::Error for StoreError {}

/// Last path segment, which is enough to identify the artifact in a log.
fn short_key(key: &str) -> &str {
    key.rsplit('/')
        .next()
        .filter(|segment| !segment.is_empty())
        .unwrap_or("object")
}

/// Public guard: only `arena/`-prefixed, relative, non-empty object keys.
pub fn validate_key(key: &str) -> Result<(), StoreError> {
    if !key.starts_with(PUBLIC_PREFIX)
        || key.len() == PUBLIC_PREFIX.len()
        || key.contains('\0')
        || key.contains("//")
        || key
            .split('/')
            .any(|segment| segment == "." || segment == "..")
    {
        return Err(StoreError::InvalidKey {
            key: key.to_string(),
        });
    }
    Ok(())
}

/// List prefixes may be exactly `arena/` or any deeper path below it.
pub fn validate_prefix(prefix: &str) -> Result<(), StoreError> {
    if !prefix.starts_with(PUBLIC_PREFIX)
        || prefix.contains('\0')
        || prefix.contains("//")
        || prefix
            .split('/')
            .any(|segment| segment == "." || segment == "..")
    {
        return Err(StoreError::InvalidPrefix {
            key: prefix.to_string(),
        });
    }
    Ok(())
}

/// Object key for one run artifact: `arena/<runId>/<dir>/<file>`.
///
/// `dir` is the raw `provider/model` path (slashes preserved); callers must
/// use [`model_slug`] only for URL segments, never for storage keys.
pub fn run_object_key(run_id: &str, dir: &str, file: &str) -> String {
    format!("{PUBLIC_PREFIX}{run_id}/{dir}/{file}")
}

/// `arena/<runId>/<slug>/<file>` for display/URL use.
pub fn run_object_key_slug(run_id: &str, dir: &str, file: &str) -> String {
    run_object_key(run_id, &model_slug(dir), file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn memory_store_round_trips() {
        let store = MemoryStore::new();
        store
            .put(
                "arena/run_2026-12-01T12-00-00-000Z/openai/gpt-5.5/result.json",
                b"{}".to_vec(),
                Some("application/json"),
            )
            .await
            .unwrap();
        assert_eq!(store.len(), 1);
        assert_eq!(
            store
                .get("arena/run_2026-12-01T12-00-00-000Z/openai/gpt-5.5/result.json")
                .await
                .unwrap(),
            Some(b"{}".to_vec())
        );
        assert_eq!(
            store.list_prefix("arena/").await.unwrap(),
            vec!["arena/run_2026-12-01T12-00-00-000Z/openai/gpt-5.5/result.json"]
        );
        store
            .delete("arena/run_2026-12-01T12-00-00-000Z/openai/gpt-5.5/result.json")
            .await
            .unwrap();
        assert!(store.is_empty());
        assert_eq!(
            store
                .get("arena/run_2026-12-01T12-00-00-000Z/openai/gpt-5.5/result.json")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn memory_store_bounded_read_enforces_the_exact_cap() {
        let store = MemoryStore::new();
        let key = "arena/run_2026-12-01T12-00-00-000Z/openai/gpt-5.5/build.log";
        store.put(key, vec![b'x'; 8], None).await.unwrap();
        assert_eq!(
            store.get_bounded(key, 8).await.unwrap(),
            Some(vec![b'x'; 8])
        );
        assert!(matches!(
            store.get_bounded(key, 7).await,
            Err(StoreError::TooLarge { max_bytes: 7, .. })
        ));
        assert_eq!(
            store
                .get_bounded(
                    "arena/run_2026-12-01T12-00-00-000Z/openai/gpt-5.5/missing.log",
                    8
                )
                .await
                .unwrap(),
            None
        );
        // The legacy unbounded read still works for other callers.
        assert_eq!(store.get(key).await.unwrap(), Some(vec![b'x'; 8]));
    }

    #[test]
    fn store_errors_never_print_the_full_private_key() {
        let key = "arena/private-run/openai/gpt-5.5/artifact-manifest.json";
        let backend = StoreError::Backend {
            operation: "get_object",
            key: key.into(),
            message: "timeout".into(),
        };
        let too_large = StoreError::TooLarge {
            key: key.into(),
            max_bytes: 2 * 1024 * 1024,
        };
        for error in [backend, too_large] {
            let text = error.to_string();
            assert!(text.contains("artifact-manifest.json"), "{text}");
            assert!(!text.contains("arena/private-run"), "{text}");
        }
    }

    #[test]
    fn key_guard_rejects_non_arena_and_unsafe_keys() {
        assert!(validate_key("arena/index.json").is_ok());
        assert!(validate_key("arena/run/dir/result.json").is_ok());
        for key in [
            "catalog/catalog.json",
            "arena",
            "arena/",
            "/arena/index.json",
            "arena/../index.json",
            "arena/./index.json",
            "arena//index.json",
            "ARENA/index.json",
            "arena/index.json\0",
        ] {
            assert!(validate_key(key).is_err(), "{key:?} must be rejected");
        }
    }

    #[test]
    fn list_prefix_guard_allows_arena_root_but_not_other_roots() {
        assert!(validate_prefix("arena/").is_ok());
        assert!(validate_prefix("arena/run/").is_ok());
        assert!(validate_prefix("catalog/").is_err());
        assert!(validate_prefix("arena").is_err());
    }

    #[test]
    fn object_key_helpers_keep_raw_dir_or_slug_it() {
        assert_eq!(
            run_object_key(
                "run_2026-12-01T12-00-00-000Z",
                "openai/gpt-5.5",
                "result.json"
            ),
            "arena/run_2026-12-01T12-00-00-000Z/openai/gpt-5.5/result.json"
        );
        assert_eq!(
            run_object_key_slug(
                "run_2026-12-01T12-00-00-000Z",
                "openai/gpt-5.5",
                "result.json"
            ),
            "arena/run_2026-12-01T12-00-00-000Z/openai~gpt-5.5/result.json"
        );
    }

    #[test]
    fn settings_debug_redacts_the_secret_key() {
        let settings = S3Settings {
            endpoint: Some("http://seaweedfs:8333".into()),
            region: "auto".into(),
            bucket: "lmhub-cache".into(),
            access_key_id: Some("public-ak".into()),
            secret_access_key: Some(SecretString::new("super-secret-s3-key")),
            force_path_style: true,
        };
        let debug = format!("{settings:?}");
        assert!(!debug.contains("super-secret-s3-key"));
        assert!(debug.contains("redacted"));
    }
}
