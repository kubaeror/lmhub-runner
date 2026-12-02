//! Secret detection for worker artifacts.
//!
//! Two independent rules are applied to every artifact (text or binary):
//!
//! 1. **Registered secrets** from [`lmhub_core::redact`] (API keys/tokens
//!    stored by the backend, provider credentials, the run token). Detection
//!    reuses the exact scrubbing engine: if `scrub(text) != text`, the text
//!    contained a known secret.
//! 2. **Recognizable key shapes** (`sk-…`, `AKIA…`, GitHub/Slack tokens,
//!    PEM/PGP private keys). These catch values the backend never registered.
//!
//! Errors deliberately carry only a location and a category, never the
//! matched value: a secret-scan failure must be safe to log and return to the
//! admin API.

use std::path::{Path, PathBuf};

/// Recognizable credential shapes. Binary entries are scanned too, so the
/// matcher works on raw bytes; non-UTF-8 assets cannot hide an ASCII key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretKind {
    /// A value registered with [`lmhub_core::redact`].
    Registered,
    /// A well-known API-key shape.
    ApiKey(&'static str),
    /// A PEM/PGP private-key header.
    PrivateKey,
}

impl std::fmt::Display for SecretKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Registered => f.write_str("registered secret"),
            Self::ApiKey(label) => write!(f, "{label} key pattern"),
            Self::PrivateKey => f.write_str("private-key block"),
        }
    }
}

/// Patterns that identify credential-like values without knowing the secret.
/// Structured `sk-` prefixes are checked before the generic form.
pub const KEY_PATTERNS: &[(&str, &str)] = &[
    ("sk-ant-", "Anthropic"),
    ("sk-proj-", "OpenAI project"),
    ("sk-live-", "live API"),
    ("sk-test-", "test API"),
    ("sk-", "OpenAI-style"),
    ("AKIA", "AWS access-key"),
    ("ghp_", "GitHub"),
    ("github_pat_", "GitHub fine-grained"),
    ("xoxb-", "Slack bot"),
];

/// PEM/PGP private-key headers that must never appear in exported source.
pub const PRIVATE_KEY_MARKERS: &[&str] = &[
    "-----BEGIN PRIVATE KEY-----",
    "-----BEGIN RSA PRIVATE KEY-----",
    "-----BEGIN EC PRIVATE KEY-----",
    "-----BEGIN OPENSSH PRIVATE KEY-----",
    "-----BEGIN ENCRYPTED PRIVATE KEY-----",
    "-----BEGIN PGP PRIVATE KEY BLOCK-----",
];

/// Structured `sk-` prefixes that are meaningful on their own.
const STRUCTURED_SK_PREFIXES: &[&str] = &["sk-ant-", "sk-proj-", "sk-live-", "sk-test-"];

/// Detect a secret in one text blob. Returns the category only.
pub fn scan_text(text: &str) -> Option<SecretKind> {
    scan_bytes(text.as_bytes())
}

/// Detect a secret in raw bytes. Registered values are found through the
/// scrubbing engine; ASCII key shapes are matched byte-for-byte.
pub fn scan_bytes(bytes: &[u8]) -> Option<SecretKind> {
    let text = String::from_utf8_lossy(bytes);
    if lmhub_core::redact::scrub(&text) != text {
        return Some(SecretKind::Registered);
    }
    if PRIVATE_KEY_MARKERS
        .iter()
        .any(|marker| contains_bytes(bytes, marker.as_bytes()))
    {
        return Some(SecretKind::PrivateKey);
    }
    for (pattern, label) in KEY_PATTERNS {
        let found = match *pattern {
            "sk-ant-" | "sk-proj-" | "sk-live-" | "sk-test-" | "sk-" => {
                contains_key_prefixed_token(bytes, pattern)
            }
            "AKIA" => contains_exact_token(bytes, pattern, 16, |byte| {
                byte.is_ascii_uppercase() || byte.is_ascii_digit()
            }),
            "ghp_" => contains_exact_token(bytes, pattern, 36, |byte| byte.is_ascii_alphanumeric()),
            "xoxb-" => contains_slack_token(bytes),
            _ => contains_bytes(bytes, pattern.as_bytes()),
        };
        if found {
            return Some(SecretKind::ApiKey(label));
        }
    }
    None
}

