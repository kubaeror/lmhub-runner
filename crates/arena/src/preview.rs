//! Static preview packaging and Playwright screenshots.
//!
//! After a successful build the worker:
//!
//! 1. validates `out/` and writes a deterministic `preview.tar.gz` containing
//!    only compiled static output (never maps, unbuilt source, env files,
//!    `node_modules` or symlinks);
//! 2. enumerates routes from `out/**/*.html`;
//! 3. serves `out/` on loopback and captures full-page desktop (1440×900) and
//!    mobile (390×844) screenshots as the unprivileged agent user.
//!
//! Screenshot failure is reported as [`PreviewStatus::Failed`] but never
//! changes [`crate::types::BuildStatus`] or public `success`. A rejected or
//! oversized bundle is [`PreviewStatus::Unavailable`]. `preview.json` is
//! written by the exporter last, after the tar and public result exist.

use crate::build::BuildArtifacts;
use crate::export::{source_tree_sha256, PreviewError};
use crate::types::{BuildStatus, PreviewManifest, PreviewStatus, PREVIEW_SCHEMA_VERSION};
use async_trait::async_trait;
use lmhub_core::now_ts;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Desktop viewport required by the display contract.
pub const DESKTOP_VIEWPORT: (u32, u32) = (1440, 900);
/// Mobile viewport required by the display contract.
pub const MOBILE_VIEWPORT: (u32, u32) = (390, 844);
/// Static entry file inside `out/`.
pub const PREVIEW_ENTRY: &str = "index.html";
/// Checked-in screenshot driver, embedded so the worker never depends on the
/// source tree being present in the image.
pub const SCREENSHOT_SCRIPT: &str = include_str!("../../../arena/scripts/preview-screenshot.cjs");
/// Optional Playwright module directory for images that install it globally.
pub const DEFAULT_PLAYWRIGHT_NODE_PATH: &str = "/opt/arena/node_modules";

/// PNG magic. Screenshots are binary, but a corrupt/empty capture must not be
/// published.
const PNG_MAGIC: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

/// Bundle summary returned by the tar writer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticPreview {
    pub routes: Vec<String>,
    /// Compressed `preview.tar.gz` size.
    pub size_bytes: u64,
    pub sha256: String,
    /// Uncompressed static output size.
    pub uncompressed_bytes: u64,
}

/// Everything preview packaging needs from the worker.
#[derive(Debug, Clone, Copy)]
pub struct PreviewContext<'a> {
    pub workspace: &'a Path,
    pub out_dir: &'a Path,
    pub preview_dir: &'a Path,
    pub tmp_dir: &'a Path,
    pub home_dir: &'a Path,
    pub export_run_id: &'a str,
    pub provider_id: &'a str,
    pub model_id: &'a str,
    pub task_id: &'a str,
    pub run_as_uid: Option<u32>,
    pub run_as_gid: Option<u32>,
    pub timeout: Duration,
    pub max_bytes: u64,
}

/// Result of the preview phase. Only `available()` is published.
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewArtifacts {
    pub status: PreviewStatus,
    pub routes: Vec<String>,
    pub tar_path: Option<PathBuf>,
    /// Written by the exporter after the tar and public result.
    pub manifest: Option<PreviewManifest>,
    pub desktop_png: Option<Vec<u8>>,
    pub mobile_png: Option<Vec<u8>>,
    pub error: Option<String>,
}

impl PreviewArtifacts {
    pub fn not_run() -> Self {
        Self {
            status: PreviewStatus::NotRun,
            routes: Vec::new(),
            tar_path: None,
            manifest: None,
            desktop_png: None,
            mobile_png: None,
            error: None,
        }
    }

    /// A preview is available only when the tar, manifest and both screenshots
    /// exist. A screenshot failure never leaves a half-published preview.
    pub fn available(&self) -> bool {
        self.status == PreviewStatus::Success
            && self.tar_path.as_ref().is_some_and(|path| path.is_file())
            && self.manifest.is_some()
            && self.desktop_png.is_some()
            && self.mobile_png.is_some()
    }

