//! Allowlisted, sandboxed process execution for the `run_command` tool.
//!
//! - argv[0] must match the allowlist exactly (no shell interpretation);
//! - the binary is resolved by scanning `PATH` manually so a hostile
//!   `PATH` cannot smuggle anything in;
//! - the child runs with an *empty* environment (no runner secrets) plus a
//!   minimal bootstrap set (`PATH`, `HOME` inside the workspace, `TMPDIR`);
//! - cwd is the workspace jail root;
//! - every command has a timeout; on expiry the whole process group is
//!   killed (children included);
//! - stdout/stderr are captured to files in an explicit capture directory.
//!   The runner's default is the workspace `.tmp`; the arena worker passes a
//!   separate root-owned 0700 directory so the (root) worker can create
//!   captures even when the child's agent-owned `TMPDIR` is 0700. The child
//!   still receives the agent-owned tmp directory as `TMPDIR`; captures are
//!   inherited file descriptors, not paths the child needs to open.

use lmhub_core::{CoreError, Result};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct CommandOutcome {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout_path: PathBuf,
    pub stderr_path: PathBuf,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
}

/// Resource limits installed in the child before exec.
///
/// Agent tool commands keep the historical 2 GiB / 64 MiB / 1024 limits; the
/// worker's fixed commands opt into [`CommandLimits::worker`] (install) and
/// [`CommandLimits::build`] (Next.js) so they are not starved by limits meant
/// for model-issued commands.
///
/// Screenshots use [`CommandLimits::screenshot`]: Chromium reserves a very
/// large *virtual* address space (several GiB of mappings before it starts),
/// so an `RLIMIT_AS` tuned for a build makes it crash with SIGTRAP. The
/// screenshot command therefore leaves `RLIMIT_AS` unlimited and relies on
/// the container memory cgroup (`--memory 4g`) as the real memory bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandLimits {
    /// `RLIMIT_AS`; `0` means "leave the inherited limit alone" (unlimited in
    /// the worker container).
    pub address_space_bytes: u64,
    pub file_size_bytes: u64,
    pub open_files: u64,
}

impl CommandLimits {
    /// Limits for the fixed offline `pnpm install` command.
    ///
    /// Install is a small metadata/hardlink pass and fits in the historical
    /// 4 GiB address-space guard. The container's 4 GiB memory cgroup remains
    /// the real memory bound; [`Self::build`] uses a larger guard because
    /// Next.js/Turbopack does not fit here.
    pub const fn worker() -> Self {
        Self {
            address_space_bytes: 4 * 1024 * 1024 * 1024,
            file_size_bytes: 512 * 1024 * 1024,
            open_files: 4096,
        }
    }

    /// Limits for the fixed `pnpm build` command.
    ///
    /// `next build` intermittently aborts with a Rust `memory allocation
    /// failed` under a 4 GiB `RLIMIT_AS` even when the cgroup did not
    /// OOM-kill anything (Turbopack's Rust SWC workers reserve large
    /// mappings). 8 GiB keeps the finite guard while making the trusted
    /// offline build deterministic; the 4 GiB memory cgroup remains the real
    /// memory bound.
    pub const fn build() -> Self {
        Self {
            address_space_bytes: 8 * 1024 * 1024 * 1024,
            file_size_bytes: 512 * 1024 * 1024,
            open_files: 4096,
        }
    }

    /// Limits for the trusted Playwright/Chromium screenshot command.
    ///
    /// Address space is deliberately unlimited (see the type docs); the file
    /// size and open-file caps still contain a runaway capture.
    pub const fn screenshot() -> Self {
        Self {
            address_space_bytes: 0,
            file_size_bytes: 512 * 1024 * 1024,
            open_files: 4096,
        }
    }
}

impl Default for CommandLimits {
    fn default() -> Self {
        Self {
            address_space_bytes: 2 * 1024 * 1024 * 1024,
            file_size_bytes: 64 * 1024 * 1024,
            open_files: 1024,
        }
    }
}

impl CommandOutcome {
    pub fn success(&self) -> bool {
        !self.timed_out && self.exit_code == Some(0)
    }
}

fn is_executable(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(meta) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                meta.is_file() && meta.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            {
                meta.is_file()
            }
        }
        Err(_) => false,
    }
}

/// Resolve `program` against the allowlist and PATH. Returns the absolute
/// binary path.
fn resolve_binary(program: &str, allowed: &[String]) -> Result<PathBuf> {
    if program.is_empty() || program.contains(['/', '\\']) {
        return Err(CoreError::Sandbox(format!(
            "invalid program name {program:?}; pass a bare command like \"node\""
        )));
    }
    if !allowed.iter().any(|a| a == program) {
        return Err(CoreError::Sandbox(format!(
            "command {program:?} is not on the allowlist {:?}",
            allowed
        )));
    }
    resolve_on_path(program).ok_or_else(|| {
        // Allowlisted but absent: infrastructure problem, not a policy violation.
        CoreError::SandboxUnavailable(format!(
            "allowlisted command {program:?} not found on this machine"
        ))
    })
}

fn resolve_on_path(program: &str) -> Option<PathBuf> {
    let path_var = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
    for dir in path_var.split(':').filter(|d| !d.is_empty()) {
        let candidate = Path::new(dir).join(program);
        if is_executable(&candidate) {
            return candidate.canonicalize().ok();
        }
    }
    None
}

/// Resolve a fixed command (worker build/screenshot) without a model-owned
/// allowlist. The caller chooses the argv; a bare name is resolved on PATH and
/// an absolute path is accepted when it is executable.
fn resolve_fixed_binary(program: &str) -> Result<PathBuf> {
    if program.is_empty() {
        return Err(CoreError::Sandbox("argv must not be empty".into()));
    }
    let candidate = Path::new(program);
    if program.contains(['/', '\\']) {
        if is_executable(candidate) {
            return candidate
                .canonicalize()
                .map_err(CoreError::Io)
                .map_err(|e| CoreError::SandboxUnavailable(format!("cannot resolve binary: {e}")));
        }
        return Err(CoreError::SandboxUnavailable(format!(
            "fixed command {program:?} is not executable"
        )));
    }
    resolve_on_path(program).ok_or_else(|| {
        CoreError::SandboxUnavailable(format!(
            "fixed command {program:?} not found on this machine"
        ))
    })
}

