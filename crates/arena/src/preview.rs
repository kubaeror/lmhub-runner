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
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Desktop viewport required by the display contract.
pub const DESKTOP_VIEWPORT: (u32, u32) = (1440, 900);
/// Mobile viewport required by the display contract.
pub const MOBILE_VIEWPORT: (u32, u32) = (390, 844);
/// Static entry file inside `out/`.
pub const PREVIEW_ENTRY: &str = "index.html";
/// Checked-in screenshot driver, embedded so the worker never depends on the
/// source tree being present in the image.
pub const SCREENSHOT_SCRIPT: &str = include_str!("../../../arena/scripts/preview-screenshot.cjs");
/// Playwright module directory installed in the backend image. It is always
/// passed explicitly; the child never resolves modules from the workspace/tmp.
pub const DEFAULT_PLAYWRIGHT_NODE_PATH: &str = "/opt/arena/node_modules";
/// Browser cache baked into the image (agent-readable).
pub const DEFAULT_PLAYWRIGHT_BROWSERS_PATH: &str = "/opt/arena/ms-playwright";
/// Root-owned, agent-readable driver directory in the image.
pub const DEFAULT_ARENA_SCRIPTS_DIR: &str = "/opt/arena/scripts";
/// Absolute anchor used by the driver's `createRequire`.
pub const DEFAULT_PLAYWRIGHT_REQUIRE_ANCHOR: &str = "/opt/arena/scripts/preview-screenshot.cjs";
/// Fallback root outside `/work/tmp` when `/opt/arena` is unavailable (tests,
/// local tooling). Created root-owned (or current-user-owned outside root).
pub const FALLBACK_ARENA_ROOT: &str = ".arena-root";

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
#[derive(Debug, Clone)]
pub struct PreviewContext<'a> {
    pub workspace: &'a Path,
    pub work_root: &'a Path,
    pub out_dir: &'a Path,
    pub preview_dir: &'a Path,
    pub tmp_dir: &'a Path,
    /// Root-owned capture directory for the screenshot command's
    /// stdout/stderr.
    pub capture_dir: &'a Path,
    /// Agent-writable, root-readable directory for the PNG outputs. The
    /// worker cannot traverse the agent-owned 0700 TMPDIR (no DAC_OVERRIDE),
    /// so screenshots cannot be read from there.
    pub screenshot_dir: &'a Path,
    pub home_dir: &'a Path,
    pub export_run_id: &'a str,
    pub provider_id: &'a str,
    pub model_id: &'a str,
    pub task_id: &'a str,
    pub run_as_uid: Option<u32>,
    pub run_as_gid: Option<u32>,
    pub timeout: Duration,
    pub max_bytes: u64,
    pub cancel: CancellationToken,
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
    /// Time spent only in `Screenshotter::capture` (not tar/routes/hash).
    pub capture_ms: u64,
    /// Private diagnostic (redacted/capped by the exporter). Never public.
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
            capture_ms: 0,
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
    pub work_root: &'a Path,
    pub out_dir: &'a Path,
    pub tmp_dir: &'a Path,
    pub capture_dir: &'a Path,
    pub screenshot_dir: &'a Path,
    pub home_dir: &'a Path,
    pub run_as_uid: Option<u32>,
    pub run_as_gid: Option<u32>,
    pub timeout: Duration,
    pub cancel: &'a CancellationToken,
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
        std::fs::create_dir_all(request.screenshot_dir).map_err(|error| error.to_string())?;
        // The driver lives in a root-owned directory outside the agent-writable
        // /work/tmp; only its PNG outputs use the dedicated screenshot dir.
        let script = prepare_screenshot_driver(request.work_root)?;
        let desktop = request.screenshot_dir.join("preview-desktop.png");
        let mobile = request.screenshot_dir.join("preview-mobile.png");
        for path in [&desktop, &mobile] {
            remove_stale_screenshot(path)?;
        }

        let argv = vec![
            "node".to_string(),
            script.to_string_lossy().to_string(),
            request.out_dir.to_string_lossy().to_string(),
            desktop.to_string_lossy().to_string(),
            mobile.to_string_lossy().to_string(),
        ];
        let node_path = playwright_node_path();
        let require_anchor = playwright_require_anchor(&node_path);
        let extra_env = vec![
            ("NODE_PATH".to_string(), node_path),
            (
                "PLAYWRIGHT_BROWSERS_PATH".to_string(),
                playwright_browsers_path(),
            ),
            ("ARENA_PLAYWRIGHT_REQUIRE".to_string(), require_anchor),
        ];
        let execute = lmhub_sandbox::proc::run_fixed_command(
            &argv,
            request.out_dir,
            request.out_dir,
            request.tmp_dir,
            request.capture_dir,
            request.home_dir,
            request.timeout,
            "arena-screenshot",
            &lmhub_sandbox::SandboxRuntime::Legacy,
            request.run_as_uid,
            request.run_as_gid,
            &extra_env,
            // Chromium reserves several GiB of virtual address space before it
            // renders; RLIMIT_AS is the wrong cap for the trusted screenshot
            // command. The container memory cgroup remains the real bound.
            lmhub_sandbox::proc::CommandLimits::screenshot(),
        );
        tokio::pin!(execute);
        let outcome = tokio::select! {
            _ = request.cancel.cancelled() => {
                return Err("screenshot cancelled by worker shutdown".to_string())
            }
            result = &mut execute => result.map_err(|error| error.to_string())?,
        };

        if !outcome.success() {
            let stderr = lmhub_sandbox::proc::read_capture_tail(&outcome.stderr_path, 2_000);
            let stdout = lmhub_sandbox::proc::read_capture_tail(&outcome.stdout_path, 2_000);
            return Err(format!(
                "screenshot command failed (exit {:?}): {}{}",
                outcome.exit_code, stdout, stderr
            ));
        }

        let desktop_png = read_png_nofollow(&desktop)?;
        let mobile_png = read_png_nofollow(&mobile)?;
        let _ = std::fs::remove_file(&desktop);
        let _ = std::fs::remove_file(&mobile);
        Ok(Screenshots {
            desktop: desktop_png,
            mobile: mobile_png,
        })
    }
}

