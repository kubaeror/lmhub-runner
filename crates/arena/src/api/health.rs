//! Host disk capacity probe used by `GET /api/health`.
//!
//! The worker has its own `/work` soft cap; this check protects the host from
//! the other failure mode: the database, images and exports filling the disk
//! until unrelated Coolify apps fail. The plan's alert threshold is 80% used.

use std::path::{Path, PathBuf};

/// Threshold from the plan: alert (and fail health) above 80% used.
pub const DEFAULT_DISK_WARN_PERCENT: f64 = 80.0;

/// Capacity of one mounted filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskUsage {
    pub total_bytes: u64,
    pub available_bytes: u64,
}

impl DiskUsage {
    pub fn used_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.available_bytes)
    }

    /// Percentage in `0.0..=100.0`. A zero-sized filesystem reads as 0%.
    pub fn used_percent(&self) -> f64 {
        if self.total_bytes == 0 {
            0.0
        } else {
            self.used_bytes() as f64 / self.total_bytes as f64 * 100.0
        }
    }

    pub fn is_over(&self, warn_percent: f64) -> bool {
        self.used_percent() > warn_percent
    }
}

/// Injectable capacity source so health behavior can be tested without
/// filling a real host disk.
pub trait DiskHealth: Send + Sync {
    fn usage(&self) -> Result<DiskUsage, String>;
}

/// Production probe rooted at a fixed path (normally `/`).
#[derive(Debug, Clone)]
pub struct HostDiskHealth {
    path: PathBuf,
}

impl Default for HostDiskHealth {
    fn default() -> Self {
        Self::new("/")
    }
}

impl HostDiskHealth {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl DiskHealth for HostDiskHealth {
    fn usage(&self) -> Result<DiskUsage, String> {
        statvfs_usage(&self.path)
    }
}

/// Test/embedded probe returning fixed values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedDiskHealth(pub DiskUsage);

impl DiskHealth for FixedDiskHealth {
    fn usage(&self) -> Result<DiskUsage, String> {
        Ok(self.0)
    }
}

#[cfg(unix)]
fn statvfs_usage(path: &Path) -> Result<DiskUsage, String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| "disk path contains a NUL byte".to_string())?;
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `path` is a valid NUL-terminated C string and `stats` points to
    // writable storage of the exact struct `statvfs` expects.
    if unsafe { libc::statvfs(path.as_ptr(), &mut stats) } != 0 {
        return Err(format!(
            "statvfs failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let block_size = stats.f_frsize as u64;
    Ok(DiskUsage {
        total_bytes: (stats.f_blocks as u64).saturating_mul(block_size),
        available_bytes: (stats.f_bavail as u64).saturating_mul(block_size),
    })
}

#[cfg(not(unix))]
fn statvfs_usage(_path: &Path) -> Result<DiskUsage, String> {
    Err("disk health is not implemented on this platform".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_percentage_is_exact_and_saturating() {
        let usage = DiskUsage {
            total_bytes: 1000,
            available_bytes: 200,
        };
        assert_eq!(usage.used_bytes(), 800);
        assert_eq!(usage.used_percent(), 80.0);
        assert!(!usage.is_over(80.0));
        let over = DiskUsage {
            total_bytes: 1000,
            available_bytes: 199,
        };
        assert!(over.is_over(80.0));
        let empty = DiskUsage {
            total_bytes: 0,
            available_bytes: 0,
        };
        assert_eq!(empty.used_percent(), 0.0);
    }

    #[cfg(unix)]
    #[test]
    fn host_probe_reads_a_real_filesystem() {
        let usage = HostDiskHealth::default().usage().expect("statvfs('/')");
        assert!(usage.total_bytes > 0);
        assert!(usage.available_bytes <= usage.total_bytes);
    }
}