/// Match an exact token-length run and require a non-alphanumeric delimiter
/// (or end-of-input) after it. For `AKIA`/`ghp_` the run stops at `-`/`_`, so
/// `AKIA…-` and `ghp_…_` still match while a longer alphanumeric suffix does
/// not.
fn contains_exact_token(
    haystack: &[u8],
    prefix: &str,
    expected_len: usize,
    allowed: impl Fn(u8) -> bool,
) -> bool {
    for_each_prefixed(haystack, prefix, |rest| {
        let run_len = rest.iter().take_while(|byte| allowed(**byte)).count();
        run_len == expected_len
            && rest
                .get(expected_len)
                .is_none_or(|byte| !byte.is_ascii_alphanumeric())
    })
}

fn contains_slack_token(haystack: &[u8]) -> bool {
    for_each_prefixed_run(haystack, "xoxb-", |run| {
        run.len() >= 20
            && run.contains(&b'-')
            && run
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
    })
}

fn for_each_prefixed_run(
    haystack: &[u8],
    prefix: &str,
    mut check: impl FnMut(&[u8]) -> bool,
) -> bool {
    for_each_prefixed(haystack, prefix, |rest| {
        let run_len = rest
            .iter()
            .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(**byte, b'-' | b'_'))
            .count();
        check(&rest[..run_len])
    })
}

fn for_each_prefixed(haystack: &[u8], prefix: &str, mut check: impl FnMut(&[u8]) -> bool) -> bool {
    let prefix = prefix.as_bytes();
    let mut offset = 0;
    while let Some(index) = find_bytes(&haystack[offset..], prefix) {
        let index = offset + index;
        let boundary = index == 0
            || !haystack[index - 1].is_ascii_alphanumeric() && haystack[index - 1] != b'_';
        if boundary && check(&haystack[index + prefix.len()..]) {
            return true;
        }
        offset = index + prefix.len();
    }
    false
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn contains_key_prefixed_token(haystack: &[u8], prefix: &str) -> bool {
    let prefix = prefix.as_bytes();
    let mut offset = 0;
    while let Some(index) = find_bytes(&haystack[offset..], prefix) {
        let index = offset + index;
        let boundary = index == 0
            || !haystack[index - 1].is_ascii_alphanumeric() && haystack[index - 1] != b'_';
        let rest = &haystack[index + prefix.len()..];
        let run = rest
            .iter()
            .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(**byte, b'-' | b'_'))
            .count();
        let structured = STRUCTURED_SK_PREFIXES
            .iter()
            .any(|candidate| candidate.as_bytes() == prefix);
        let minimum = if structured { 1 } else { 20 };
        if boundary && run >= minimum {
            return true;
        }
        offset = index + prefix.len();
    }
    false
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// A scan failure safe to log: no secret value is ever embedded.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum SecretScanError {
    #[error("secret scan: {kind} detected in {location}")]
    Detected { location: String, kind: SecretKind },
    #[error("secret scan could not read {path}: {detail}")]
    Io { path: PathBuf, detail: String },
}

/// Scan every entry of a (gzip) source tar, including binary entries.
///
/// Entry paths are included as *location labels* only when they are
/// themselves pattern-free; an attacker-controlled filename that looks like a
/// key is redacted from the error.
pub fn scan_source_tar(path: &Path) -> Result<(), SecretScanError> {
    scan_tar_entries(path, "source archive")
}

