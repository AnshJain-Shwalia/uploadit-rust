//! Disk-space preflight checks (cross-platform via `fs2`), so an upload or
//! download fails up front with a clear message instead of dying halfway
//! through a push/clone with "no space left".

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

/// Free space (bytes) on the filesystem containing `path` (or its nearest
/// existing ancestor).
pub fn free_space_at(path: &Path) -> Result<u64> {
    let mut probe: PathBuf = path.to_path_buf();
    while !probe.exists() {
        if !probe.pop() {
            probe = PathBuf::from(".");
            break;
        }
    }
    fs2::free_space(&probe)
        .with_context(|| format!("cannot determine free space at {}", path.display()))
}

/// Error unless at least `needed` bytes are free near `path`.
/// Returns the observed free space so callers can warn about tight margins.
pub fn require_free_space(path: &Path, needed: u64, what: &str) -> Result<u64> {
    let free = free_space_at(path)?;
    if free < needed {
        bail!(
            "{what} needs at least {} of free space at {} but only {} is available \
             (free up disk space or pick a destination on a larger drive)",
            format_bytes(needed),
            path.display(),
            format_bytes(free)
        );
    }
    Ok(free)
}

pub fn format_bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1000.0 && i < UNITS.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_needed_always_passes_and_huge_needed_fails() {
        let dir = std::env::temp_dir();
        let free = require_free_space(&dir, 0, "test").unwrap();
        assert!(free > 0);
        assert!(require_free_space(&dir, u64::MAX, "test").is_err());
    }

    #[test]
    fn formatting() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(1500), "1.5 KB");
        assert_eq!(format_bytes(2_500_000_000), "2.5 GB");
    }
}