    fn unavailable(error: impl Into<String>, routes: Vec<String>) -> Self {
        Self {
            status: PreviewStatus::Unavailable,
            routes,
            error: Some(error.into()),
            ..Self::not_run()
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PreviewPackageError {
    #[error("out/index.html is missing; the build is not a static export")]
    MissingEntry,
    #[error("server code {0:?} is not allowed in a static preview")]
    ServerCode(String),
    #[error("preview exceeds {max_bytes} bytes (at least {total_bytes})")]
    TooLarge { total_bytes: u64, max_bytes: u64 },
    #[error("invalid preview entry: {0}")]
    Entry(#[from] PreviewError),
    #[error("cannot read or write {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("tar/gzip error: {0}")]
    Tar(String),
}

impl From<std::io::Error> for PreviewPackageError {
    fn from(source: std::io::Error) -> Self {
        Self::Io {
            path: PathBuf::new(),
            source,
        }
    }
}

/// Screenshots captured by a [`Screenshotter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screenshots {
    pub desktop: Vec<u8>,
    pub mobile: Vec<u8>,
}

/// Inputs for the screenshot driver.
#[derive(Debug, Clone, Copy)]
pub struct ScreenshotRequest<'a> {
    pub out_dir: &'a Path,
    pub tmp_dir: &'a Path,
    pub home_dir: &'a Path,
    pub run_as_uid: Option<u32>,
    pub run_as_gid: Option<u32>,
    pub timeout: Duration,
}

/// Test seam for screenshots. Production uses [`PlaywrightScreenshotter`].
#[async_trait]
pub trait Screenshotter: Send + Sync {
    async fn capture(&self, request: &ScreenshotRequest<'_>) -> Result<Screenshots, String>;
}

/// Chromium/Playwright driver running as the agent user.
#[derive(Debug, Default)]
pub struct PlaywrightScreenshotter;

#[async_trait]
impl Screenshotter for PlaywrightScreenshotter {
    async fn capture(&self, request: &ScreenshotRequest<'_>) -> Result<Screenshots, String> {
        std::fs::create_dir_all(request.tmp_dir).map_err(|error| error.to_string())?;
        let script = request.tmp_dir.join("arena-preview-screenshot.cjs");
        std::fs::write(&script, SCREENSHOT_SCRIPT).map_err(|error| error.to_string())?;
        let desktop = request.tmp_dir.join("preview-desktop.png");
        let mobile = request.tmp_dir.join("preview-mobile.png");
        for path in [&desktop, &mobile] {
            let _ = std::fs::remove_file(path);
        }

        let argv = vec![
            "node".to_string(),
            script.to_string_lossy().to_string(),
            request.out_dir.to_string_lossy().to_string(),
            desktop.to_string_lossy().to_string(),
            mobile.to_string_lossy().to_string(),
        ];
        let mut extra_env = Vec::new();
        if let Some(node_path) = playwright_node_path() {
            extra_env.push(("NODE_PATH".to_string(), node_path));
        }
        let outcome = lmhub_sandbox::proc::run_fixed_command(
            &argv,
            request.out_dir,
            request.out_dir,
            request.tmp_dir,
            request.home_dir,
            request.timeout,
            "arena-screenshot",
            &lmhub_sandbox::SandboxRuntime::Legacy,
            request.run_as_uid,
            request.run_as_gid,
            &extra_env,
        )
        .await
        .map_err(|error| error.to_string())?;

        if !outcome.success() {
            let stderr = lmhub_sandbox::proc::read_capture_tail(&outcome.stderr_path, 2_000);
            let stdout = lmhub_sandbox::proc::read_capture_tail(&outcome.stdout_path, 2_000);
            return Err(format!(
                "screenshot command failed (exit {:?}): {}{}",
                outcome.exit_code, stdout, stderr
            ));
        }

        let desktop_png = read_png(&desktop)?;
        let mobile_png = read_png(&mobile)?;
        let _ = std::fs::remove_file(&desktop);
        let _ = std::fs::remove_file(&mobile);
        Ok(Screenshots {
            desktop: desktop_png,
            mobile: mobile_png,
        })
    }
}

fn playwright_node_path() -> Option<String> {
    if let Ok(value) = std::env::var("ARENA_PLAYWRIGHT_NODE_PATH") {
        if !value.trim().is_empty() {
            return Some(value);
        }
    }
    Path::new(DEFAULT_PLAYWRIGHT_NODE_PATH)
        .is_dir()
        .then(|| DEFAULT_PLAYWRIGHT_NODE_PATH.to_string())
}

fn read_png(path: &Path) -> Result<Vec<u8>, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    if bytes.len() < PNG_MAGIC.len() || !bytes.starts_with(PNG_MAGIC) {
        return Err(format!("{} is not a PNG", path.display()));
    }
    Ok(bytes)
}

/// Package the static output, then take screenshots.
///
/// The tar is written first. If screenshots fail it is removed again so a
/// failed preview can never be uploaded by accident.
pub async fn package_preview(
    context: &PreviewContext<'_>,
    screenshotter: &dyn Screenshotter,
    build: &BuildArtifacts,
) -> PreviewArtifacts {
    if build.status != BuildStatus::Success {
        return PreviewArtifacts::not_run();
    }
    let _ = std::fs::remove_file(context.preview_dir.join("preview.tar.gz"));
    let _ = std::fs::remove_file(context.preview_dir.join("preview.json"));

    let tar_path = context.preview_dir.join("preview.tar.gz");
    let bundle = match write_preview_tar(context.out_dir, &tar_path, context.max_bytes) {
        Ok(bundle) => bundle,
        Err(error) => {
            tracing::warn!(%error, "preview bundle is unavailable");
            return PreviewArtifacts::unavailable(error.to_string(), Vec::new());
        }
    };

    let screenshots = match screenshotter
        .capture(&ScreenshotRequest {
            out_dir: context.out_dir,
            tmp_dir: context.tmp_dir,
            home_dir: context.home_dir,
            run_as_uid: context.run_as_uid,
            run_as_gid: context.run_as_gid,
            timeout: context.timeout,
        })
        .await
    {
        Ok(screenshots) => screenshots,
        Err(error) => {
            tracing::warn!(%error, "preview screenshots failed; build stays successful");
            let _ = std::fs::remove_file(&tar_path);
            return PreviewArtifacts {
                status: PreviewStatus::Failed,
                routes: bundle.routes,
                error: Some(error),
                ..PreviewArtifacts::not_run()
            };
        }
    };

    let source_sha256 = match source_tree_sha256(context.workspace) {
        Ok(hash) => hash,
        Err(error) => {
            tracing::warn!(%error, "cannot hash the source tree for preview.json");
            let _ = std::fs::remove_file(&tar_path);
            return PreviewArtifacts::unavailable(error.to_string(), bundle.routes);
        }
    };

    let manifest = PreviewManifest {
        schema_version: PREVIEW_SCHEMA_VERSION,
        run_id: context.export_run_id.to_string(),
        model: format!("{}/{}", context.provider_id, context.model_id),
        task: context.task_id.to_string(),
        static_export: true,
        entry: PREVIEW_ENTRY.to_string(),
        routes: bundle.routes.clone(),
        built_at: now_ts(),
        build: crate::types::PreviewBuild {
            status: BuildStatus::Success,
            exit_code: build.build_exit_code,
            build_ms: build.build_ms,
        },
        source_sha256,
        preview_sha256: bundle.sha256,
        size_bytes: bundle.size_bytes,
    };

    PreviewArtifacts {
        status: PreviewStatus::Success,
        routes: bundle.routes,
        tar_path: Some(tar_path),
        manifest: Some(manifest),
        desktop_png: Some(screenshots.desktop),
        mobile_png: Some(screenshots.mobile),
        error: None,
    }
}

/// Write a deterministic gzip tar whose root is the contents of `out_dir`.
pub fn write_preview_tar(
    out_dir: &Path,
    destination: &Path,
    max_bytes: u64,
) -> Result<StaticPreview, PreviewPackageError> {
    let root = verify_out_dir(out_dir)?;
    let files = collect_static_files(&root)?;
    if !files.iter().any(|file| file.relative == PREVIEW_ENTRY) {
        return Err(PreviewPackageError::MissingEntry);
    }
    let total: u64 = files.iter().map(|file| file.size).sum();
    if total > max_bytes {
        return Err(PreviewPackageError::TooLarge {
            total_bytes: total,
            max_bytes,
        });
    }
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent).map_err(|source| PreviewPackageError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let temporary = destination.with_file_name("preview.tar.gz.tmp");
    if let Err(error) = write_preview_tar_inner(&files, &temporary, max_bytes) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    std::fs::rename(&temporary, destination).map_err(|source| PreviewPackageError::Io {
        path: destination.to_path_buf(),
        source,
    })?;

    let size_bytes = std::fs::metadata(destination)
        .map_err(|source| PreviewPackageError::Io {
            path: destination.to_path_buf(),
            source,
        })?
        .len();
    if size_bytes > max_bytes {
        let _ = std::fs::remove_file(destination);
        return Err(PreviewPackageError::TooLarge {
            total_bytes: size_bytes,
            max_bytes,
        });
    }
    let sha256 = sha256_file(destination)?;
    let routes = routes_from_files(&files);
    Ok(StaticPreview {
        routes,
        size_bytes,
        sha256,
        uncompressed_bytes: total,
    })
}

fn write_preview_tar_inner(
    files: &[PlannedStaticFile],
    destination: &Path,
    max_bytes: u64,
) -> Result<(), PreviewPackageError> {
    use std::io::Write as _;
    let file = std::fs::File::create(destination).map_err(|source| PreviewPackageError::Io {
        path: destination.to_path_buf(),
        source,
    })?;
    let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let mut builder = tar::Builder::new(encoder);
    let mut written = 0u64;

    for planned in files {
        let Some(data) = read_static_file_nofollow(&planned.absolute)? else {
            tracing::warn!(
                path = %planned.relative,
                "preview file changed to a symlink/special file; skipping"
            );
            continue;
        };
        written = written.saturating_add(data.len() as u64);
        if written > max_bytes {
            return Err(PreviewPackageError::TooLarge {
                total_bytes: written,
                max_bytes,
            });
        }
        let mut header = tar::Header::new_gnu();
        header
            .set_path(&planned.relative)
            .map_err(|error| PreviewPackageError::Tar(error.to_string()))?;
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_cksum();
        builder
            .append(&header, data.as_slice())
            .map_err(|error| PreviewPackageError::Tar(error.to_string()))?;
    }

    let encoder = builder
        .into_inner()
        .map_err(|error| PreviewPackageError::Tar(error.to_string()))?;
    let mut file = encoder
        .finish()
        .map_err(|error| PreviewPackageError::Tar(error.to_string()))?;
    file.flush().map_err(|source| PreviewPackageError::Io {
        path: destination.to_path_buf(),
        source,
    })?;
    Ok(())
}

fn verify_out_dir(out_dir: &Path) -> Result<PathBuf, PreviewPackageError> {
    let metadata =
        std::fs::symlink_metadata(out_dir).map_err(|source| PreviewPackageError::Io {
            path: out_dir.to_path_buf(),
            source,
        })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(PreviewPackageError::MissingEntry);
    }
    out_dir
        .canonicalize()
        .map_err(|source| PreviewPackageError::Io {
            path: out_dir.to_path_buf(),
            source,
        })
}

#[derive(Debug, Clone)]
struct PlannedStaticFile {
    absolute: PathBuf,
    relative: String,
    size: u64,
}

fn collect_static_files(root: &Path) -> Result<Vec<PlannedStaticFile>, PreviewPackageError> {
    let mut files = Vec::new();
    let mut stack = vec![(PathBuf::new(), root.to_path_buf())];
    while let Some((relative_dir, absolute_dir)) = stack.pop() {
        let read_dir =
            std::fs::read_dir(&absolute_dir).map_err(|source| PreviewPackageError::Io {
                path: absolute_dir.clone(),
                source,
            })?;
        let mut children = Vec::new();
        for entry in read_dir {
            children.push(entry.map_err(|source| PreviewPackageError::Io {
                path: absolute_dir.clone(),
                source,
            })?);
        }
        children.sort_by_key(|entry| entry.file_name());
        for entry in children {
            let file_type = entry
                .file_type()
                .map_err(|source| PreviewPackageError::Io {
                    path: entry.path(),
                    source,
                })?;
            if file_type.is_symlink() {
                tracing::warn!(
                    path = %entry.path().display(),
                    "symlink is not allowed in a static preview; skipping"
                );
                continue;
            }
            if file_type.is_dir() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name == "node_modules" || name.starts_with(".env") {
                    continue;
                }
                stack.push((relative_dir.join(&name), entry.path()));
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let relative = relative_dir.join(entry.file_name());
            let relative = crate::export::validate_preview_relative(&relative)?;
            if crate::export::preview_entry_is_private(&relative) {
                tracing::warn!(path = %relative, "private/source entry excluded from preview");
                continue;
            }
            if crate::export::preview_entry_is_server_code(&relative) {
                return Err(PreviewPackageError::ServerCode(relative));
            }
            let size = entry
                .metadata()
                .map_err(|source| PreviewPackageError::Io {
                    path: entry.path(),
                    source,
                })?
                .len();
            files.push(PlannedStaticFile {
                absolute: entry.path(),
                relative,
                size,
            });
        }
    }
    files.sort_by(|a, b| a.relative.cmp(&b.relative));
    Ok(files)
}

fn read_static_file_nofollow(path: &Path) -> Result<Option<Vec<u8>>, PreviewPackageError> {
    #[cfg(unix)]
    {
        use std::io::Read as _;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(source)
                if matches!(
                    source.raw_os_error(),
                    Some(libc::ELOOP) | Some(libc::ENOTDIR) | Some(libc::ENXIO)
                ) =>
            {
                return Ok(None);
            }
            Err(source) => {
                return Err(PreviewPackageError::Io {
                    path: path.to_path_buf(),
                    source,
                })
            }
        };
        let metadata = file.metadata().map_err(|source| PreviewPackageError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if !metadata.is_file() {
            return Ok(None);
        }
        let mut data = Vec::new();
        file.read_to_end(&mut data)
            .map_err(|source| PreviewPackageError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        Ok(Some(data))
    }
    #[cfg(not(unix))]
    {
        let metadata =
            std::fs::symlink_metadata(path).map_err(|source| PreviewPackageError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        if !metadata.is_file() {
            return Ok(None);
        }
        std::fs::read(path)
            .map(Some)
            .map_err(|source| PreviewPackageError::Io {
                path: path.to_path_buf(),
                source,
            })
    }
}

/// Convert `out/**/*.html` paths into public routes.
fn routes_from_files(files: &[PlannedStaticFile]) -> Vec<String> {
    let mut routes: Vec<String> = files
        .iter()
        .filter(|file| file.relative.ends_with(".html"))
        .map(|file| route_for_html(&file.relative))
        .collect();
    routes.sort();
    routes.dedup();
    routes
}

fn route_for_html(relative: &str) -> String {
    if relative == PREVIEW_ENTRY {
        return "/".to_string();
    }
    if let Some(prefix) = relative.strip_suffix("/index.html") {
        return format!("/{prefix}/");
    }
    format!("/{relative}")
}

/// Public helper used by tests and the exporter to enumerate routes directly.
pub fn enumerate_routes(out_dir: &Path) -> Result<Vec<String>, PreviewPackageError> {
    let root = verify_out_dir(out_dir)?;
    let files = collect_static_files(&root)?;
    Ok(routes_from_files(&files))
}

fn sha256_file(path: &Path) -> Result<String, PreviewPackageError> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path).map_err(|source| PreviewPackageError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|source| PreviewPackageError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfake-png-body";

    struct FakeScreenshots(Result<Screenshots, String>);

    #[async_trait]
    impl Screenshotter for FakeScreenshots {
        async fn capture(&self, _request: &ScreenshotRequest<'_>) -> Result<Screenshots, String> {
            self.0.clone()
        }
    }

    fn build(status: BuildStatus) -> BuildArtifacts {
        BuildArtifacts {
            status,
            install_ms: 7,
            build_ms: 11,
            install_exit_code: Some(0),
            build_exit_code: Some(0),
            install_log: "install\n".into(),
            build_log: "build\n".into(),
            dependency_check: Default::default(),
        }
    }

    fn leaked(path: PathBuf) -> &'static Path {
        Box::leak(path.into_boxed_path())
    }

    fn context<'a>(workspace: &'a Path, preview: &'a Path, root: &Path) -> PreviewContext<'a> {
        PreviewContext {
            workspace,
            out_dir: leaked(workspace.join("out")),
            preview_dir: preview,
            tmp_dir: leaked(root.join("tmp")),
            home_dir: leaked(root.join(".home")),
            export_run_id: "website_2026-12-01T12-00-00-000Z",
            provider_id: "openai",
            model_id: "gpt-5.5",
            task_id: "website",
            run_as_uid: None,
            run_as_gid: None,
            timeout: Duration::from_secs(30),
            max_bytes: 1024 * 1024,
        }
    }

    fn write_site(out: &Path) {
        std::fs::create_dir_all(out.join("_next/static")).unwrap();
        std::fs::create_dir_all(out.join("about")).unwrap();
        std::fs::write(out.join("index.html"), "<html>home</html>").unwrap();
        std::fs::write(out.join("about/index.html"), "<html>about</html>").unwrap();
        std::fs::write(out.join("404.html"), "<html>missing</html>").unwrap();
        std::fs::write(out.join("_next/static/app.js"), "console.log(1)").unwrap();
        std::fs::write(out.join("_next/static/app.js.map"), "{}").unwrap();
        std::fs::write(out.join("about/page.tsx"), "export default 1").unwrap();
        std::fs::write(out.join(".env.local"), "SECRET=1").unwrap();
        std::fs::create_dir_all(out.join(".env.d")).unwrap();
        std::fs::write(out.join(".env.d/secret"), "SECRET=2").unwrap();
        std::fs::create_dir_all(out.join("node_modules/pkg")).unwrap();
        std::fs::write(out.join("node_modules/pkg/index.js"), "x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(out.join("index.html"), out.join("link.html")).unwrap();
    }

    fn tar_names(path: &Path) -> Vec<String> {
        let file = std::fs::File::open(path).unwrap();
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
        archive
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().path().unwrap().to_string_lossy().to_string())
            .collect()
    }

    #[test]
    fn preview_tar_excludes_maps_source_env_node_modules_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        write_site(&out);
        let dest = dir.path().join("preview.tar.gz");
        let bundle = write_preview_tar(&out, &dest, 1024 * 1024).unwrap();

        assert_eq!(bundle.routes, ["/", "/404.html", "/about/"]);
        let names = tar_names(&dest);
        assert_eq!(
            names,
            [
                "404.html",
                "_next/static/app.js",
                "about/index.html",
                "index.html"
            ]
        );
        assert_eq!(bundle.uncompressed_bytes, 17 + 18 + 20 + 14);
    }