/// Scan a gzip tar with a caller-supplied archive label (e.g. `preview
/// archive`). Used at the publish boundary for every public tar.
pub fn scan_tar_entries(path: &Path, archive: &str) -> Result<(), SecretScanError> {
    let file = std::fs::File::open(path).map_err(|e| SecretScanError::Io {
        path: path.to_path_buf(),
        detail: e.to_string(),
    })?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive_reader = tar::Archive::new(decoder);
    let entries = archive_reader.entries().map_err(|e| SecretScanError::Io {
        path: path.to_path_buf(),
        detail: e.to_string(),
    })?;
    for entry in entries {
        let mut entry = entry.map_err(|e| SecretScanError::Io {
            path: path.to_path_buf(),
            detail: e.to_string(),
        })?;
        let label = entry
            .path()
            .map(|p| safe_label(&p.to_string_lossy()))
            .unwrap_or_else(|_| "<unreadable entry>".to_string());
        let mut bytes = Vec::new();
        if let Err(error) = std::io::Read::read_to_end(&mut entry, &mut bytes) {
            return Err(SecretScanError::Io {
                path: path.to_path_buf(),
                detail: format!("{archive} entry {label}: {error}"),
            });
        }
        if let Some(kind) = scan_bytes(&bytes) {
            return Err(SecretScanError::Detected {
                location: format!("{archive} entry {label}"),
                kind,
            });
        }
    }
    Ok(())
}

/// Scan an already-materialized text artifact.
pub fn scan_text_artifact(location: &str, text: &str) -> Result<(), SecretScanError> {
    match scan_text(text) {
        Some(kind) => Err(SecretScanError::Detected {
            location: location.to_string(),
            kind,
        }),
        None => Ok(()),
    }
}

/// Return the path for error messages only when it contains no credential
/// shape; otherwise a stable placeholder (never the raw name).
fn safe_label(path: &str) -> String {
    if safe_path_label(path) {
        path.to_string()
    } else {
        "<redacted path>".to_string()
    }
}

