//! Task definitions and prompt rendering.
//!
//! A task is a hand-authored TOML file plus a Markdown template in
//! `arena/tasks/`. The loader validates the TOML, renders the exact
//! `package.json` into the template, and hashes the **rendered** prompt.
//! That hash is the public benchmark identifier: editing prose or a pinned
//! version changes it, so a published result can always be traced to the
//! prompt that produced it.
//!
//! Prompts must never contain a semver range. [`TaskSpec::validate`] rejects
//! ranges at load time; the offline store is seeded from the same exact pins.

use crate::types::{TaskSpec, TaskSpecError};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Placeholder replaced by the task's exact `package.json` block.
pub const PACKAGE_JSON_PLACEHOLDER: &str = "{{package_json}}";

/// A validated task with its rendered prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedTask {
    pub spec: TaskSpec,
    /// Exact package.json rendered into the prompt.
    pub package_json: String,
    /// Raw Markdown template (with the placeholder).
    pub template: String,
    /// Rendered prompt sent to the model.
    pub prompt: String,
    /// Lowercase hex SHA-256 of `prompt` bytes.
    pub prompt_sha256: String,
}

/// Load `<tasks_dir>/<id>.toml` and `<tasks_dir>/<id>.md`.
pub fn load_task(tasks_dir: &Path, id: &str) -> Result<LoadedTask, TaskError> {
    validate_task_id(id)?;
    let toml_path = tasks_dir.join(format!("{id}.toml"));
    let md_path = tasks_dir.join(format!("{id}.md"));
    let spec_toml = std::fs::read_to_string(&toml_path).map_err(|source| TaskError::Read {
        path: toml_path,
        source,
    })?;
    let template = std::fs::read_to_string(&md_path).map_err(|source| TaskError::Read {
        path: md_path,
        source,
    })?;
    load_task_from_parts(id, &spec_toml, &template)
}

/// Parse, validate and render a task from strings (used by tests and tools).
pub fn load_task_from_parts(
    id: &str,
    spec_toml: &str,
    template: &str,
) -> Result<LoadedTask, TaskError> {
    let spec: TaskSpec = toml::from_str(spec_toml).map_err(|source| TaskError::Parse {
        id: id.to_string(),
        source,
    })?;
    spec.validate().map_err(TaskError::Invalid)?;
    if spec.id != id {
        return Err(TaskError::IdMismatch {
            expected: id.to_string(),
            actual: spec.id,
        });
    }
    let package_json = spec.package_json();
    let prompt = render_template(template, &package_json)?;
    let prompt_sha256 = sha256_hex(prompt.as_bytes());
    Ok(LoadedTask {
        spec,
        package_json,
        template: template.to_string(),
        prompt,
        prompt_sha256,
    })
}

/// Replace the single `{{package_json}}` placeholder with the exact block.
pub fn render_template(template: &str, package_json: &str) -> Result<String, TaskError> {
    let occurrences = template.matches(PACKAGE_JSON_PLACEHOLDER).count();
    match occurrences {
        0 => Err(TaskError::MissingPlaceholder),
        1 => Ok(template.replace(PACKAGE_JSON_PLACEHOLDER, package_json)),
        n => Err(TaskError::DuplicatePlaceholder(n)),
    }
}

