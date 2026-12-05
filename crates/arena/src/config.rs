//! Typed arena configuration parsed from environment variables.
//!
//! Construction is deliberately infallible: a missing secret or an invalid
//! optional value must never prevent `arena --help`, the CLI, or unit tests
//! from building a configuration. Invalid values fall back to the documented
//! fail-safe default and emit a warning; [`ArenaConfig::validate`] is the
//! strict gate used by long-running services.
//!
//! The public object prefix is **fixed** to `arena/`. It is a contract with
//! the display repo, not a deployment knob, so an attempt to override
//! `S3_PUBLIC_PREFIX` is ignored with a warning.

use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;

/// The only allowed prefix for public/private/preview object keys.
pub const PUBLIC_PREFIX: &str = "arena/";

pub const DEFAULT_BIND: &str = "0.0.0.0:8080";
pub const DEFAULT_S3_REGION: &str = "auto";
pub const DEFAULT_S3_BUCKET: &str = "lmhub-cache";
pub const DEFAULT_MINIO_REGION: &str = "us-east-1";
pub const DEFAULT_MINIO_PRIVATE_BUCKET: &str = "lmhub-arena-private";
pub const DEFAULT_MINIO_PREVIEW_BUCKET: &str = "lmhub-arena-preview";
pub const DEFAULT_LLM_SOCKET: &str = "/run/arena/llm.sock";
pub const DEFAULT_LLM_SOCKET_VOLUME: &str = "arena-llm-sock";
/// Local export/download directory used by queue recovery and cancellation.
pub const DEFAULT_EXPORT_ROOT: &str = ".arena-exports";
pub const DEFAULT_MAX_CONCURRENT_RUNS: usize = 2;
pub const MAX_CONCURRENT_RUNS_CAP: usize = 64;
pub const DEFAULT_RUN_TIMEOUT_SECS: u64 = 900;
pub const DEFAULT_BUILD_TIMEOUT_SECS: u64 = 600;
/// Per-client sustained API request rate (public bearer-only path).
pub const DEFAULT_RATE_LIMIT_PER_MINUTE: u32 = 120;
/// Per-client API burst capacity.
pub const DEFAULT_RATE_LIMIT_BURST: u32 = 60;
pub const DEFAULT_SOURCE_MAX_BYTES: u64 = 100 * 1024 * 1024;
pub const DEFAULT_PREVIEW_MAX_BYTES: u64 = 200 * 1024 * 1024;
/// Per-run `/work` soft cap from the plan: 5 GiB, kill on exceed.
pub const DEFAULT_WORK_MAX_BYTES: u64 = 5 * 1024 * 1024 * 1024;
/// Agent command identity defaults (non-root).
pub const DEFAULT_AGENT_UID: u32 = 1001;
pub const DEFAULT_AGENT_GID: u32 = 1001;
pub const DEFAULT_RETENTION_PRIVATE_DAYS: u32 = 30;
pub const DEFAULT_RETENTION_PREVIEW_DAYS: u32 = 14;

/// A string whose value must never reach logs, Debug output or error text.
///
/// `Debug` is redacted; callers that genuinely need the value use
/// [`SecretString::expose`] at the boundary (HTTP client, SQL connection).
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString([redacted])")
    }
}

/// Connection settings for an S3-compatible store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3Config {
    pub endpoint: Option<String>,
    pub region: String,
    pub bucket: String,
    pub access_key_id: Option<String>,
    pub secret_access_key: Option<SecretString>,
    pub force_path_style: bool,
    /// Always [`PUBLIC_PREFIX`]; kept as a field so consumers cannot forget it.
    pub public_prefix: String,
}

/// MinIO settings for the private and preview buckets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinioConfig {
    pub endpoint: Option<String>,
    pub region: String,
    pub private_bucket: String,
    pub preview_bucket: String,
    pub access_key_id: Option<String>,
    pub secret_access_key: Option<SecretString>,
    pub force_path_style: bool,
}