fn playwright_node_path() -> String {
    std::env::var("ARENA_PLAYWRIGHT_NODE_PATH")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_PLAYWRIGHT_NODE_PATH.to_string())
}

fn playwright_browsers_path() -> String {
    std::env::var("ARENA_PLAYWRIGHT_BROWSERS_PATH")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_PLAYWRIGHT_BROWSERS_PATH.to_string())
}

fn playwright_require_anchor(node_path: &str) -> String {
    Path::new(node_path)
        .parent()
        .map(|parent| {
            parent
                .join("scripts/preview-screenshot.cjs")
                .to_string_lossy()
                .to_string()
        })
        .unwrap_or_else(|| DEFAULT_PLAYWRIGHT_REQUIRE_ANCHOR.to_string())
}

/// Install the embedded driver into a root-owned 0755 directory.
///
/// Preferred path is `/opt/arena/scripts`; when `/opt/arena` is not writable
/// (non-root local runs) the fallback is `<work_root>/.arena-root/scripts`.
/// The file is created with `create_new`/`O_NOFOLLOW`; an existing symlink or a
/// file not owned by root (or the current user outside root) is refused.
fn prepare_screenshot_driver(work_root: &Path) -> Result<PathBuf, String> {
    prepare_screenshot_driver_at(work_root, Path::new(DEFAULT_ARENA_SCRIPTS_DIR))
}

fn prepare_screenshot_driver_at(work_root: &Path, preferred: &Path) -> Result<PathBuf, String> {
    let scripts = match ensure_driver_dir(preferred) {
        Ok(()) => preferred.to_path_buf(),
        Err(preferred_error) => {
            let fallback_root = work_root.join(FALLBACK_ARENA_ROOT);
            ensure_plain_dir(&fallback_root)?;
            let fallback = fallback_root.join("scripts");
            ensure_driver_dir(&fallback).map_err(|fallback_error| {
                format!(
                    "cannot create screenshot driver dir (preferred: {preferred_error}; fallback: {fallback_error})"
                )
            })?;
            fallback
        }
    };
    let path = scripts.join("preview-screenshot.cjs");
    write_driver(&path)?;
    Ok(path)
}

