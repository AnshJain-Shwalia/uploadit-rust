//! Walk the source folder deterministically, producing the relative
//! directory list and file list that go into the manifest.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedFile {
    /// Path to read during merging, as walked from the source root.
    pub full_path: PathBuf,
    /// Path relative to the source root's parent, e.g. `photos/sub/a.jpg`.
    /// This becomes `FileEntry::path` in the manifest.
    pub rel_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scan {
    pub root_name: String,
    /// Relative dirs, root first, `/`-separated (portable across OSes).
    pub dirs: Vec<String>,
    pub files: Vec<ScannedFile>,
}

/// Reject names that cannot exist on Windows, even if created on Linux/macOS:
/// manifests must stay portable, and Windows silently strips trailing dots/
/// spaces and reserves device names (CON, AUX, …). Catching these at scan
/// time is far kinder than failing mid-download on Windows.
fn validate_windows_component(name: &str, full: &Path) -> Result<()> {
    let bad = name.ends_with(' ')
        || name.ends_with('.')
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'));
    if bad {
        bail!(
            "path component {name:?} in {} contains characters or a trailing dot/space \
             that Windows forbids; rename it before uploading",
            full.display()
        );
    }
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        bail!(
            "path component {name:?} in {} is a reserved Windows device name; \
             rename it before uploading",
            full.display()
        );
    }
    Ok(())
}

fn rel_string(base_parent: &Path, path: &Path) -> Result<String> {
    let rel = path
        .strip_prefix(base_parent)
        .with_context(|| format!("{} is not under {}", path.display(), base_parent.display()))?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(s) => {
                let s = s
                    .to_str()
                    .with_context(|| format!("non-UTF-8 path component in {}", path.display()))?;
                validate_windows_component(s, path)?;
                parts.push(s);
            }
            other => bail!("unexpected path component {other:?} in {}", path.display()),
        }
    }
    Ok(parts.join("/"))
}

/// Rebuild a path dropping `.` components (keeps `..`, root and Windows
/// prefixes). Makes `a/./b`, `a/b/` etc. behave identically on all OSes
/// without canonicalising (which yields `\\?\` UNC paths on Windows that
/// some APIs dislike).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

pub fn scan(source: &Path) -> Result<Scan> {
    if !source.is_dir() {
        bail!("source {} is not a directory", source.display());
    }
    // Normalise `.` components and trailing slashes without canonicalising
    // (canonicalize() returns `\\?\` UNC paths on Windows). Only fall back to
    // it when the path has no usable final component (`.`, `..`, a root).
    let root = match source.file_name().and_then(|s| s.to_str()) {
        Some(_) => normalize(source),
        None => source
            .canonicalize()
            .with_context(|| format!("cannot canonicalise {}", source.display()))?,
    };
    let root_name = root
        .file_name()
        .and_then(|s| s.to_str())
        .with_context(|| format!("cannot determine folder name of {}", source.display()))?
        .to_string();
    let parent = root
        .parent()
        .context("source folder has no parent directory")?;

    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for entry in WalkDir::new(&root).sort_by_file_name().follow_links(false) {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type().is_symlink() {
            bail!(
                "symlinks are not supported (would be ambiguous to restore): {}",
                path.display()
            );
        }
        if entry.file_type().is_dir() {
            dirs.push(rel_string(parent, path)?);
        } else if entry.file_type().is_file() {
            files.push(ScannedFile {
                rel_path: rel_string(parent, path)?,
                full_path: path.to_path_buf(),
            });
        } else {
            // FIFOs, sockets, devices, ...: refuse explicitly instead of
            // silently dropping them from the archive.
            bail!(
                "unsupported file type (not a regular file or directory): {}",
                path.display()
            );
        }
    }
    // WalkDir with sort_by_file_name is deterministic, but sort the final
    // relative paths explicitly so ordering never depends on traversal quirks.
    dirs.sort();
    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(Scan {
        root_name,
        dirs,
        files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tempdir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("uploadit-scan-test-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("mydir/sub")).unwrap();
        fs::write(dir.join("mydir/a.txt"), b"a").unwrap();
        fs::write(dir.join("mydir/sub/b.txt"), b"b").unwrap();
        dir
    }

    #[test]
    fn scan_with_and_without_trailing_slash_matches() {
        let base = tempdir("slash");
        let plain = scan(&base.join("mydir")).unwrap();
        let slashed = scan(&base.join("mydir/")).unwrap();
        assert_eq!(plain, slashed, "trailing slash must not change the scan");
        assert_eq!(plain.root_name, "mydir");
        assert_eq!(
            plain.dirs,
            vec!["mydir".to_string(), "mydir/sub".to_string()]
        );
        assert_eq!(plain.files.len(), 2);
        assert_eq!(plain.files[0].rel_path, "mydir/a.txt");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn windows_forbidden_names_are_rejected() {
        let p = Path::new("x");
        for ok in ["photos", "my notes.txt", "a,b;c", "con-air"] {
            assert!(validate_windows_component(ok, p).is_ok(), "{ok}");
        }
        for bad in [
            "CON", "con.txt", "Aux", "LPT1", "a<b", "a:b", "name.", "name ", "a?b",
        ] {
            assert!(validate_windows_component(bad, p).is_err(), "{bad}");
        }
        // End-to-end: a folder containing such a file fails to scan
        // (on Linux these names can be created, which is the point).
        let base = tempdir("winname");
        fs::write(base.join("mydir/CON"), b"x").unwrap();
        assert!(scan(&base.join("mydir")).is_err());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn scan_rejects_missing_and_file_paths() {
        assert!(scan(Path::new("/no/such/dir/uploadit")).is_err());
        let f = std::env::temp_dir().join("uploadit-scan-test-file");
        fs::write(&f, b"x").unwrap();
        assert!(scan(&f).is_err());
        let _ = fs::remove_file(&f);
    }
}