fn safe_path_label(path: &str) -> bool {
    scan_bytes(path.as_bytes()).is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_gzip_tar(path: &Path, entries: &[(&str, &[u8])]) {
        let file = std::fs::File::create(path).unwrap();
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for (name, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_path(name).unwrap();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append(&header, *data).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap();
    }

    #[test]
    fn detects_every_required_key_pattern() {
        for (value, expected) in [
            (
                concat!("sk-live-", "abc"),
                Some(SecretKind::ApiKey("live API")),
            ),
            (
                concat!("sk-ant-", "api03-abc"),
                Some(SecretKind::ApiKey("Anthropic")),
            ),
            (
                concat!("sk-proj-", "abcdefghijklmnopqrstuvwxyz"),
                Some(SecretKind::ApiKey("OpenAI project")),
            ),
            ("sk-test-abc", Some(SecretKind::ApiKey("test API"))),
            (
                concat!("sk-", "abcdefghijklmnopqrst"),
                Some(SecretKind::ApiKey("OpenAI-style")),
            ),
            (
                concat!("AKIA", "IOSFODNN7EXAMPLE"),
                Some(SecretKind::ApiKey("AWS access-key")),
            ),
            (
                concat!("AKIA", "IOSFODNN7EXAMPLE-"),
                Some(SecretKind::ApiKey("AWS access-key")),
            ),
            (
                concat!("ghp_", "abcdefghijklmnopqrstuvwxyz0123456789_"),
                Some(SecretKind::ApiKey("GitHub")),
            ),
            (
                concat!("ghp_", "abcdefghijklmnopqrstuvwxyz0123456789"),
                Some(SecretKind::ApiKey("GitHub")),
            ),
            (
                "github_pat_abc",
                Some(SecretKind::ApiKey("GitHub fine-grained")),
            ),
            (
                concat!(
                    "xoxb-",
                    "123456789012-123456789012-abcdefghijklmnopqrstuvwx"
                ),
                Some(SecretKind::ApiKey("Slack bot")),
            ),
            (
                "-----BEGIN PRIVATE KEY-----\nMIIE...",
                Some(SecretKind::PrivateKey),
            ),
            (
                "-----BEGIN RSA PRIVATE KEY-----\nMIIE...",
                Some(SecretKind::PrivateKey),
            ),
            (
                "-----BEGIN OPENSSH PRIVATE KEY-----\nb3Blbn...",
                Some(SecretKind::PrivateKey),
            ),
            ("ordinary source code", None),
            ("task-runner and disk-usage and risk-assessment", None),
            ("sk-learn is a course, not a key", None),
            ("sk-image is a prompt prefix", None),
            (concat!("AKIA", "IOSFODNN7EXAMPLElower"), None),
            (
                concat!("ghp_", "abcdefghijklmnopqrstuvwxyz0123456789extra"),
                None,
            ),
        ] {
            assert_eq!(scan_text(value), expected, "value {value:?}");
        }
    }

    #[test]
    fn random_binary_assets_do_not_false_positive_on_unanchored_prefixes() {
        let random = b"\x00\xff\x10AKIA12345\x00 panic-ghp_short\x00xoxb-123\x00\xfe";
        assert_eq!(scan_bytes(random), None, "short/unanchored prefixes");
    }

    #[test]
    fn detects_registered_secrets_without_returning_the_value() {
        lmhub_core::redact::register_extra("unit-secret-value-2f8c1d");
        let kind = scan_text("prefix unit-secret-value-2f8c1d suffix").unwrap();
        assert_eq!(kind, SecretKind::Registered);
        assert!(!kind.to_string().contains("unit-secret-value"));
    }

    #[test]
    fn source_tar_scan_reports_location_not_value() {
        let dir = tempfile::tempdir().unwrap();
        let tar_path = dir.path().join("source.tar.gz");
        write_gzip_tar(
            &tar_path,
            &[("src/leak.txt", b"token: sk-live-very-secret")],
        );
        let err = scan_source_tar(&tar_path).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("src/leak.txt"), "{message}");
        assert!(
            !message.contains(concat!("sk-live-", "very-secret")),
            "{message}"
        );
    }

    #[test]
    fn source_tar_scan_scans_binary_entries_too() {
        let dir = tempfile::tempdir().unwrap();
        let tar_path = dir.path().join("source.tar.gz");
        write_gzip_tar(
            &tar_path,
            &[("logo.bin", b"\x00\xffsk-abcdefghijklmnopqrst\x00")],
        );
        let err = scan_source_tar(&tar_path).unwrap_err();
        assert!(matches!(err, SecretScanError::Detected { .. }), "{err}");
    }

    #[test]
    fn source_tar_scan_fails_closed_on_entry_read_errors() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let tar_path = dir.path().join("truncated.tar.gz");
        let mut header = tar::Header::new_gnu();
        header.set_path("big.txt").unwrap();
        header.set_size(100);
        header.set_mode(0o644);
        header.set_cksum();
        let file = std::fs::File::create(&tar_path).unwrap();
        let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        encoder.write_all(header.as_bytes()).unwrap();
        encoder.write_all(b"0123456789").unwrap();
        encoder.finish().unwrap();

        let err = scan_source_tar(&tar_path).unwrap_err();
        assert!(matches!(err, SecretScanError::Io { .. }), "{err}");
    }

    #[test]
    fn credential_shaped_paths_with_delimiters_are_redacted() {
        assert!(!safe_path_label(concat!(
            "AKIA",
            "IOSFODNN7EXAMPLE-file.txt"
        )));
        assert!(!safe_path_label(concat!(
            "ghp_",
            "abcdefghijklmnopqrstuvwxyz0123456789_notes.txt"
        )));
        assert_eq!(
            safe_label(concat!("AKIA", "IOSFODNN7EXAMPLE-file.txt")),
            "<redacted path>"
        );
    }

    #[test]
    fn error_locations_redact_credential_shaped_paths() {
        let err = SecretScanError::Detected {
            location: safe_label(concat!("sk-live-", "in-filename.txt")),
            kind: SecretKind::Registered,
        };
        let message = err.to_string();
        assert!(message.contains("redacted path"), "{message}");
        assert!(!message.contains("sk-live"), "{message}");
    }
}
