//! Download pipeline: load manifest -> clone every repo -> recreate dirs
//! -> stream chunks back into the original files (verifying SHA-256s).

use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

use crate::manifest::{join_under, load_manifest};
use crate::recreate::recreate;
use crate::space;
use crate::{git_ops, Progress, ProgressFn};

pub struct DownloadOutcome {
    pub recreation_path: PathBuf,
    pub root_name: String,
    pub file_count: usize,
    /// True if the cloned repos under `download_path/` were deleted
    /// (only done after every file's SHA-256 verified).
    pub clones_cleaned: bool,
}

pub fn download(
    map_path: &Path,
    destination: &Path,
    token: Option<&str>,
    keep_clone_dir: bool,
    progress: &ProgressFn,
) -> Result<DownloadOutcome> {
    if !map_path.is_file() {
        bail!("map file {} does not exist", map_path.display());
    }
    if !destination.is_dir() {
        bail!("destination {} is not a directory", destination.display());
    }
    if std::fs::read_dir(destination)?.next().is_some() {
        bail!(
            "destination {} must be empty (chunk downloads and recreated files are written inside it)",
            destination.display()
        );
    }

    let manifest = load_manifest(map_path)?;
    progress(Progress::new(
        "map",
        format!(
            "loaded map for '{}': {} dirs, {} files, {} repo(s)",
            manifest.root_name,
            manifest.dirs.len(),
            manifest.files.len(),
            manifest.repos.len()
        ),
        0,
        manifest.repos.len() as u64,
    ));

    // Disk preflight: cloned chunks plus recreated files need ~2x the data.
    let data_bytes = manifest.files.iter().map(|f| f.end).max().unwrap_or(0);
    let free = space::require_free_space(destination, data_bytes, "Download")?;
    if data_bytes > 0 && free < data_bytes.saturating_mul(2) {
        progress(Progress::new(
            "space",
            format!(
                "warning: only {} free at {} for {} of data; ideally keep 2x free \
                 (clones + recreated files)",
                space::format_bytes(free),
                destination.display(),
                space::format_bytes(data_bytes)
            ),
            0,
            0,
        ));
    }

    let download_path = destination.join("download_path");
    let recreation_path = destination.join("recreation");
    std::fs::create_dir(&download_path)?;
    std::fs::create_dir(&recreation_path)?;

    for (i, repo) in manifest.repos.iter().enumerate() {
        progress(Progress::new(
            "clone",
            format!("cloning {repo} ({}/{})", i + 1, manifest.repos.len()),
            i as u64,
            manifest.repos.len() as u64,
        ));
        git_ops::clone_repo(repo, &download_path, token)?;
    }

    for dir in &manifest.dirs {
        std::fs::create_dir_all(join_under(&recreation_path, dir))?;
    }

    progress(Progress::new(
        "recreate",
        format!("rebuilding {} file(s) ...", manifest.files.len()),
        0,
        manifest.files.len() as u64,
    ));
    recreate(&manifest, &download_path, &recreation_path)?;

    // Files are verified (SHA-256) at this point, so the cloned chunk
    // repos are just a second copy of the data: delete them unless the
    // caller asked to keep them. Cleanup failure must not fail a
    // successful download, hence warn-and-continue.
    let clones_cleaned = if keep_clone_dir {
        false
    } else {
        match std::fs::remove_dir_all(&download_path) {
            Ok(()) => true,
            Err(e) => {
                progress(Progress::new(
                    "cleanup",
                    format!(
                        "warning: could not delete cloned repos at {} ({e}); delete manually",
                        download_path.display()
                    ),
                    0,
                    0,
                ));
                false
            }
        }
    };

    let suffix = if clones_cleaned {
        "; cloned repos cleaned up automatically".to_string()
    } else if keep_clone_dir {
        format!("; cloned repos kept at {}", download_path.display())
    } else {
        String::new()
    };
    progress(Progress::new(
        "done",
        format!(
            "download complete: files recreated at {}{}",
            recreation_path.display(),
            suffix
        ),
        manifest.files.len() as u64,
        manifest.files.len() as u64,
    ));

    Ok(DownloadOutcome {
        recreation_path,
        root_name: manifest.root_name.clone(),
        file_count: manifest.files.len(),
        clones_cleaned,
    })
}