fn ensure_driver_dir(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        // `/opt/arena` (or the fallback work root) must not be a symlink.
        if let Ok(metadata) = std::fs::symlink_metadata(parent) {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(format!("{} is not a plain directory", parent.display()));
            }
        }
    }
    ensure_plain_dir(path)
}

fn ensure_plain_dir(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(format!("{} is not a plain directory", path.display()));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(path)
                .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
        }
        Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
    }
    set_mode_0755(path)?;
    Ok(())
}

fn set_mode_0755(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .map_err(|error| format!("cannot chmod {}: {error}", path.display()))?;
    }
    Ok(())
}

fn write_driver(path: &Path) -> Result<(), String> {
    if let Ok(metadata) = std::fs::symlink_metadata(path) {
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(format!(
                "refusing screenshot driver {}: not a regular file",
                path.display()
            ));
        }
        if !owner_is_trusted(&metadata) {
            return Err(format!(
                "refusing screenshot driver {}: not owned by root/current user",
                path.display()
            ));
        }
        if read_driver_nofollow(path).as_deref() == Some(SCREENSHOT_SCRIPT.as_bytes()) {
            set_mode_executable(path)?;
            return Ok(());
        }
        std::fs::remove_file(path)
            .map_err(|error| format!("cannot replace {}: {error}", path.display()))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o755).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options
        .open(path)
        .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
    use std::io::Write as _;
    file.write_all(SCREENSHOT_SCRIPT.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    set_mode_executable(path)?;
    Ok(())
}

fn read_driver_nofollow(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read as _;
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()?
    };
    #[cfg(not(unix))]
    let file = {
        let metadata = std::fs::symlink_metadata(path).ok()?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return None;
        }
        std::fs::File::open(path).ok()?
    };
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(1024 * 1024).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

fn set_mode_executable(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .map_err(|error| format!("cannot chmod {}: {error}", path.display()))?;
    }
    Ok(())
}

fn owner_is_trusted(metadata: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let euid = unsafe { libc::geteuid() };
        metadata.uid() == 0 || metadata.uid() == euid
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        true
    }
}

fn remove_stale_screenshot(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
            "refusing screenshot output {}: symlink",
            path.display()
        )),
        Ok(metadata) if !metadata.is_file() => Err(format!(
            "refusing screenshot output {}: not a regular file",
            path.display()
        )),
        Ok(_) => std::fs::remove_file(path)
            .map_err(|error| format!("cannot remove {}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("cannot inspect {}: {error}", path.display())),
    }
}

/// Read a PNG without following a symlink (screenshot output is written by the
/// agent UID; a link could point at a file the worker should not publish).
fn read_png_nofollow(path: &Path) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|error| format!("{}: {error}", path.display()))?
    };
    #[cfg(not(unix))]
    let mut file =
        std::fs::File::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if metadata.len() > MAX_SCREENSHOT_BYTES {
        return Err(format!("{} is too large", path.display()));
    }
    let mut bytes = Vec::new();
    file.take(MAX_SCREENSHOT_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if bytes.len() as u64 > MAX_SCREENSHOT_BYTES {
        return Err(format!("{} is too large", path.display()));
    }
    if bytes.len() < PNG_MAGIC.len() || !bytes.starts_with(PNG_MAGIC) {
        return Err(format!("{} is not a PNG", path.display()));
    }
    Ok(bytes)
}

