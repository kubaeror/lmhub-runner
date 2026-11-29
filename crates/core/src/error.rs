#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("provider API error: {0}")]
    Provider(String),
    /// Retryable upstream condition (429/5xx/transport). Classified by the
    /// HTTP layer; carries structured hints instead of prose-only errors.
    #[error("transient provider error: {message}")]
    Transient {
        code: Option<u16>,
        retry_after_secs: Option<u64>,
        message: String,
    },
    #[error("http transport error: {0}")]
    Http(String),
    #[error("missing API key environment variable `{0}`")]
    MissingApiKey(String),
    #[error("response parsing failed: {0}")]
    Parse(String),
    #[error("sandbox violation: {0}")]
    Sandbox(String),
    /// Sandbox infrastructure could not enforce anything for this call (e.g.
    /// the program does not exist). NOT a policy violation — failed tool
    /// counts must not be inflated by typos in `argv[0]`.
    #[error("sandbox unavailable: {0}")]
    SandboxUnavailable(String),
    #[error("operation timed out")]
    Timeout,
    #[error("operation cancelled")]
    Cancelled,
    #[error("limit exceeded: {0}")]
    LimitExceeded(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, CoreError>;

/// Stable machine-readable kind used in events and errors.log.
impl CoreError {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Provider(_) => "provider_api",
            Self::Transient { .. } => "provider_api",
            Self::Http(_) => "http_transport",
            Self::MissingApiKey(_) => "missing_api_key",
            Self::Parse(_) => "response_parsing",
            Self::Sandbox(_) => "sandbox_violation",
            Self::SandboxUnavailable(_) => "sandbox_unavailable",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::LimitExceeded(_) => "limit_exceeded",
            Self::Io(_) => "io",
            Self::Other(_) => "other",
        }
    }
}

/// UTC timestamp formatted for logs/events.
pub fn now_ts() -> String {
    const RFC3339_MILLIS: jiff::fmt::temporal::DateTimePrinter =
        jiff::fmt::temporal::DateTimePrinter::new().precision(Some(3));
    RFC3339_MILLIS.timestamp_to_string(&jiff::Timestamp::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_ts_is_rfc3339_utc_millis() {
        let ts = now_ts();
        assert_eq!(ts.len(), 24, "{ts}");
        assert!(ts.ends_with('Z'), "{ts}");
        assert_eq!(&ts[19..20], ".", "{ts}");
        assert!(ts.parse::<jiff::Timestamp>().is_ok(), "{ts}");
    }
}
