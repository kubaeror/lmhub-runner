//! Secret detection for worker artifacts.
//!
//! Two independent rules are applied to every text artifact:
//!
//! 1. **Registered secrets** from [`lmhub_core::redact`] (API keys/tokens
//!    stored by the backend, provider credentials, the run token). Detection
//!    reuses the exact scrubbing engine: if `scrub(text) != text`, the text
//!    contained a known secret.
//! 2. **Recognizable key shapes** (`sk-…`, `AKIA…`, GitHub/Slack tokens,
//!    PEM private keys). These catch values the backend never registered.
//!
//! Errors deliberately carry only a location and a category, never the
//! matched value: a secret-scan failure must be safe to log and return to the
//! admin API.

use std::path::{Path, PathBuf};

/// Guard rail for source archives: only text entries are pattern-scanned.
/// Binary entries are still validated for safe paths by the exporter, but a
/// random byte sequence is not a leaked credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretKind {
    /// A value registered with [`lmhub_core::redact`].
    Registered,
    /// A well-known API-key shape.
    ApiKey(&'static str),
    /// A PEM private-key header.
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
/// The longer `sk-ant-` prefix is checked before the generic `sk-`.
pub const KEY_PATTERNS: &[(&str, &str)] = &[
    ("sk-ant-", "Anthropic"),
    ("sk-", "OpenAI-style"),
    ("AKIA", "AWS access-key"),
    ("ghp_", "GitHub"),
    ("github_pat_", "GitHub fine-grained"),
    ("xoxb-", "Slack bot"),
];

/// PEM private-key header marker.
pub const PRIVATE_KEY_MARKER: &str = "-----BEGIN PRIVATE KEY-----";

/// Detect a secret in one text blob. Returns the category only.
pub fn scan_text(text: &str) -> Option<SecretKind> {
    if lmhub_core::redact::scrub(text) != text {
        return Some(SecretKind::Registered);
    }
    if text.contains(PRIVATE_KEY_MARKER) {
        return Some(SecretKind::PrivateKey);
    }
    for (pattern, label) in KEY_PATTERNS {
        let found = if *pattern == "sk-" || *pattern == "sk-ant-" {
            // `sk-` alone is far too broad for source code ("task-",
            // "risk-", "disk-"): require a token boundary and a key-shaped
            // first character after the prefix.
            contains_key_prefixed_token(text, pattern)
        } else {
            text.contains(pattern)
        };
        if found {
            return Some(SecretKind::ApiKey(label));
        }
    }
    None
}

fn contains_key_prefixed_token(text: &str, prefix: &str) -> bool {
    text.match_indices(prefix).any(|(index, _)| {
        let boundary = text[..index]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        let next = text[index + prefix.len()..].chars().next();
        boundary && next.is_some_and(|c| c.is_ascii_alphanumeric())
    })
}

/// A scan failure safe to log: no secret value is ever embedded.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum SecretScanError {
    #[error("secret scan: {kind} detected in {location}")]
    Detected { location: String, kind: SecretKind },
    #[error("secret scan could not read {path}: {detail}")]
    Io { path: PathBuf, detail: String },
}

/// Scan every text entry of a (gzip) source tar.
///
/// Entry paths are included as *location labels* only when they are
/// themselves pattern-free; an attacker-controlled filename that looks like a
/// key is redacted from the error.
pub fn scan_source_tar(path: &Path) -> Result<(), SecretScanError> {
    let file = std::fs::File::open(path).map_err(|e| SecretScanError::Io {
        path: path.to_path_buf(),
        detail: e.to_string(),
    })?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    let entries = archive.entries().map_err(|e| SecretScanError::Io {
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
        if std::io::Read::read_to_end(&mut entry, &mut bytes).is_err() {
            continue;
        }
        // Only textual files are scanned for secrets. Valid UTF-8 is a good
        // approximation; binary assets cannot leak a registered value in a
        // form `scrub` would recognize anyway.
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        if let Some(kind) = scan_text(&text) {
            return Err(SecretScanError::Detected {
                location: format!("source archive entry {label}"),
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
    if lmhub_core::redact::scrub(path) != path {
        return false;
    }
    if path.contains(PRIVATE_KEY_MARKER) {
        return false;
    }
    !KEY_PATTERNS.iter().any(|(pattern, _)| {
        if *pattern == "sk-" || *pattern == "sk-ant-" {
            contains_key_prefixed_token(path, pattern)
        } else {
            path.contains(pattern)
        }
    })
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
            (concat!("sk-live-", "abc"), Some(SecretKind::ApiKey("OpenAI-style"))),
            (concat!("sk-ant-", "api03-abc"), Some(SecretKind::ApiKey("Anthropic"))),
            (
                concat!("AKIA", "IOSFODNN7EXAMPLE"),
                Some(SecretKind::ApiKey("AWS access-key")),
            ),
            ("ghp_abcdef", Some(SecretKind::ApiKey("GitHub"))),
            (
                "github_pat_abc",
                Some(SecretKind::ApiKey("GitHub fine-grained")),
            ),
            ("xoxb-123-abc", Some(SecretKind::ApiKey("Slack bot"))),
            (
                "-----BEGIN PRIVATE KEY-----\nMIIE...",
                Some(SecretKind::PrivateKey),
            ),
            ("ordinary source code", None),
            ("task-runner and disk-usage and risk-assessment", None),
        ] {
            assert_eq!(scan_text(value), expected, "value {value:?}");
        }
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
        assert!(!message.contains(concat!("sk-live-", "very-secret")), "{message}");
    }

    #[test]
    fn source_tar_scan_skips_binary_entries() {
        let dir = tempfile::tempdir().unwrap();
        let tar_path = dir.path().join("source.tar.gz");
        write_gzip_tar(&tar_path, &[("logo.bin", b"\x00\x01\x02sk-\xff")]);
        assert!(scan_source_tar(&tar_path).is_ok());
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