/// Run one allowlisted command inside the workspace.
///
/// `out_id` must be unique per invocation; capture files land in
/// `capture_dir` (the child's `TMPDIR` is still `tmp_dir`). When
/// [`crate::runtime::SandboxRuntime::Bwrap`] is active the command runs
/// inside bubblewrap (user/pid/ipc/uts namespaces, read-only system dirs,
/// writable workspace only); otherwise it runs directly with rlimits +
/// seccomp as the isolation layer.
///
/// `run_as_uid`/`run_as_gid` drop privileges in the child before exec
/// (worker mode): supplementary groups are cleared, then `setgid`, then
/// `setuid`, before the rlimits/seccomp filter are installed.
#[allow(clippy::too_many_arguments)]
pub async fn run_allowlisted(
    argv: &[String],
    allowed: &[String],
    jail_root: &Path,
    cwd: &Path,
    tmp_dir: &Path,
    capture_dir: &Path,
    home_dir: &Path,
    timeout: Duration,
    out_id: &str,
    runtime: &crate::runtime::SandboxRuntime,
    run_as_uid: Option<u32>,
    run_as_gid: Option<u32>,
    limits: CommandLimits,
) -> Result<CommandOutcome> {
    run_internal(
        argv,
        Some(allowed),
        jail_root,
        cwd,
        tmp_dir,
        capture_dir,
        home_dir,
        timeout,
        out_id,
        runtime,
        run_as_uid,
        run_as_gid,
        &[],
        limits,
    )
    .await
}