/// Lowercase hex SHA-256.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Reject path traversal and odd ids before touching the filesystem.
fn validate_task_id(id: &str) -> Result<(), TaskError> {
    let valid = !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && !id.starts_with('-')
        && !id.starts_with('_');
    if valid {
        Ok(())
    } else {
        Err(TaskError::InvalidTaskId(id.to_string()))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TaskError {
    #[error("invalid task id {0:?}")]
    InvalidTaskId(String),
    #[error("failed to read {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("task {id:?} is not valid TOML: {source}")]
    Parse {
        id: String,
        #[source]
        source: toml::de::Error,
    },
    #[error("invalid task definition: {0}")]
    Invalid(#[from] TaskSpecError),
    #[error("task file id {actual:?} does not match requested id {expected:?}")]
    IdMismatch { expected: String, actual: String },
    #[error("task template is missing the {PACKAGE_JSON_PLACEHOLDER} placeholder")]
    MissingPlaceholder,
    #[error("task template contains {0} package_json placeholders; exactly one is required")]
    DuplicatePlaceholder(usize),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tasks_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../arena/tasks")
    }

    #[test]
    fn website_loader_renders_exact_pins_and_static_export_rules() {
        let task = load_task(&tasks_dir(), "website").unwrap();
        assert_eq!(task.spec.version, 1);
        assert_eq!(task.spec.build_command, ["pnpm", "build"]);
        assert_eq!(task.spec.preview_entry, "out/index.html");
        assert_eq!(task.spec.source_max_bytes, 104_857_600);

        for (name, version) in [
            ("next", "16.4.6"),
            ("react", "19.3.1"),
            ("react-dom", "19.3.1"),
            ("typescript", "5.9.3"),
            ("tailwindcss", "4.3.5"),
            ("@tailwindcss/postcss", "4.3.5"),
            ("postcss", "8.5.34"),
        ] {
            assert_eq!(
                task.spec.dependencies.get(name).map(String::as_str),
                Some(version),
                "dependency {name} pin"
            );
            assert!(
                task.prompt.contains(&format!("\"{name}\": \"{version}\"")),
                "rendered prompt must contain {name}@{version}"
            );
        }
        for (name, version) in [
            ("@types/node", "24.19.4"),
            ("@types/react", "19.3.3"),
            ("@types/react-dom", "19.3.0"),
        ] {
            assert_eq!(
                task.spec.dev_dependencies.get(name).map(String::as_str),
                Some(version)
            );
            assert!(task.prompt.contains(&format!("\"{name}\": \"{version}\"")));
        }

        // Static-export rules from the plan, verbatim enough to be actionable.
        assert!(task.prompt.contains("\"output\": \"export\""));
        assert!(task.prompt.contains("output: \"export\""));
        assert!(task.prompt.contains("images.unoptimized: true"));
        assert!(task
            .prompt
            .contains("\"images\": { \"unoptimized\": true }"));
        assert!(task.prompt.contains("App Router"));
        assert!(task.prompt.contains("postcss.config.mjs"));
        assert!(task.prompt.contains("@tailwindcss/postcss"));
        assert!(task.prompt.contains("globals.css"));
        assert!(task.prompt.contains("tailwindcss"));
        assert!(task.prompt.contains("pnpm build"));
        assert!(task.prompt.contains("out/index.html"));
        assert!(task.prompt.contains("empty"));
        assert!(task.prompt.contains("pnpm only"));
        assert!(task.prompt.contains("Do not run `pnpm install`"));
        assert!(task.prompt.contains("installed offline by the harness"));
        assert!(task.prompt.contains("No external fonts"));
        assert!(task.prompt.contains("API routes"));
        assert!(task.prompt.contains("middleware"));
        assert!(task.prompt.contains("server actions"));
        assert!(task.prompt.contains("do not change"));
        assert!(task
            .prompt
            .contains("Dependency versions may not be changed"));

        // The package block is complete and the placeholder is gone.
        assert!(task.package_json.contains("\"name\": \"website\""));
        assert!(task.package_json.contains("\"private\": true"));
        assert!(task.package_json.contains("\"dev\": \"next dev\""));
        assert!(task.package_json.contains("\"build\": \"next build\""));
        assert!(task.package_json.contains("\"start\": \"next start\""));
        assert!(!task.prompt.contains(PACKAGE_JSON_PLACEHOLDER));
    }

    #[test]
    fn website_3d_adds_three_js_pins_and_scene_requirement() {
        let task = load_task(&tasks_dir(), "website-3d").unwrap();
        for (name, version) in [
            ("three", "0.187.0"),
            ("@react-three/fiber", "9.8.2"),
            ("@react-three/drei", "10.7.9"),
        ] {
            assert_eq!(
                task.spec.dependencies.get(name).map(String::as_str),
                Some(version)
            );
            assert!(task.prompt.contains(&format!("\"{name}\": \"{version}\"")));
        }
        assert_eq!(
            task.spec
                .dev_dependencies
                .get("@types/three")
                .map(String::as_str),
            Some("0.187.0")
        );
        assert!(task.prompt.contains("three.js"));
        assert!(task.prompt.contains("React Three Fiber"));
        assert!(task.prompt.contains("without external assets"));
    }

    #[test]
    fn prompt_hash_is_stable_and_covers_the_rendered_bytes() {
        let a = load_task(&tasks_dir(), "website").unwrap();
        let b = load_task(&tasks_dir(), "website").unwrap();
        assert_eq!(a.prompt, b.prompt);
        assert_eq!(a.prompt_sha256, b.prompt_sha256);
        assert_eq!(a.prompt_sha256, sha256_hex(a.prompt.as_bytes()));
        assert_eq!(a.prompt_sha256.len(), 64);
        assert!(a.prompt_sha256.chars().all(|c| c.is_ascii_hexdigit()));

        let c = load_task(&tasks_dir(), "website-3d").unwrap();
        assert_ne!(a.prompt_sha256, c.prompt_sha256);

        // Snapshots: editing a template or a pin intentionally changes the
        // public benchmark hash, so update these together with the version.
        assert_eq!(
            a.prompt_sha256,
            "67661bd67f0b240478593a2d715c79a292bf5a5e98b35afa8dc48963592719a6"
        );
        assert_eq!(
            c.prompt_sha256,
            "931e755b0c93a82526fcd7f448a9d327ee5791899d926dd86ad007ccba99d943"
        );
    }

    #[test]
    fn render_rejects_missing_and_duplicate_placeholders() {
        assert!(matches!(
            render_template("no placeholder", "{}"),
            Err(TaskError::MissingPlaceholder)
        ));
        assert!(matches!(
            render_template("{{package_json}} {{package_json}}", "{}"),
            Err(TaskError::DuplicatePlaceholder(2))
        ));
        assert_eq!(
            render_template("x {{package_json}} y", "{\"a\":1}").unwrap(),
            "x {\"a\":1} y"
        );
    }

    #[test]
    fn ranges_are_rejected_before_rendering() {
        let toml = r#"
id = "bad"
version = 1
build_command = ["pnpm", "build"]
preview_entry = "out/index.html"

[dependencies]
next = "^16.4.6"
"#;
        let err = load_task_from_parts("bad", toml, "{{package_json}}").unwrap_err();
        assert!(
            matches!(
                err,
                TaskError::Invalid(TaskSpecError::NonExactVersion { .. })
            ),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn invalid_preview_entries_are_rejected() {
        for entry in [
            "/etc/passwd",
            "../out/index.html",
            "out/index",
            "out/../index.html",
        ] {
            let toml = format!(
                r#"
id = "bad"
version = 1
build_command = ["pnpm", "build"]
preview_entry = "{entry}"

[dependencies]
next = "16.4.6"
"#
            );
            let err = load_task_from_parts("bad", &toml, "{{package_json}}").unwrap_err();
            assert!(matches!(err, TaskError::Invalid(_)), "{entry}: {err}");
        }
    }

    #[test]
    fn task_ids_cannot_traverse_paths() {
        assert!(validate_task_id("website").is_ok());
        assert!(validate_task_id("website-3d").is_ok());
        for id in ["", "../website", "website/../x", ".hidden", "website.md"] {
            assert!(validate_task_id(id).is_err(), "{id:?}");
        }
    }
}