/// Hard cap for one screenshot file.
pub const MAX_SCREENSHOT_BYTES: u64 = 64 * 1024 * 1024;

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

    if context.cancel.is_cancelled() {
        let _ = std::fs::remove_file(&tar_path);
        return PreviewArtifacts {
            status: PreviewStatus::Failed,
            routes: bundle.routes,
            error: Some("screenshot cancelled by worker shutdown".into()),
            ..PreviewArtifacts::not_run()
        };
    }

    let capture_started = Instant::now();
    let screenshots = screenshotter
        .capture(&ScreenshotRequest {
            work_root: context.work_root,
            out_dir: context.out_dir,
            tmp_dir: context.tmp_dir,
            capture_dir: context.capture_dir,
            screenshot_dir: context.screenshot_dir,
            home_dir: context.home_dir,
            run_as_uid: context.run_as_uid,
            run_as_gid: context.run_as_gid,
            timeout: context.timeout,
            cancel: &context.cancel,
        })
        .await;
    let capture_ms = u64::try_from(capture_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let screenshots = match screenshots {
        Ok(screenshots) => screenshots,
        Err(error) => {
            tracing::warn!(%error, "preview screenshots failed; build stays successful");
            let _ = std::fs::remove_file(&tar_path);
            return PreviewArtifacts {
                status: PreviewStatus::Failed,
                routes: bundle.routes,
                capture_ms,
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
            let mut unavailable = PreviewArtifacts::unavailable(error.to_string(), bundle.routes);
            unavailable.capture_ms = capture_ms;
            return unavailable;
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
        capture_ms,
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
    let names: std::collections::HashSet<String> =
        files.iter().map(|file| file.relative.clone()).collect();
    for file in &files {
        if let Some(error) = crate::export::preview_entry_error_with_files(&file.relative, &names) {
            return Err(match error {
                crate::export::PreviewError::ServerCode(name) => {
                    PreviewPackageError::ServerCode(name)
                }
                other => other.into(),
            });
        }
    }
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
    use crate::build::{run_build, BuildContext, SandboxBuildRunner};
    use crate::types::RunSpecTask;
    use std::collections::BTreeMap;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfake-png-body";

    struct FakeScreenshots(Result<Screenshots, String>);

    #[async_trait]
    impl Screenshotter for FakeScreenshots {
        async fn capture(&self, _request: &ScreenshotRequest<'_>) -> Result<Screenshots, String> {
            tokio::time::sleep(Duration::from_millis(5)).await;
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
            infrastructure_error: None,
        }
    }

    fn leaked(path: PathBuf) -> &'static Path {
        Box::leak(path.into_boxed_path())
    }

    fn context<'a>(workspace: &'a Path, preview: &'a Path, root: &'a Path) -> PreviewContext<'a> {
        PreviewContext {
            workspace,
            work_root: root,
            out_dir: leaked(workspace.join("out")),
            preview_dir: preview,
            tmp_dir: leaked(root.join("tmp")),
            capture_dir: leaked(root.join("capture")),
            screenshot_dir: leaked(root.join("screenshots")),
            home_dir: leaked(root.join(".home")),
            export_run_id: "website_2026-12-01T12-00-00-000Z",
            provider_id: "openai",
            model_id: "gpt-5.5",
            task_id: "website",
            run_as_uid: None,
            run_as_gid: None,
            timeout: Duration::from_secs(30),
            max_bytes: 1024 * 1024,
            cancel: CancellationToken::new(),
        }
    }

    fn write_site(out: &Path) {
        std::fs::create_dir_all(out.join("_next/static")).unwrap();
        std::fs::create_dir_all(out.join("about")).unwrap();
        std::fs::write(out.join("index.html"), "<html>home</html>").unwrap();
        std::fs::write(out.join("about/index.html"), "<html>about</html>").unwrap();
        std::fs::write(out.join("404.html"), "<html>missing</html>").unwrap();
        std::fs::write(out.join("_next/static/app.js"), "console.log(1)").unwrap();
        std::fs::write(out.join("_next/static/app.css"), "body{}").unwrap();
        std::fs::write(out.join("robots.txt"), "User-agent: *").unwrap();
        std::fs::write(out.join("_next/static/chunk.json"), "{\"ok\":true}").unwrap();
        // Next.js 16/Turbopack static export emits route RSC payloads beside
        // the HTML file plus `__next.*` internals.
        std::fs::write(out.join("index.txt"), "x").unwrap();
        std::fs::write(out.join("__next._full.txt"), "x").unwrap();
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
    fn preview_tar_contains_only_allowlisted_static_output() {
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
                "__next._full.txt",
                "_next/static/app.css",
                "_next/static/app.js",
                "_next/static/chunk.json",
                "about/index.html",
                "index.html",
                "index.txt",
                "robots.txt"
            ]
        );
        assert_eq!(
            bundle.uncompressed_bytes,
            20 + 1 + 6 + 14 + 11 + 18 + 17 + 1 + 13
        );
    }

    #[test]
    fn preview_tar_rejects_source_markdown_txt_and_server_output() {
        for (name, expected) in [
            ("README.md", "unsupported"),
            ("source.txt", "unsupported"),
            ("notes.json.txt", "unsupported"),
            ("_next/server/app/page.js", "server"),
            ("middleware.js", "server"),
            ("app/page.tsx", "source"),
            ("_next/static/app.js.map", "map"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path().join("out");
            std::fs::create_dir_all(out.join("_next/static")).unwrap();
            std::fs::write(out.join("index.html"), "home").unwrap();
            std::fs::create_dir_all(out.join(name).parent().unwrap()).unwrap();
            std::fs::write(out.join(name), "x").unwrap();
            let dest = dir.path().join("preview.tar.gz");
            let error = write_preview_tar(&out, &dest, 1024 * 1024).unwrap_err();
            match (expected, &error) {
                (
                    "unsupported",
                    PreviewPackageError::Entry(PreviewError::UnsupportedFile(file)),
                ) => {
                    assert!(file.contains(name.rsplit('/').next().unwrap()), "{error}")
                }
                ("server", PreviewPackageError::ServerCode(_)) => {}
                ("source", PreviewPackageError::Entry(PreviewError::SourceFile(_))) => {}
                ("map", PreviewPackageError::Entry(PreviewError::SourceMap(_))) => {}
                _ => panic!("{name}: unexpected error {error:?}"),
            }
            assert!(!dest.exists());
        }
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
        assert!(preview.capture_ms >= 5);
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

    #[cfg(unix)]
    #[test]
    fn screenshot_driver_lives_outside_tmp_and_refuses_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let preferred = root.path().join("opt-arena-scripts");
        let driver = prepare_screenshot_driver_at(root.path(), &preferred).unwrap();
        assert!(
            driver.starts_with(&preferred),
            "driver must use the supplied root-owned directory: {}",
            driver.display()
        );
        assert!(!driver.starts_with(root.path().join("tmp")));
        assert_eq!(
            std::fs::metadata(&driver).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::read(&driver).unwrap(),
            SCREENSHOT_SCRIPT.as_bytes()
        );

        // A symlink at the driver path is refused, never followed.
        std::fs::remove_file(&driver).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", &driver).unwrap();
        let error = prepare_screenshot_driver_at(root.path(), &preferred).unwrap_err();
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_screenshot_output_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.png");
        std::fs::write(&real, PNG).unwrap();
        let link = dir.path().join("desktop.png");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let error = read_png_nofollow(&link).unwrap_err();
        assert!(
            error.contains("Too many levels") || error.contains("symlink"),
            "{error}"
        );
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

    /// Opt-in real build + Playwright capture. Ignored by default; Task 2.3
    /// runs it with `ARENA_REAL_PREVIEW=1` and `-- --ignored` against the
    /// baked-in pnpm store, Playwright and Chromium.
    #[ignore = "requires ARENA_REAL_PREVIEW=1, pnpm, and Playwright/Chromium"]
    #[tokio::test]
    async fn real_preview_capture_is_opt_in() {
        if std::env::var("ARENA_REAL_PREVIEW").ok().as_deref() != Some("1") {
            eprintln!("skipping real preview capture: ARENA_REAL_PREVIEW is not 1");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(dir.path().join("tmp")).unwrap();
        std::fs::create_dir_all(dir.path().join(".home")).unwrap();
        std::fs::create_dir_all(dir.path().join("preview")).unwrap();
        std::fs::create_dir_all(dir.path().join(".pnpm-store")).unwrap();

        std::fs::write(
            workspace.join("package.json"),
            r#"{
  "name": "arena-real-preview",
  "private": true,
  "scripts": { "build": "node build.mjs" },
  "dependencies": {},
  "devDependencies": {}
}
"#,
        )
        .unwrap();
        std::fs::write(
            workspace.join("build.mjs"),
            r#"import { mkdirSync, writeFileSync } from "node:fs";
mkdirSync("out", { recursive: true });
writeFileSync("out/index.html", "<!doctype html><html><body><main style=\"height:1200px\"><h1>Arena</h1></main></body></html>");
"#,
        )
        .unwrap();
        // Generate the lockfile outside the worker; install has no deps.
        let lock = std::process::Command::new("pnpm")
            .args(["install", "--lockfile-only", "--ignore-scripts"])
            .current_dir(&workspace)
            .status()
            .expect("pnpm is required for ARENA_REAL_PREVIEW=1");
        assert!(lock.success(), "pnpm lockfile generation failed");

        let task = RunSpecTask {
            id: "real-preview".into(),
            version: 1,
            system_prompt: String::new(),
            prompt: String::new(),
            prompt_sha256: String::new(),
            dependencies: BTreeMap::new(),
            dev_dependencies: BTreeMap::new(),
            source_max_bytes: None,
        };
        let cancel = CancellationToken::new();
        let build = run_build(
            &SandboxBuildRunner,
            &BuildContext {
                workspace: workspace.clone(),
                work_root: dir.path().to_path_buf(),
                store_dir: dir.path().join(".pnpm-store"),
                home_dir: dir.path().join(".home"),
                tmp_dir: dir.path().join("tmp"),
                capture_dir: dir.path().join("capture"),
                run_as_uid: None,
                run_as_gid: None,
                timeout: Duration::from_secs(120),
                cancel: cancel.clone(),
            },
            &task,
        )
        .await;
        assert_eq!(
            build.status,
            BuildStatus::Success,
            "install: {}\nbuild: {}",
            build.install_log,
            build.build_log
        );

        let preview = package_preview(
            &PreviewContext {
                workspace: &workspace,
                work_root: dir.path(),
                out_dir: &workspace.join("out"),
                preview_dir: &dir.path().join("preview"),
                tmp_dir: &dir.path().join("tmp"),
                capture_dir: &dir.path().join("capture"),
                screenshot_dir: &dir.path().join("screenshots"),
                home_dir: &dir.path().join(".home"),
                export_run_id: "website_2026-12-01T12-00-00-000Z",
                provider_id: "mock",
                model_id: "mock-1",
                task_id: "real-preview",
                run_as_uid: None,
                run_as_gid: None,
                timeout: Duration::from_secs(120),
                max_bytes: 1024 * 1024,
                cancel: cancel.clone(),
            },
            &PlaywrightScreenshotter,
            &build,
        )
        .await;
        assert_eq!(
            preview.status,
            PreviewStatus::Success,
            "{:?}",
            preview.error
        );
        let desktop = preview.desktop_png.expect("desktop screenshot");
        let mobile = preview.mobile_png.expect("mobile screenshot");
        assert!(desktop.starts_with(PNG_MAGIC));
        assert!(mobile.starts_with(PNG_MAGIC));
        let (desktop_width, desktop_height) = png_dimensions(&desktop);
        let (mobile_width, mobile_height) = png_dimensions(&mobile);
        assert_eq!(desktop_width, DESKTOP_VIEWPORT.0);
        assert!(desktop_height >= DESKTOP_VIEWPORT.1, "{desktop_height}");
        assert_eq!(mobile_width, MOBILE_VIEWPORT.0);
        assert!(mobile_height >= MOBILE_VIEWPORT.1, "{mobile_height}");
    }

    fn png_dimensions(bytes: &[u8]) -> (u32, u32) {
        assert!(bytes.len() >= 24, "short PNG");
        let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
        let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
        (width, height)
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