/// Run one fixed worker command (offline install/build, screenshots).
///
/// Unlike [`run_allowlisted`] there is no model-owned allowlist: the worker
/// chooses the argv. The same rlimits, seccomp filter, clean environment,
/// timeout, process-group kill and optional UID/GID drop apply. Extra
/// environment entries are applied before the fixed `PATH`/`HOME`/`TMPDIR`
/// values, which always win.
#[allow(clippy::too_many_arguments)]
pub async fn run_fixed_command(
    argv: &[String],
    jail_root: &Path,
    cwd: &Path,
    tmp_dir: &Path,
    capture_dir: &Path,
    home_dir: &Path,
    timeout: Duration,
    out_id: &str,
    runtime: &crate::runtime::SandboxRuntime,
    run_as_uid: Option<u32>,
    run_as_gid: Option<u32>,
    extra_env: &[(String, String)],
    limits: CommandLimits,
) -> Result<CommandOutcome> {
    run_internal(
        argv,
        None,
        jail_root,
        cwd,
        tmp_dir,
        capture_dir,
        home_dir,
        timeout,
        out_id,
        runtime,
        run_as_uid,
        run_as_gid,
        extra_env,
        limits,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_internal(
    argv: &[String],
    allowed: Option<&[String]>,
    jail_root: &Path,
    cwd: &Path,
    tmp_dir: &Path,
    capture_dir: &Path,
    home_dir: &Path,
    timeout: Duration,
    out_id: &str,
    runtime: &crate::runtime::SandboxRuntime,
    run_as_uid: Option<u32>,
    run_as_gid: Option<u32>,
    extra_env: &[(String, String)],
    limits: CommandLimits,
) -> Result<CommandOutcome> {
    let Some(program) = argv.first() else {
        return Err(CoreError::Sandbox("argv must not be empty".into()));
    };
    // The caller resolves `cwd` inside the jail; refuse anything else.
    if !cwd.starts_with(jail_root) {
        return Err(CoreError::Sandbox(format!(
            "cwd escapes the workspace: {:?}",
            cwd
        )));
    }
    let resolved = match allowed {
        Some(allowed) => resolve_binary(program, allowed)?,
        None => resolve_fixed_binary(program)?,
    };

    std::fs::create_dir_all(tmp_dir)?;
    std::fs::create_dir_all(capture_dir)?;
    std::fs::create_dir_all(home_dir)?;
    let stdout_path = capture_dir.join(format!("{out_id}.out"));
    let stderr_path = capture_dir.join(format!("{out_id}.err"));
    let stdout_file = create_capture_file(&stdout_path)?;
    let stderr_file = create_capture_file(&stderr_path)?;

    const MINIMAL_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
    // nvm/homebrew/asdf installs live outside the minimal set; prepend the
    // resolved binary's directory so `npm` finds its own `node`.
    let bin_dir = resolved
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let child_path = if bin_dir.is_empty() {
        MINIMAL_PATH.to_string()
    } else {
        format!("{bin_dir}:{MINIMAL_PATH}")
    };

    use tokio::process::Command;
    let mut cmd = Command::new(&resolved);
    // Inside bubblewrap the jail root is the only writable location; the
    // resolved binary's prefix is bound read-only so nvm/homebrew installs
    // stay visible to `node`/`npm`/`npx`.
    if let crate::runtime::SandboxRuntime::Bwrap(bwrap) = runtime {
        cmd = Command::new(bwrap);
        let mut inner: Vec<String> = Vec::with_capacity(argv.len() + 24);
        inner.extend([
            "--die-with-parent".into(),
            "--unshare-user".into(),
            "--unshare-pid".into(),
            "--unshare-ipc".into(),
            "--unshare-uts".into(),
            "--ro-bind".into(),
            "/usr".into(),
            "/usr".into(),
            "--ro-bind".into(),
            "/bin".into(),
            "/bin".into(),
            "--ro-bind".into(),
            "/lib".into(),
            "/lib".into(),
            "--ro-bind".into(),
            "/lib64".into(),
            "/lib64".into(),
            "--ro-bind".into(),
            "/etc".into(),
            "/etc".into(),
            "--proc".into(),
            "/proc".into(),
            "--dev".into(),
            "/dev".into(),
            "--tmpfs".into(),
            "/tmp".into(),
            "--tmpfs".into(),
            "/run".into(),
        ]);
        // Bind the binary's prefix (parent of the bin dir) read-only, unless
        // it is already covered by a bound system dir.
        let prefix = resolved.parent().and_then(|p| p.parent());
        if let Some(prefix) = prefix {
            let prefix_str = prefix.to_string_lossy().to_string();
            if prefix != Path::new("/")
                && !["/usr", "/bin", "/lib", "/lib64"]
                    .iter()
                    .any(|d| prefix.starts_with(d))
            {
                inner.extend(["--ro-bind".into(), prefix_str.clone(), prefix_str]);
            }
        }
        inner.extend([
            "--bind".into(),
            jail_root.to_string_lossy().to_string(),
            jail_root.to_string_lossy().to_string(),
            "--chdir".into(),
            cwd.to_string_lossy().to_string(),
            "--".into(),
            resolved.to_string_lossy().to_string(),
        ]);
        inner.extend(argv[1..].iter().cloned());
        cmd.args(&inner);
    } else {
        cmd.args(&argv[1..]);
    }
    cmd.current_dir(cwd).env_clear();
    for (key, value) in extra_env {
        // Fixed sandbox values below always win; a caller can never move the
        // child's HOME/TMPDIR/PATH outside the worker layout.
        if matches!(key.as_str(), "PATH" | "HOME" | "TMPDIR" | "LANG" | "LC_ALL") {
            continue;
        }
        cmd.env(key, value);
    }
    cmd.env("PATH", &child_path)
        .env("HOME", home_dir)
        .env("TMPDIR", tmp_dir)
        .env("LANG", "C.UTF-8")
        .env("LC_ALL", "C.UTF-8")
        .stdin(std::process::Stdio::null())
        .stdout(stdout_file)
        .stderr(stderr_file)
        // If the agent loop is cancelled/timed out and this future is
        // dropped, do not leave an orphan running.
        .kill_on_drop(true);

    #[cfg(unix)]
    {
        // New process group => we can kill the entire subtree on timeout.
        cmd.process_group(0);
        // Hard resource limits so a hostile command cannot OOM the host,
        // fill the disk, or fork-bomb before the wall-clock timeout fires.
        let cpu_secs = timeout.as_secs().saturating_add(5).max(60);
        let install_seccomp = !runtime.is_bwrap();
        unsafe {
            cmd.pre_exec(move || {
                // Worker mode: drop privileges before anything else, in the
                // required order. `setgroups` must precede `setgid`/`setuid`
                // or the saved root identity would keep the child privileged.
                if (run_as_uid.is_some() || run_as_gid.is_some())
                    && libc::setgroups(0, std::ptr::null()) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                if let Some(gid) = run_as_gid {
                    if libc::setgid(gid) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                if let Some(uid) = run_as_uid {
                    if libc::setuid(uid) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                set_rlimit(libc::RLIMIT_AS as u64, limits.address_space_bytes);
                set_rlimit(libc::RLIMIT_CPU as u64, cpu_secs);
                set_rlimit(libc::RLIMIT_FSIZE as u64, limits.file_size_bytes);
                // Deliberately NO `RLIMIT_NPROC`: it counts tasks per *real
                // UID* (globally, not per process group), so on a machine
                // whose user already runs hundreds of tasks it makes even
                // bwrap's own namespace `clone` fail with EAGAIN. Fork bombs
                // are contained by the process-group SIGTERM/SIGKILL on
                // timeout plus the address-space/CPU limits; in legacy mode
                // seccomp additionally denies namespace-creating clone flags.
                set_rlimit(libc::RLIMIT_NOFILE as u64, limits.open_files);
                if install_seccomp {
                    // Only in legacy mode: bwrap itself needs unshare/clone-
                    // with-namespace-flags to create its sandbox, so the
                    // seccomp deny-list cannot apply to the wrapper. Under
                    // bwrap the same surface (ptrace, cross-process memory
                    // access, mounting host paths, namespace escapes) is
                    // already blocked by the pid/userns split + caps.
                    install_seccomp_filter();
                }
                Ok(())
            });
        }
    }

    let started = Instant::now();
    let mut child = cmd.spawn().map_err(|e| {
        // A missing/permission-denied program is an infrastructure failure,
        // not a sandbox-policy violation: don't inflate violation counts.
        CoreError::SandboxUnavailable(format!("failed to spawn {:?}: {e}", program))
    })?;

    let pid = child.id().unwrap_or(0);
    // While armed, dropping this guard SIGKILLs the whole process group
    // (covers loop cancellation and any other early return).
    let mut group_guard = ProcessGroupGuard::new(pid);

    enum WaitResult {
        TimedOut,
        Finished(std::process::ExitStatus),
        Failed(String),
    }

    let wait_result: WaitResult = {
        let wait = async {
            loop {
                match child.wait().await {
                    Ok(status) => break Ok(status),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => break Err(CoreError::Sandbox(format!("wait failed: {e}"))),
                }
            }
        };
        tokio::pin!(wait);
        match tokio::time::timeout(timeout, &mut wait).await {
            Err(_elapsed) => WaitResult::TimedOut,
            Ok(Ok(status)) => WaitResult::Finished(status),
            Ok(Err(e)) => WaitResult::Failed(e.to_string()),
        }
    };

    let timed_out = matches!(wait_result, WaitResult::TimedOut);
    if timed_out {
        #[cfg(unix)]
        {
            terminate_group(pid);
            let exited = tokio::time::timeout(Duration::from_secs(2), child.wait())
                .await
                .is_ok();
            if !exited {
                tracing::warn!(?pid, "run_command ignored SIGTERM; sending SIGKILL");
                kill_group(pid);
                // Reap after killing so no zombie remains.
                let _ = child.wait().await;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = child.kill().await;
        }
    }
    if let WaitResult::Failed(msg) = &wait_result {
        // Child may still be running; the guard's Drop kills the group.
        return Err(CoreError::Sandbox(msg.clone()));
    }
    // Child is reaped: disarming prevents signaling a recycled pid/group.
    group_guard.disarm();
    let exit_code = match &wait_result {
        WaitResult::Finished(status) => status.code(),
        _ => None,
    };
    let duration_ms = started.elapsed().as_millis() as u64;
    let stdout_bytes = file_len(&stdout_path);
    let stderr_bytes = file_len(&stderr_path);

    Ok(CommandOutcome {
        exit_code,
        timed_out,
        duration_ms,
        stdout_path,
        stderr_path,
        stdout_bytes,
        stderr_bytes,
    })
}

/// While armed, `Drop` SIGKILLs the child's whole process group. This covers
/// loop cancellation and any early-return path without relying on tokio's
/// `kill_on_drop`, which only kills the direct child.
struct ProcessGroupGuard(Option<u32>);

impl ProcessGroupGuard {
    fn new(pid: u32) -> Self {
        // `kill(0, …)` targets our own process group: a missing child id
        // (pid 0) must never arm the guard, or cancelling would SIGKILL the
        // runner itself.
        Self(if pid == 0 { None } else { Some(pid) })
    }

    /// Call only after the child has been reaped, so a recycled pid/group
    /// cannot be signaled by the guard's `Drop`.
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take() {
            kill_group(pid);
        }
    }
}

/// SIGKILL the whole process group (negative pid targets the group created
/// via `process_group(0)`). Probes with `kill(pid, 0)` first so a group that
/// no longer exists is never signaled. pid 0 is refused (it means "our own
/// group").
#[cfg(unix)]
fn kill_group(pid: u32) {
    if pid == 0 {
        return;
    }
    let group = -(pid as libc::pid_t);
    if unsafe { libc::kill(group, 0) } == -1 {
        return;
    }
    unsafe {
        libc::kill(group, libc::SIGKILL);
    }
}

/// SIGTERM the whole process group (grace period before SIGKILL). pid 0 is
/// refused for the same reason as [`kill_group`].
#[cfg(unix)]
fn terminate_group(pid: u32) {
    if pid == 0 {
        return;
    }
    let group = -(pid as libc::pid_t);
    if unsafe { libc::kill(group, 0) } == -1 {
        return;
    }
    tracing::warn!(?pid, "run_command timed out; terminating process group");
    unsafe {
        libc::kill(group, libc::SIGTERM);
    }
}

#[cfg(unix)]
fn set_rlimit(resource: u64, value: u64) {
    // `0` means "unlimited" for the caller and "leave the inherited limit
    // alone" here. Raising a soft limit above the inherited hard limit would
    // fail anyway, and the container's memory cgroup is the real bound for
    // Chromium. Keeping the inherited (unlimited) value avoids turning
    // `CommandLimits::screenshot()` into a surprise crash under a host that
    // already caps RLIMIT_AS.
    if value == 0 {
        return;
    }
    let limit = libc::rlimit {
        rlim_cur: value,
        rlim_max: value,
    };
    unsafe {
        // Linux-gnu libc models the resource argument as u32; other unixes
        // (musl, macOS, BSD) use c_int.
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        libc::setrlimit(resource as u32, &limit);
        #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
        libc::setrlimit(resource as libc::c_int, &limit);
    }
}

/// Install a seccomp-BPF deny-list in the pre-exec child (legacy mode only —
/// under bwrap the namespace split provides the same protections):
/// - no new privileges (required for filter installation);
/// - `clone` with any namespace flag is denied (no nested namespaces);
/// - dangerous syscalls return EPERM: tracing, cross-process memory access,
///   mounts, kernel module/trace/cgroup manipulation, io_uring, bpf,
///   userfaultfd, perf, handle-based fd escapes, `unshare`/`setns`.
///
/// Default action is ALLOW, so a missed syscall never breaks node/npm/npx.
/// Only compiled for the release targets (linux x86_64 / aarch64); other
/// platforms get no filter (documented limitation).
#[cfg(target_os = "linux")]
fn install_seccomp_filter() {
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    return; // unsupported arch — no filter (documented)

    let mut program = seccomp_program();
    let prog = libc::sock_fprog {
        len: program.len() as u16,
        filter: program.as_mut_ptr(),
    };
    unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
        // libc does not expose seccomp(2) on all linux targets; call it via
        // the raw syscall (SYS_seccomp is defined per-arch).
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            0,
            &prog as *const _ as *mut libc::c_void,
        );
    }
}

/// Classic-BPF program for [`install_seccomp_filter`], separated so tests can
/// assert the encoded policy without installing it.
#[cfg(target_os = "linux")]
fn seccomp_program() -> Vec<libc::sock_filter> {
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        Vec::new()
    }
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        #[cfg(target_arch = "x86_64")]
        const ARCH: u32 = 0xC0_00_00_3E; // AUDIT_ARCH_X86_64
        #[cfg(target_arch = "aarch64")]
        const ARCH: u32 = 0xC0_00_00_B7; // AUDIT_ARCH_AARCH64

        #[cfg(target_arch = "x86_64")]
        const DENIED: &[u32] = &[
            101, 310, 311, 165, 166, 155, 246, 320, 175, 313, 176, 321, 323, 298, 304, 303, 425,
            426, 427, 272, 308,
        ];
        #[cfg(target_arch = "aarch64")]
        const DENIED: &[u32] = &[
            117, 270, 271, 40, 39, 41, 104, 294, 105, 273, 106, 280, 282, 241, 304, 303, 425, 426,
            427, 97, 268,
        ];
        #[cfg(target_arch = "x86_64")]
        const CLONE_NR: u32 = 56;
        #[cfg(target_arch = "aarch64")]
        const CLONE_NR: u32 = 220;
        // clone3 shares the same syscall number on the release targets.
        const CLONE3_NR: u32 = 435;
        // CLONE_NEWUSER|NEWNS|NEWPID|NEWNET|NEWIPC|NEWUTS|NEWCGROUP|NEWTIME
        const CLONE_NEW_MASK: u32 = 0x7E_02_00_80;
        const RET_ERRNO_ENOSYS: u32 = 0x0005_0026;

        // Classic BPF encoding for seccomp_data.
        const LD_ABS_ARCH: u16 = 0x20; // BPF_LD|BPF_W|BPF_ABS, offset 4
        const LD_ABS_NR: u16 = 0x20; // offset 0
        const LD_ABS_ARG0: u16 = 0x20; // offset 16
        const JEQ_K: u16 = 0x15; // BPF_JMP|BPF_JEQ|BPF_K
        const JA: u16 = 0x05; // BPF_JMP|BPF_JA
        const AND_K: u16 = 0x54; // BPF_ALU|BPF_AND|BPF_K
        const RET_K: u16 = 0x06; // BPF_RET|BPF_K
        const RET_ALLOW: u32 = 0x7FFF_0000;
        const RET_ERRNO_EPERM: u32 = 0x0005_0001;
        const RET_KILL: u32 = 0x8000_0000;

        let ins = |code: u16, jt: u8, jf: u8, k: u32| libc::sock_filter { code, jt, jf, k };

        // Jump targets are resolved as `i + 1 + jt` (JA: `i + 1 + k`) and must
        // land strictly inside the program — every jt below accounts for that.
        let mut f: Vec<libc::sock_filter> = Vec::with_capacity(11 + DENIED.len() * 3);
        f.push(ins(LD_ABS_ARCH, 0, 0, 4));
        f.push(ins(JEQ_K, 1, 0, ARCH)); // arch ok → skip the kill
        f.push(ins(RET_K, 0, 0, RET_KILL));
        f.push(ins(LD_ABS_NR, 0, 0, 0));
        for nr in DENIED {
            f.push(ins(JEQ_K, 1, 0, *nr)); // match → the RET right below
            f.push(ins(JA, 0, 0, 1)); // no match → next syscall's JEQ
            f.push(ins(RET_K, 0, 0, RET_ERRNO_EPERM));
        }
        // clone(nr == CLONE_NR): inspect flags in args[0]. `clone` must NOT be
        // in DENIED above — a blanket deny would make this check unreachable
        // (and break every pthread_create fallback).
        f.push(ins(JEQ_K, 1, 0, CLONE_NR));
        f.push(ins(JA, 0, 0, 4)); // not clone → skip the flags check
        f.push(ins(LD_ABS_ARG0, 0, 0, 16));
        f.push(ins(AND_K, 0, 0, CLONE_NEW_MASK));
        f.push(ins(JEQ_K, 1, 0, 0)); // clean flags → allow
        f.push(ins(RET_K, 0, 0, RET_ERRNO_EPERM));
        // clone3(nr == CLONE3_NR): always ENOSYS, so glibc falls back to the
        // already-filtered clone() instead of hard-failing. (Its flags live
        // behind a pointer, so they cannot be inspected here.)
        f.push(ins(JEQ_K, 1, 0, CLONE3_NR));
        f.push(ins(JA, 0, 0, 1));
        f.push(ins(RET_K, 0, 0, RET_ERRNO_ENOSYS));
        f.push(ins(RET_K, 0, 0, RET_ALLOW));
        f
    }
}