/// Optional off-site backup target. Never used by the worker.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackupS3Config {
    pub endpoint: Option<String>,
    pub bucket: Option<String>,
    pub access_key_id: Option<String>,
    pub secret_access_key: Option<SecretString>,
}

/// Provider credentials (backend only). Workers get none of these.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderKeys {
    pub openai: Option<SecretString>,
    pub anthropic: Option<SecretString>,
    pub gemini: Option<SecretString>,
}

/// Full typed arena configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArenaConfig {
    /// Admin API base for the CLI (`ARENA_URL`), not the bind address.
    pub arena_url: Option<String>,
    pub arena_token: Option<SecretString>,
    pub database_url: Option<SecretString>,
    pub bind: SocketAddr,
    pub public_s3: S3Config,
    pub minio: MinioConfig,
    pub worker_image: Option<String>,
    pub llm_socket: PathBuf,
    pub llm_socket_volume: String,
    /// Local directory for recovered/downloaded worker exports.
    pub export_root: PathBuf,
    pub max_concurrent_runs: usize,
    pub run_timeout_secs: u64,
    pub build_timeout_secs: u64,
    /// Per-client sustained request rate for the bearer-only `/api/*` path.
    pub rate_limit_per_minute: u32,
    /// Per-client burst capacity for the bearer-only `/api/*` path.
    pub rate_limit_burst: u32,
    pub source_max_bytes: u64,
    pub preview_max_bytes: u64,
    /// Per-run `/work` soft cap; the worker cancels a run that exceeds it.
    pub work_max_bytes: u64,
    /// Unix UID/GID used for agent commands and workspace files. Never root.
    pub agent_uid: u32,
    pub agent_gid: u32,
    pub retention_private_days: u32,
    pub retention_preview_days: u32,
    pub webhook_secret: Option<SecretString>,
    pub backup_s3: BackupS3Config,
    pub provider_keys: ProviderKeys,
}