    #[test]
    fn routes_cover_nested_html_and_index_pages() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir_all(out.join("blog/post")).unwrap();
        std::fs::write(out.join("index.html"), "home").unwrap();
        std::fs::write(out.join("blog/index.html"), "blog").unwrap();
        std::fs::write(out.join("blog/post/index.html"), "post").unwrap();
        std::fs::write(out.join("plain.html"), "plain").unwrap();
        assert_eq!(
            enumerate_routes(&out).unwrap(),
            ["/", "/blog/", "/blog/post/", "/plain.html"]
        );
    }

    #[test]
    fn server_output_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir_all(out.join("_next/server/app")).unwrap();
        std::fs::write(out.join("index.html"), "home").unwrap();
        std::fs::write(out.join("_next/server/app/page.js"), "server").unwrap();
        let dest = dir.path().join("preview.tar.gz");
        assert!(matches!(
            write_preview_tar(&out, &dest, 1024),
            Err(PreviewPackageError::ServerCode(_))
        ));
        assert!(!dest.exists());
    }

    #[test]
    fn missing_entry_and_oversized_output_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("about.html"), "x").unwrap();
        let dest = dir.path().join("preview.tar.gz");
        assert!(matches!(
            write_preview_tar(&out, &dest, 1024),
            Err(PreviewPackageError::MissingEntry)
        ));

        std::fs::write(out.join("index.html"), "0123456789").unwrap();
        assert!(matches!(
            write_preview_tar(&out, &dest, 5),
            Err(PreviewPackageError::TooLarge { .. })
        ));
        assert!(!dest.exists());
    }

    #[tokio::test]
    async fn successful_preview_has_routes_manifest_and_screenshots() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let out = workspace.join("out");
        write_site(&out);
        std::fs::create_dir_all(dir.path().join("preview")).unwrap();
        std::fs::create_dir_all(dir.path().join("tmp")).unwrap();
        std::fs::create_dir_all(dir.path().join(".home")).unwrap();
        let preview_dir = dir.path().join("preview");
        let ctx = context(&workspace, &preview_dir, dir.path());
        let screenshotter = FakeScreenshots(Ok(Screenshots {
            desktop: PNG.to_vec(),
            mobile: PNG.to_vec(),
        }));

        let preview = package_preview(&ctx, &screenshotter, &build(BuildStatus::Success)).await;
        assert_eq!(preview.status, PreviewStatus::Success);
        assert!(preview.available());
        assert_eq!(preview.routes, ["/", "/404.html", "/about/"]);
        let manifest = preview.manifest.as_ref().unwrap();
        assert_eq!(manifest.model, "openai/gpt-5.5");
        assert_eq!(manifest.entry, "index.html");
        assert_eq!(manifest.build.build_ms, 11);
        assert_eq!(manifest.preview_sha256.len(), 64);
        assert_eq!(manifest.source_sha256.len(), 64);
        assert!(preview_dir.join("preview.tar.gz").is_file());
        assert!(
            !preview_dir.join("preview.json").exists(),
            "the exporter writes the marker last"
        );
    }

    #[tokio::test]
    async fn screenshot_failure_keeps_the_build_and_drops_the_tar() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let out = workspace.join("out");
        write_site(&out);
        std::fs::create_dir_all(dir.path().join("preview")).unwrap();
        std::fs::create_dir_all(dir.path().join("tmp")).unwrap();
        std::fs::create_dir_all(dir.path().join(".home")).unwrap();
        let preview_dir = dir.path().join("preview");
        let ctx = context(&workspace, &preview_dir, dir.path());
        let screenshotter = FakeScreenshots(Err("chromium crashed".into()));

        let build = build(BuildStatus::Success);
        let preview = package_preview(&ctx, &screenshotter, &build).await;
        assert_eq!(preview.status, PreviewStatus::Failed);
        assert_eq!(build.status, BuildStatus::Success);
        assert!(!preview.available());
        assert!(!preview_dir.join("preview.tar.gz").exists());
        assert!(preview.manifest.is_none());
    }

    #[tokio::test]
    async fn failed_build_never_runs_preview() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(dir.path().join("preview")).unwrap();
        let preview_dir = dir.path().join("preview");
        let ctx = context(&workspace, &preview_dir, dir.path());
        let screenshotter = FakeScreenshots(Ok(Screenshots {
            desktop: PNG.to_vec(),
            mobile: PNG.to_vec(),
        }));
        let preview = package_preview(&ctx, &screenshotter, &build(BuildStatus::BuildFailed)).await;
        assert_eq!(preview.status, PreviewStatus::NotRun);
        assert!(!preview_dir.join("preview.tar.gz").exists());
    }

    #[test]
    fn source_hash_tracks_source_not_build_output() {
        let dir = tempfile::tempdir().unwrap();
        let first = source_tree_sha256(dir.path()).unwrap();
        assert_eq!(source_tree_sha256(dir.path()).unwrap(), first);
        std::fs::create_dir_all(dir.path().join("out")).unwrap();
        std::fs::write(dir.path().join("out/index.html"), "x").unwrap();
        assert_eq!(
            source_tree_sha256(dir.path()).unwrap(),
            first,
            "out/ is build output, not source"
        );
        std::fs::write(dir.path().join("page.tsx"), "x").unwrap();
        assert_ne!(source_tree_sha256(dir.path()).unwrap(), first);
    }

    #[test]
    fn manifest_shape_matches_the_contract_fixture() {
        // Guard against field-order/typo drift in the preview marker.
        let manifest = PreviewManifest {
            schema_version: 1,
            run_id: "website_2026-12-01T12-00-00-000Z".into(),
            model: "openai/gpt-5.5".into(),
            task: "website".into(),
            static_export: true,
            entry: "index.html".into(),
            routes: vec!["/".into()],
            built_at: "2026-12-01T12:04:00.000Z".into(),
            build: crate::types::PreviewBuild {
                status: BuildStatus::Success,
                exit_code: Some(0),
                build_ms: 51_000,
            },
            source_sha256: "a".repeat(64),
            preview_sha256: "b".repeat(64),
            size_bytes: 1_234_567,
        };
        let value = serde_json::to_value(&manifest).unwrap();
        let keys: BTreeMap<&str, bool> = value
            .as_object()
            .unwrap()
            .keys()
            .map(|key| (key.as_str(), true))
            .collect();
        for expected in [
            "schemaVersion",
            "runId",
            "model",
            "task",
            "staticExport",
            "entry",
            "routes",
            "builtAt",
            "build",
            "sourceSha256",
            "previewSha256",
            "sizeBytes",
        ] {
            assert!(keys.contains_key(expected), "missing {expected}");
        }
    }
}