#[cfg(not(target_os = "linux"))]
fn install_seccomp_filter() {
    // No seccomp outside Linux (documented limitation).
}

fn file_len(path: &Path) -> u64 {
    std::fs::symlink_metadata(path)
        .map(|metadata| {
            if metadata.is_file() {
                metadata.len()
            } else {
                0
            }
        })
        .unwrap_or(0)
}

/// Create a root-owned capture file inside the agent-writable tmp directory.
///
/// `O_NOFOLLOW` refuses a pre-planted symlink (the agent knows the deterministic
/// `out_id` names); the pre-check and post-open `fstat` reject any other
/// non-regular file. A regular file from a previous invocation is truncated.
fn create_capture_file(path: &Path) -> Result<std::fs::File> {
    if let Ok(metadata) = std::fs::symlink_metadata(path) {
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(CoreError::SandboxUnavailable(format!(
                "capture path {} is not a safe regular file",
                path.display()
            )));
        }
    }
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .map_err(|error| {
                CoreError::SandboxUnavailable(format!(
                    "cannot create capture file {}: {error}",
                    path.display()
                ))
            })?
    };
    #[cfg(not(unix))]
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(|error| {
            CoreError::SandboxUnavailable(format!(
                "cannot create capture file {}: {error}",
                path.display()
            ))
        })?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(CoreError::SandboxUnavailable(format!(
            "capture path {} is not a regular file",
            path.display()
        )));
    }
    Ok(file)
}