/// Configuration values that pass parsing but would break a service.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("public object prefix must be {PUBLIC_PREFIX:?}, got {0:?}")]
    InvalidPublicPrefix(String),
    #[error("bucket name {which} must not be empty")]
    EmptyBucket { which: &'static str },
    #[error("{0} must be greater than zero")]
    ZeroLimit(&'static str),
    #[error("{0} must not be 0 (agent commands must never run as root)")]
    ZeroIdentity(&'static str),
}

impl Default for ArenaConfig {
    fn default() -> Self {
        Self::from_map(&BTreeMap::new())
    }
}

impl ArenaConfig {
    /// Parse the process environment. Missing variables use defaults.
    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Parse a map. Exposed for tests and embedded deployments.
    pub fn from_map(map: &BTreeMap<String, String>) -> Self {
        Self::from_lookup(|name| map.get(name).cloned())
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let get = |name: &str| non_empty(lookup(name));
        let get_u64 = |name: &str, default: u64| match get(name) {
            None => default,
            Some(raw) => match raw.parse::<u64>() {
                Ok(0) => {
                    tracing::warn!("{name} is zero; using the fail-safe default {default}");
                    default
                }
                Ok(value) => value,
                Err(_) => {
                    tracing::warn!("{name} is not an unsigned integer; using default {default}");
                    default
                }
            },
        };
        let get_u32 = |name: &str, default: u32| {
            let value = get_u64(name, u64::from(default));
            u32::try_from(value).unwrap_or(default)
        };
        // Identity values must preserve a literal `0` so `validate()` can
        // reject it; silently replacing it with 1001 would hide a misconfigured
        // root-capable worker.
        let get_identity = |name: &str, default: u32| match get(name) {
            None => default,
            Some(raw) => match raw.parse::<u32>() {
                Ok(value) => value,
                Err(_) => {
                    tracing::warn!(
                        "{name} is not a 32-bit unsigned integer; using default {default}"
                    );
                    default
                }
            },
        };
        let get_bool = |name: &str, default: bool| match get(name) {
            None => default,
            Some(raw) => parse_bool(&raw).unwrap_or_else(|| {
                tracing::warn!("{name} is not a boolean; using default {default}");
                default
            }),
        };

        let bind = get("ARENA_BIND")
            .and_then(|raw| match raw.parse::<SocketAddr>() {
                Ok(addr) => Some(addr),
                Err(_) => {
                    tracing::warn!("ARENA_BIND is not a socket address; using {DEFAULT_BIND}");
                    None
                }
            })
            .unwrap_or_else(|| DEFAULT_BIND.parse().expect("default bind parses"));

        let public_prefix = match get("S3_PUBLIC_PREFIX") {
            Some(prefix) if prefix == PUBLIC_PREFIX => prefix,
            Some(_) => {
                tracing::warn!("S3_PUBLIC_PREFIX is fixed to {PUBLIC_PREFIX:?}; ignoring override");
                PUBLIC_PREFIX.to_string()
            }
            None => PUBLIC_PREFIX.to_string(),
        };

        let max_concurrent_runs = usize::try_from(get_u64(
            "MAX_CONCURRENT_RUNS",
            DEFAULT_MAX_CONCURRENT_RUNS as u64,
        ))
        .unwrap_or(DEFAULT_MAX_CONCURRENT_RUNS)
        .clamp(1, MAX_CONCURRENT_RUNS_CAP);

        Self {
            arena_url: get("ARENA_URL"),
            arena_token: get("ARENA_TOKEN").map(SecretString::new),
            database_url: get("DATABASE_URL").map(SecretString::new),
            bind,
            public_s3: S3Config {
                endpoint: get("S3_ENDPOINT"),
                region: get("S3_REGION").unwrap_or_else(|| DEFAULT_S3_REGION.to_string()),
                bucket: get("S3_BUCKET").unwrap_or_else(|| DEFAULT_S3_BUCKET.to_string()),
                access_key_id: get("S3_ACCESS_KEY_ID"),
                secret_access_key: get("S3_SECRET_ACCESS_KEY").map(SecretString::new),
                force_path_style: get_bool("S3_FORCE_PATH_STYLE", true),
                public_prefix,
            },
            minio: MinioConfig {
                endpoint: get("MINIO_ENDPOINT"),
                region: get("MINIO_REGION").unwrap_or_else(|| DEFAULT_MINIO_REGION.to_string()),
                private_bucket: get("MINIO_PRIVATE_BUCKET")
                    .unwrap_or_else(|| DEFAULT_MINIO_PRIVATE_BUCKET.to_string()),
                preview_bucket: get("MINIO_PREVIEW_BUCKET")
                    .unwrap_or_else(|| DEFAULT_MINIO_PREVIEW_BUCKET.to_string()),
                access_key_id: get("MINIO_ACCESS_KEY_ID"),
                secret_access_key: get("MINIO_SECRET_ACCESS_KEY").map(SecretString::new),
                force_path_style: get_bool("MINIO_FORCE_PATH_STYLE", true),
            },
            worker_image: get("WORKER_IMAGE"),
            llm_socket: get("ARENA_LLM_SOCKET")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_LLM_SOCKET)),
            llm_socket_volume: get("ARENA_LLM_SOCKET_VOLUME")
                .unwrap_or_else(|| DEFAULT_LLM_SOCKET_VOLUME.to_string()),
            export_root: get("ARENA_EXPORT_ROOT")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_EXPORT_ROOT)),
            max_concurrent_runs,
            run_timeout_secs: get_u64("RUN_TIMEOUT_SECS", DEFAULT_RUN_TIMEOUT_SECS),
            build_timeout_secs: get_u64("BUILD_TIMEOUT_SECS", DEFAULT_BUILD_TIMEOUT_SECS),
            rate_limit_per_minute: get_u32(
                "ARENA_RATE_LIMIT_PER_MINUTE",
                DEFAULT_RATE_LIMIT_PER_MINUTE,
            ),
            rate_limit_burst: get_u32("ARENA_RATE_LIMIT_BURST", DEFAULT_RATE_LIMIT_BURST),
            source_max_bytes: get_u64("SOURCE_MAX_BYTES", DEFAULT_SOURCE_MAX_BYTES),
            preview_max_bytes: get_u64("PREVIEW_MAX_BYTES", DEFAULT_PREVIEW_MAX_BYTES),
            work_max_bytes: get_u64("WORK_MAX_BYTES", DEFAULT_WORK_MAX_BYTES),
            agent_uid: get_identity("ARENA_AGENT_UID", DEFAULT_AGENT_UID),
            agent_gid: get_identity("ARENA_AGENT_GID", DEFAULT_AGENT_GID),
            retention_private_days: get_u32(
                "RETENTION_PRIVATE_DAYS",
                DEFAULT_RETENTION_PRIVATE_DAYS,
            ),
            retention_preview_days: get_u32(
                "RETENTION_PREVIEW_DAYS",
                DEFAULT_RETENTION_PREVIEW_DAYS,
            ),
            webhook_secret: get("ARENA_WEBHOOK_SECRET").map(SecretString::new),
            backup_s3: BackupS3Config {
                endpoint: get("BACKUP_S3_ENDPOINT"),
                bucket: get("BACKUP_S3_BUCKET"),
                access_key_id: get("BACKUP_S3_ACCESS_KEY_ID"),
                secret_access_key: get("BACKUP_S3_SECRET_ACCESS_KEY").map(SecretString::new),
            },
            provider_keys: ProviderKeys {
                openai: get("OPENAI_API_KEY").map(SecretString::new),
                anthropic: get("ANTHROPIC_API_KEY").map(SecretString::new),
                gemini: get("GEMINI_API_KEY").map(SecretString::new),
            },
        }
    }

    /// Strict validation for services; construction itself never fails.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.public_s3.public_prefix != PUBLIC_PREFIX {
            return Err(ConfigError::InvalidPublicPrefix(
                self.public_s3.public_prefix.clone(),
            ));
        }
        if self.public_s3.bucket.trim().is_empty() {
            return Err(ConfigError::EmptyBucket { which: "S3_BUCKET" });
        }
        if self.minio.private_bucket.trim().is_empty() {
            return Err(ConfigError::EmptyBucket {
                which: "MINIO_PRIVATE_BUCKET",
            });
        }
        if self.minio.preview_bucket.trim().is_empty() {
            return Err(ConfigError::EmptyBucket {
                which: "MINIO_PREVIEW_BUCKET",
            });
        }
        if self.max_concurrent_runs == 0 {
            return Err(ConfigError::ZeroLimit("MAX_CONCURRENT_RUNS"));
        }
        if self.run_timeout_secs == 0 {
            return Err(ConfigError::ZeroLimit("RUN_TIMEOUT_SECS"));
        }
        if self.build_timeout_secs == 0 {
            return Err(ConfigError::ZeroLimit("BUILD_TIMEOUT_SECS"));
        }
        if self.rate_limit_per_minute == 0 {
            return Err(ConfigError::ZeroLimit("ARENA_RATE_LIMIT_PER_MINUTE"));
        }
        if self.rate_limit_burst == 0 {
            return Err(ConfigError::ZeroLimit("ARENA_RATE_LIMIT_BURST"));
        }
        if self.source_max_bytes == 0 {
            return Err(ConfigError::ZeroLimit("SOURCE_MAX_BYTES"));
        }
        if self.preview_max_bytes == 0 {
            return Err(ConfigError::ZeroLimit("PREVIEW_MAX_BYTES"));
        }
        if self.work_max_bytes == 0 {
            return Err(ConfigError::ZeroLimit("WORK_MAX_BYTES"));
        }
        if self.agent_uid == 0 {
            return Err(ConfigError::ZeroIdentity("ARENA_AGENT_UID"));
        }
        if self.agent_gid == 0 {
            return Err(ConfigError::ZeroIdentity("ARENA_AGENT_GID"));
        }
        Ok(())
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.trim().is_empty())
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn empty_environment_yields_fail_safe_defaults() {
        let config = ArenaConfig::from_map(&BTreeMap::new());
        assert_eq!(config.bind, DEFAULT_BIND.parse().unwrap());
        assert_eq!(config.max_concurrent_runs, DEFAULT_MAX_CONCURRENT_RUNS);
        assert_eq!(config.run_timeout_secs, DEFAULT_RUN_TIMEOUT_SECS);
        assert_eq!(config.build_timeout_secs, DEFAULT_BUILD_TIMEOUT_SECS);
        assert_eq!(config.rate_limit_per_minute, DEFAULT_RATE_LIMIT_PER_MINUTE);
        assert_eq!(config.rate_limit_burst, DEFAULT_RATE_LIMIT_BURST);
        assert_eq!(config.source_max_bytes, DEFAULT_SOURCE_MAX_BYTES);
        assert_eq!(config.preview_max_bytes, DEFAULT_PREVIEW_MAX_BYTES);
        assert_eq!(config.work_max_bytes, DEFAULT_WORK_MAX_BYTES);
        assert_eq!(config.agent_uid, DEFAULT_AGENT_UID);
        assert_eq!(config.agent_gid, DEFAULT_AGENT_GID);
        assert_eq!(config.export_root, PathBuf::from(DEFAULT_EXPORT_ROOT));
        assert_eq!(
            config.retention_private_days,
            DEFAULT_RETENTION_PRIVATE_DAYS
        );
        assert_eq!(
            config.retention_preview_days,
            DEFAULT_RETENTION_PREVIEW_DAYS
        );
        assert_eq!(config.public_s3.bucket, DEFAULT_S3_BUCKET);
        assert_eq!(
            config.public_s3.public_prefix, PUBLIC_PREFIX,
            "the public prefix is never configurable"
        );
        assert_eq!(config.minio.private_bucket, DEFAULT_MINIO_PRIVATE_BUCKET);
        assert_eq!(config.minio.preview_bucket, DEFAULT_MINIO_PREVIEW_BUCKET);
        assert!(config.public_s3.force_path_style);
        assert!(config.minio.force_path_style);
        assert!(config.arena_token.is_none());
        assert!(config.database_url.is_none());
        assert!(config.minio.secret_access_key.is_none());
        assert!(config.provider_keys.openai.is_none());
        config.validate().unwrap();
    }

    #[test]
    fn parses_every_documented_environment_variable() {
        let config = ArenaConfig::from_map(&map(&[
            ("ARENA_URL", "https://arena.example.test"),
            ("ARENA_TOKEN", "token-value"),
            ("DATABASE_URL", "postgres://arena:pw@db:5432/lmhub_arena"),
            ("ARENA_BIND", "127.0.0.1:9999"),
            ("S3_ENDPOINT", "http://seaweedfs:8333"),
            ("S3_REGION", "auto"),
            ("S3_BUCKET", "lmhub-cache"),
            ("S3_ACCESS_KEY_ID", "s3-ak"),
            ("S3_SECRET_ACCESS_KEY", "s3-sk"),
            ("S3_FORCE_PATH_STYLE", "1"),
            ("S3_PUBLIC_PREFIX", "arena/"),
            ("MINIO_ENDPOINT", "http://minio:9000"),
            ("MINIO_REGION", "us-east-1"),
            ("MINIO_FORCE_PATH_STYLE", "1"),
            ("MINIO_PRIVATE_BUCKET", "lmhub-arena-private"),
            ("MINIO_PREVIEW_BUCKET", "lmhub-arena-preview"),
            ("MINIO_ACCESS_KEY_ID", "minio-ak"),
            ("MINIO_SECRET_ACCESS_KEY", "minio-sk"),
            ("WORKER_IMAGE", "ghcr.io/acme/arena@sha256:abc"),
            ("ARENA_LLM_SOCKET", "/run/arena/custom.sock"),
            ("ARENA_LLM_SOCKET_VOLUME", "custom-sock"),
            ("ARENA_EXPORT_ROOT", "/var/lib/arena-exports"),
            ("MAX_CONCURRENT_RUNS", "8"),
            ("RUN_TIMEOUT_SECS", "120"),
            ("BUILD_TIMEOUT_SECS", "60"),
            ("ARENA_RATE_LIMIT_PER_MINUTE", "30"),
            ("ARENA_RATE_LIMIT_BURST", "7"),
            ("SOURCE_MAX_BYTES", "1024"),
            ("PREVIEW_MAX_BYTES", "2048"),
            ("WORK_MAX_BYTES", "4096"),
            ("ARENA_AGENT_UID", "1002"),
            ("ARENA_AGENT_GID", "1003"),
            ("RETENTION_PRIVATE_DAYS", "3"),
            ("RETENTION_PREVIEW_DAYS", "4"),
            ("ARENA_WEBHOOK_SECRET", "webhook-secret"),
            ("BACKUP_S3_ENDPOINT", "http://backup:9000"),
            ("BACKUP_S3_BUCKET", "lmhub-backups"),
            ("BACKUP_S3_ACCESS_KEY_ID", "backup-ak"),
            ("BACKUP_S3_SECRET_ACCESS_KEY", "backup-sk"),
            ("OPENAI_API_KEY", "sk-openai"),
            ("ANTHROPIC_API_KEY", "sk-anthropic"),
            ("GEMINI_API_KEY", "sk-gemini"),
        ]));
        assert_eq!(
            config.arena_url.as_deref(),
            Some("https://arena.example.test")
        );
        assert_eq!(config.arena_token.as_ref().unwrap().expose(), "token-value");
        assert_eq!(config.bind, "127.0.0.1:9999".parse().unwrap());
        assert_eq!(
            config.public_s3.endpoint.as_deref(),
            Some("http://seaweedfs:8333")
        );
        assert_eq!(
            config
                .public_s3
                .secret_access_key
                .as_ref()
                .unwrap()
                .expose(),
            "s3-sk"
        );
        assert_eq!(config.minio.private_bucket, "lmhub-arena-private");
        assert_eq!(config.minio.preview_bucket, "lmhub-arena-preview");
        assert_eq!(
            config.worker_image.as_deref(),
            Some("ghcr.io/acme/arena@sha256:abc")
        );
        assert_eq!(config.llm_socket, PathBuf::from("/run/arena/custom.sock"));
        assert_eq!(config.llm_socket_volume, "custom-sock");
        assert_eq!(config.export_root, PathBuf::from("/var/lib/arena-exports"));
        assert_eq!(config.max_concurrent_runs, 8);
        assert_eq!(config.run_timeout_secs, 120);
        assert_eq!(config.build_timeout_secs, 60);
        assert_eq!(config.rate_limit_per_minute, 30);
        assert_eq!(config.rate_limit_burst, 7);
        assert_eq!(config.source_max_bytes, 1024);
        assert_eq!(config.preview_max_bytes, 2048);
        assert_eq!(config.work_max_bytes, 4096);
        assert_eq!(config.agent_uid, 1002);
        assert_eq!(config.agent_gid, 1003);
        assert_eq!(config.retention_private_days, 3);
        assert_eq!(config.retention_preview_days, 4);
        assert_eq!(
            config.webhook_secret.as_ref().unwrap().expose(),
            "webhook-secret"
        );
        assert_eq!(config.backup_s3.bucket.as_deref(), Some("lmhub-backups"));
        assert_eq!(
            config.provider_keys.openai.as_ref().unwrap().expose(),
            "sk-openai"
        );
        assert_eq!(
            config.provider_keys.anthropic.as_ref().unwrap().expose(),
            "sk-anthropic"
        );
        assert_eq!(
            config.provider_keys.gemini.as_ref().unwrap().expose(),
            "sk-gemini"
        );
        config.validate().unwrap();
    }

    #[test]
    fn invalid_values_fall_back_instead_of_failing_construction() {
        let config = ArenaConfig::from_map(&map(&[
            ("ARENA_BIND", "not-an-address"),
            ("MAX_CONCURRENT_RUNS", "0"),
            ("RUN_TIMEOUT_SECS", "abc"),
            ("BUILD_TIMEOUT_SECS", "0"),
            ("SOURCE_MAX_BYTES", "-1"),
            ("PREVIEW_MAX_BYTES", "0"),
            ("WORK_MAX_BYTES", "0"),
            ("S3_FORCE_PATH_STYLE", "maybe"),
            ("MINIO_FORCE_PATH_STYLE", "0"),
        ]));
        assert_eq!(config.bind, DEFAULT_BIND.parse().unwrap());
        assert_eq!(config.max_concurrent_runs, DEFAULT_MAX_CONCURRENT_RUNS);
        assert_eq!(config.run_timeout_secs, DEFAULT_RUN_TIMEOUT_SECS);
        assert_eq!(config.build_timeout_secs, DEFAULT_BUILD_TIMEOUT_SECS);
        assert_eq!(config.source_max_bytes, DEFAULT_SOURCE_MAX_BYTES);
        assert_eq!(config.preview_max_bytes, DEFAULT_PREVIEW_MAX_BYTES);
        assert_eq!(config.work_max_bytes, DEFAULT_WORK_MAX_BYTES);
        assert!(config.public_s3.force_path_style);
        assert!(!config.minio.force_path_style);
        config.validate().unwrap();
    }

    #[test]
    fn public_prefix_override_is_ignored() {
        let config = ArenaConfig::from_map(&map(&[("S3_PUBLIC_PREFIX", "public/")]));
        assert_eq!(config.public_s3.public_prefix, PUBLIC_PREFIX);
        config.validate().unwrap();
    }

    #[test]
    fn concurrency_is_clamped_to_a_safe_range() {
        let config = ArenaConfig::from_map(&map(&[("MAX_CONCURRENT_RUNS", "1000")]));
        assert_eq!(config.max_concurrent_runs, MAX_CONCURRENT_RUNS_CAP);
    }

    #[test]
    fn secrets_are_redacted_in_debug() {
        let config = ArenaConfig::from_map(&map(&[
            ("ARENA_TOKEN", "super-secret-token"),
            ("MINIO_SECRET_ACCESS_KEY", "super-secret-key"),
            ("OPENAI_API_KEY", "sk-very-secret"),
        ]));
        let debug = format!("{config:?}");
        assert!(!debug.contains("super-secret-token"));
        assert!(!debug.contains("super-secret-key"));
        assert!(!debug.contains("sk-very-secret"));
        assert!(debug.contains("redacted"));
    }

    #[test]
    fn validate_rejects_bad_constructed_values() {
        let mut config = ArenaConfig::default();
        config.public_s3.public_prefix = "public/".into();
        assert!(matches!(
            config.validate(),
            Err(ConfigError::InvalidPublicPrefix(_))
        ));

        let config = ArenaConfig {
            agent_uid: 0,
            ..ArenaConfig::default()
        };
        assert!(matches!(
            config.validate(),
            Err(ConfigError::ZeroIdentity("ARENA_AGENT_UID"))
        ));
        let config = ArenaConfig {
            agent_gid: 0,
            ..ArenaConfig::default()
        };
        assert!(matches!(
            config.validate(),
            Err(ConfigError::ZeroIdentity("ARENA_AGENT_GID"))
        ));

        let config = ArenaConfig::default();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn zero_agent_identity_is_parsed_then_rejected() {
        let config =
            ArenaConfig::from_map(&map(&[("ARENA_AGENT_UID", "0"), ("ARENA_AGENT_GID", "0")]));
        assert_eq!(config.agent_uid, 0);
        assert_eq!(config.agent_gid, 0);
        assert!(matches!(
            config.validate(),
            Err(ConfigError::ZeroIdentity("ARENA_AGENT_UID"))
        ));
    }
}