/// Open a capture file for reading without following a symlink. The worker
/// (root) reads files inside the agent-owned tmp directory; a replaced capture
/// path must never redirect that read to a private artifact.
fn open_capture_read(path: &Path) -> Option<std::fs::File> {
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
    Some(file)
}

/// Read up to `max_bytes` from the tail of a capture file without loading
/// the whole file into memory (capture size is attacker-controlled).
pub fn read_capture_tail(path: &Path, max_bytes: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Some(mut file) = open_capture_read(path) else {
        return String::new();
    };
    let Ok(meta) = file.metadata() else {
        return String::new();
    };
    let len = meta.len();
    let skip = len.saturating_sub(max_bytes);
    if skip > 0 && file.seek(SeekFrom::Start(skip)).is_err() {
        return String::new();
    }
    let mut bytes = Vec::with_capacity(skip.min(max_bytes) as usize);
    if file.take(max_bytes).read_to_end(&mut bytes).is_err() {
        return String::new();
    }
    let mut text = String::from_utf8_lossy(&bytes).to_string();
    if skip > 0 {
        text.insert_str(0, "[...truncated...]\n");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::SandboxRuntime;

    /// Run every behavioral test under both backends when bwrap is usable.
    fn runtimes() -> Vec<SandboxRuntime> {
        let mut rt: Vec<SandboxRuntime> = vec![SandboxRuntime::Legacy];
        let (detected, _warnings) = crate::runtime::detect("auto");
        if detected.is_bwrap() {
            rt.push(detected);
        }
        rt
    }

    async fn run(
        runtime: &SandboxRuntime,
        argv: &[String],
        dir: &Path,
        id: &str,
        timeout: Duration,
    ) -> Result<CommandOutcome> {
        run_allowlisted(
            argv,
            &["node".to_string()],
            dir,
            dir,
            &dir.join("t"),
            &dir.join("c"),
            &dir.join("h"),
            timeout,
            id,
            runtime,
            None,
            None,
            CommandLimits::default(),
        )
        .await
    }

    #[tokio::test]
    async fn rejects_non_allowlisted_commands() {
        let tmp = tempfile::tempdir().unwrap();
        let err = run_allowlisted(
            &["curl".to_string(), "http://evil".to_string()],
            &["node".to_string()],
            tmp.path(),
            tmp.path(),
            &tmp.path().join("t"),
            &tmp.path().join("c"),
            &tmp.path().join("h"),
            Duration::from_secs(5),
            "x1",
            &SandboxRuntime::Legacy,
            None,
            None,
            CommandLimits::default(),
        )
        .await;
        assert!(err.is_err());
        assert!(
            matches!(err.unwrap_err(), CoreError::Sandbox(_)),
            "must be a sandbox violation"
        );
    }

    #[tokio::test]
    async fn missing_binary_is_unavailable_not_a_violation() {
        let tmp = tempfile::tempdir().unwrap();
        let program = "definitely-not-installed-lmhub-xyz";
        let err = run_allowlisted(
            &[program.to_string()],
            &[program.to_string()],
            tmp.path(),
            tmp.path(),
            &tmp.path().join("t"),
            &tmp.path().join("c"),
            &tmp.path().join("h"),
            Duration::from_secs(5),
            "x1b",
            &SandboxRuntime::Legacy,
            None,
            None,
            CommandLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, CoreError::SandboxUnavailable(_)),
            "missing binary must not be a policy violation: {err:?}"
        );
        assert_eq!(err.kind(), "sandbox_unavailable");
    }

    #[tokio::test]
    async fn runs_allowlisted_command_with_clean_env() {
        for runtime in runtimes() {
            let tmp = tempfile::tempdir().unwrap();
            std::env::set_var("LMHUB_PROC_TEST_SECRET", "abc123");
            let out = run(
                &runtime,
                &[
                    "node".to_string(),
                    "-e".to_string(),
                    "console.log(Object.keys(process.env).join(','))".to_string(),
                ],
                tmp.path(),
                "x2",
                Duration::from_secs(30),
            )
            .await
            .unwrap();
            assert_eq!(
                out.exit_code,
                Some(0),
                "node should run under {runtime:?}\nstdout: {}\nstderr: {}",
                read_capture_tail(&out.stdout_path, 2_000),
                read_capture_tail(&out.stderr_path, 4_000)
            );
            let envs = read_capture_tail(&out.stdout_path, 10_000);
            assert!(
                !envs.contains("LMHUB_PROC_TEST_SECRET"),
                "env must be clean: {envs}"
            );
            assert!(envs.contains("HOME") || envs.contains("PATH"), "{envs}");
        }
    }

    #[tokio::test]
    async fn fixed_command_applies_extra_env_but_never_overrides_home() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let out = run_fixed_command(
            &[
                "node".to_string(),
                "-e".to_string(),
                "console.log(process.env.ARENA_BUILD_FLAG); console.log(process.env.HOME)"
                    .to_string(),
            ],
            tmp.path(),
            tmp.path(),
            &tmp.path().join("t"),
            &tmp.path().join("c"),
            &home,
            Duration::from_secs(30),
            "x2b",
            &SandboxRuntime::Legacy,
            None,
            None,
            &[
                ("ARENA_BUILD_FLAG".into(), "1".into()),
                ("HOME".into(), "/etc".into()),
            ],
            CommandLimits::worker(),
        )
        .await
        .unwrap();
        assert_eq!(out.exit_code, Some(0));
        let text = read_capture_tail(&out.stdout_path, 2_000);
        assert!(text.contains('1'), "{text}");
        assert!(text.contains(&home.to_string_lossy().to_string()), "{text}");
        assert!(!text.contains("/etc"), "{text}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn capture_file_symlinks_are_refused_without_touching_the_target() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("h");
        let target = tmp.path().join("target.txt");
        std::fs::write(&target, "ORIGINAL").unwrap();

        // stdout capture path
        symlink(&target, tmp.path().join("cap.out")).unwrap();
        let error = run_fixed_command(
            &["node".to_string(), "--version".to_string()],
            tmp.path(),
            tmp.path(),
            tmp.path(),
            tmp.path(),
            &home,
            Duration::from_secs(5),
            "cap",
            &SandboxRuntime::Legacy,
            None,
            None,
            &[],
            CommandLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, CoreError::SandboxUnavailable(_)),
            "{error:?}"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "ORIGINAL");

        // stderr capture path (stdout is created first, then rejected).
        std::fs::remove_file(tmp.path().join("cap.out")).unwrap();
        symlink(&target, tmp.path().join("cap2.err")).unwrap();
        let error = run_fixed_command(
            &["node".to_string(), "--version".to_string()],
            tmp.path(),
            tmp.path(),
            tmp.path(),
            tmp.path(),
            &home,
            Duration::from_secs(5),
            "cap2",
            &SandboxRuntime::Legacy,
            None,
            None,
            &[],
            CommandLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, CoreError::SandboxUnavailable(_)),
            "{error:?}"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "ORIGINAL");
    }

    #[tokio::test]
    async fn fixed_command_installs_worker_resource_limits() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let out = run_fixed_command(
            &[
                "node".to_string(),
                "-e".to_string(),
                "console.log(require('fs').readFileSync('/proc/self/limits', 'utf8'))".to_string(),
            ],
            tmp.path(),
            tmp.path(),
            &tmp.path().join("t"),
            &tmp.path().join("c"),
            &tmp.path().join("h"),
            Duration::from_secs(30),
            "x2c",
            &SandboxRuntime::Legacy,
            None,
            None,
            &[],
            CommandLimits::worker(),
        )
        .await
        .unwrap();
        assert_eq!(out.exit_code, Some(0));
        let limits = read_capture_tail(&out.stdout_path, 10_000);
        let line = |prefix: &str| -> &str {
            limits
                .lines()
                .find(|line| line.starts_with(prefix))
                .unwrap_or_else(|| panic!("missing {prefix}: {limits}"))
        };
        assert!(line("Max address space").contains("4294967296"), "{limits}");
        assert!(line("Max file size").contains("536870912"), "{limits}");
        assert!(line("Max open files").contains("4096"), "{limits}");
    }

    #[test]
    fn screenshot_limits_leave_address_space_unlimited_with_bounded_files() {
        let limits = CommandLimits::screenshot();
        assert_eq!(limits.address_space_bytes, 0);
        assert_eq!(limits.file_size_bytes, 512 * 1024 * 1024);
        assert_eq!(limits.open_files, 4096);
        assert_ne!(
            limits,
            CommandLimits::worker(),
            "the build limits must not be reused for Chromium"
        );
    }

    #[test]
    fn build_limits_keep_a_finite_address_space_above_chromium_and_turbopack() {
        let build = CommandLimits::build();
        assert_eq!(build.address_space_bytes, 8 * 1024 * 1024 * 1024);
        assert_eq!(build.file_size_bytes, 512 * 1024 * 1024);
        assert_eq!(build.open_files, 4096);
        assert!(
            build.address_space_bytes > CommandLimits::worker().address_space_bytes,
            "Next.js/Turbopack aborts under the install 4 GiB RLIMIT_AS"
        );
    }

    #[tokio::test]
    async fn screenshot_limits_do_not_lower_the_inherited_address_space() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let out = run_fixed_command(
            &[
                "node".to_string(),
                "-e".to_string(),
                "console.log(require('fs').readFileSync('/proc/self/limits', 'utf8'))".to_string(),
            ],
            tmp.path(),
            tmp.path(),
            &tmp.path().join("t"),
            &tmp.path().join("c"),
            &tmp.path().join("h"),
            Duration::from_secs(30),
            "x2d",
            &SandboxRuntime::Legacy,
            None,
            None,
            &[],
            CommandLimits::screenshot(),
        )
        .await
        .unwrap();
        assert_eq!(out.exit_code, Some(0));
        let limits = read_capture_tail(&out.stdout_path, 10_000);
        let line = limits
            .lines()
            .find(|line| line.starts_with("Max address space"))
            .unwrap_or_else(|| panic!("missing address-space limit: {limits}"));
        if !line.contains("unlimited") {
            let value: u64 = line
                .split_whitespace()
                .find_map(|word| word.parse().ok())
                .unwrap_or(0);
            assert!(
                value > 8 * 1024 * 1024 * 1024,
                "screenshot RLIMIT_AS must not confine Chromium: {line}"
            );
        }
        assert!(
            line_for(&limits, "Max file size").contains("536870912"),
            "{limits}"
        );
        assert!(
            line_for(&limits, "Max open files").contains("4096"),
            "{limits}"
        );
    }

    fn line_for<'a>(limits: &'a str, prefix: &str) -> &'a str {
        limits
            .lines()
            .find(|line| line.starts_with(prefix))
            .unwrap_or_else(|| panic!("missing {prefix}: {limits}"))
    }

    /// The worker runs as root without `DAC_OVERRIDE`: its capture directory
    /// must be root-owned 0700 while the child's `TMPDIR` is agent-owned 0700.
    #[cfg(unix)]
    #[tokio::test]
    async fn captures_are_created_outside_an_agent_owned_tmpdir() {
        use std::os::unix::fs::{chown, PermissionsExt};
        if unsafe { libc::geteuid() } != 0 {
            return;
        }
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .map(|out| !out.status.success())
            .unwrap_or(true)
        {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let workspace = root.path().join("workspace");
        let tmp_dir = root.path().join("tmp");
        let capture_dir = root.path().join("capture");
        let home_dir = root.path().join("home");
        for dir in [&workspace, &tmp_dir, &capture_dir, &home_dir] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::set_permissions(&workspace, std::fs::Permissions::from_mode(0o777)).unwrap();
        for dir in [&workspace, &tmp_dir, &home_dir] {
            chown(dir, Some(1001), Some(1001)).unwrap();
        }
        for dir in [&tmp_dir, &capture_dir, &home_dir] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }

        let out = run_fixed_command(
            &["node".to_string(), "--version".to_string()],
            &workspace,
            &workspace,
            &tmp_dir,
            &capture_dir,
            &home_dir,
            Duration::from_secs(30),
            "split-capture",
            &SandboxRuntime::Legacy,
            Some(1001),
            Some(1001),
            &[],
            CommandLimits::worker(),
        )
        .await
        .unwrap();
        assert_eq!(
            out.exit_code,
            Some(0),
            "root must create captures without DAC_OVERRIDE: {}",
            read_capture_tail(&out.stderr_path, 4_000)
        );
        assert!(
            out.stdout_path.starts_with(&capture_dir),
            "capture left the root-owned directory: {}",
            out.stdout_path.display()
        );
        assert!(out.stdout_bytes > 0, "node --version produced no output");
        assert_eq!(
            std::fs::metadata(&capture_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert!(
            std::fs::read_dir(&tmp_dir).unwrap().next().is_none(),
            "the root worker must not write captures into the agent TMPDIR"
        );
    }

    #[tokio::test]
    async fn times_out_and_kills() {
        for runtime in runtimes() {
            let tmp = tempfile::tempdir().unwrap();
            let out = run(
                &runtime,
                &[
                    "node".to_string(),
                    "-e".to_string(),
                    "setTimeout(()=>{},60000)".to_string(),
                ],
                tmp.path(),
                "x3",
                Duration::from_secs(2),
            )
            .await
            .unwrap();
            assert!(out.timed_out, "under {runtime:?}");
            assert!(out.duration_ms >= 1900 && out.duration_ms < 5000);
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn seccomp_filter_is_installed_in_legacy_mode() {
        // Under bwrap the deny-list cannot apply (bwrap needs the very
        // syscalls it would block) — namespaces provide the isolation there.
        let tmp = tempfile::tempdir().unwrap();
        let out = run(
            &SandboxRuntime::Legacy,
            &[
                "node".to_string(),
                "-e".to_string(),
                "process.stdout.write(require('fs').readFileSync('/proc/self/status','utf8'))"
                    .to_string(),
            ],
            tmp.path(),
            "x4",
            Duration::from_secs(30),
        )
        .await
        .unwrap();
        let status = read_capture_tail(&out.stdout_path, 10_000);
        assert!(
            status.contains("Seccomp:\t2"),
            "seccomp mode 2 expected in legacy mode, got: {status}"
        );
    }

    #[tokio::test]
    async fn bwrap_blocks_writes_outside_the_workspace() {
        for runtime in runtimes() {
            if !runtime.is_bwrap() {
                continue; // legacy has no fs isolation
            }
            let tmp = tempfile::tempdir().unwrap();
            let out = run(
                &runtime,
                &[
                    "node".to_string(),
                    "-e".to_string(),
                    "require('fs').writeFileSync('/etc/lmhub-escape-test','x')".to_string(),
                ],
                tmp.path(),
                "x5",
                Duration::from_secs(30),
            )
            .await
            .unwrap();
            assert_ne!(
                out.exit_code,
                Some(0),
                "writing to /etc must fail under bwrap"
            );
        }
    }

    #[tokio::test]
    async fn bwrap_hides_host_processes() {
        for runtime in runtimes() {
            if !runtime.is_bwrap() {
                continue;
            }
            let tmp = tempfile::tempdir().unwrap();
            let out = run(
                &runtime,
                &[
                    "node".to_string(),
                    "-e".to_string(),
                    "process.stdout.write(require('fs').readdirSync('/proc').filter(x=>/^\\d+$/.test(x)).length.toString())"
                        .to_string(),
                ],
                tmp.path(),
                "x6",
                Duration::from_secs(30),
            )
            .await
            .unwrap();
            let count: usize = read_capture_tail(&out.stdout_path, 100)
                .trim()
                .parse()
                .unwrap_or(usize::MAX);
            assert!(
                count < 50,
                "sandboxed /proc must not expose the host process table (saw {count})"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn process_group_guard_refuses_pid_zero() {
        let mut guard = ProcessGroupGuard::new(0);
        assert!(
            guard.0.is_none(),
            "pid 0 must never arm the guard (kill(0) hits our own group)"
        );
        guard.disarm(); // no-op on an unarmed guard
                        // These are no-ops; if they were not, this test would SIGKILL the
                        // test runner's own process group.
        kill_group(0);
        terminate_group(0);
    }

    #[cfg(unix)]
    #[test]
    fn process_group_guard_arms_for_real_pids() {
        let guard = ProcessGroupGuard::new(4242);
        assert_eq!(guard.0, Some(4242));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn seccomp_program_denies_clone3_with_enosys() {
        let program = seccomp_program();
        let pos = program
            .iter()
            .position(|i| i.code == 0x15 && i.k == 435)
            .expect("clone3 syscall check must be present");
        assert_eq!(program[pos + 1].code, 0x05, "JA skips the ENOSYS return");
        assert_eq!(program[pos + 2].code, 0x06, "RET");
        assert_eq!(
            program[pos + 2].k,
            0x0005_0026,
            "clone3 must return ENOSYS so glibc falls back to clone"
        );
        // The namespace-flag check for clone(2) is still encoded.
        assert!(
            program
                .iter()
                .any(|i| i.code == 0x54 && i.k == 0x7E_02_00_80),
            "clone namespace-flag mask must stay"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn seccomp_flags_check_for_clone_is_reachable() {
        let program = seccomp_program();
        #[cfg(target_arch = "x86_64")]
        const CLONE_NR: u32 = 56;
        #[cfg(target_arch = "aarch64")]
        const CLONE_NR: u32 = 220;
        // The first clone check must be the flags-aware one: JEQ clone → JA →
        // LD arg0 → AND namespace-mask. A blanket deny before it would make
        // this unreachable (and break pthread_create's clone fallback).
        let first = program
            .iter()
            .position(|i| i.code == 0x15 && i.k == CLONE_NR)
            .expect("clone check");
        assert_eq!(program[first + 1].code, 0x05, "JA skips the flags check");
        assert_eq!(program[first + 2].code, 0x20, "LD args[0]");
        assert_eq!(program[first + 3].code, 0x54, "AND namespace mask");
        assert_eq!(program[first + 3].k, 0x7E_02_00_80);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn seccomp_denies_namespace_unshare_in_legacy_mode() {
        // python3 >= 3.12 exposes os.unshare; skip where unavailable.
        let probe = std::process::Command::new("python3")
            .args(["-c", "import os; os.unshare"])
            .output();
        if probe.map(|p| !p.status.success()).unwrap_or(true) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let out = run_allowlisted(
            &[
                "python3".to_string(),
                "-c".to_string(),
                "import os; os.unshare(os.CLONE_NEWUSER); print('unshared')".to_string(),
            ],
            &["python3".to_string()],
            tmp.path(),
            tmp.path(),
            &tmp.path().join("t"),
            &tmp.path().join("c"),
            &tmp.path().join("h"),
            Duration::from_secs(30),
            "x7",
            &SandboxRuntime::Legacy,
            None,
            None,
            CommandLimits::default(),
        )
        .await
        .unwrap();
        assert_ne!(out.exit_code, Some(0), "unshare must be denied");
        let stderr = read_capture_tail(&out.stderr_path, 10_000);
        assert!(
            stderr.contains("Operation not permitted") || stderr.contains("EPERM"),
            "expected EPERM from the seccomp filter: {stderr}"
        );
        let stdout = read_capture_tail(&out.stdout_path, 1_000);
        assert!(
            !stdout.contains("unshared"),
            "namespace was created: {stdout}"
        );
    }
}
