//! Upload pipeline: scan -> merge into chunks -> create repos -> push ->
//! write the `.map` manifest. The `RepoProvider` is injected so tests can
//! substitute local bare repos for GitHub.
//!
//! Chunk files are written to a *work directory*: either a caller-supplied
//! empty directory, or (recommended) a fresh temp folder that this module
//! creates and deletes itself. No more manual "remember to delete the raw
//! files" step — see `keep_work_dir` for the debugging opt-out.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::github::{repo_name as make_repo_name, GitHubProvider, RepoProvider};
use crate::manifest::Manifest;
use crate::merge::{group_names, merge_into_chunks};
use crate::scan::{scan, Scan};
use crate::space;
use crate::{git_ops, Progress, ProgressFn, CHUNKS_PER_REPO, DEFAULT_CHUNK_SIZE};

pub struct UploadOptions {
    pub source: PathBuf,
    /// Directory to write chunk files into. `None` = create (and, unless
    /// `keep_work_dir`, delete) a temp folder automatically.
    /// `Some` = must exist and be empty.
    pub raw_path: Option<PathBuf>,
    /// Existing directory the `.map` file is written into.
    pub map_dir: PathBuf,
    pub token: String,
    pub chunk_size: u64,
    pub chunks_per_repo: u64,
    pub private_repos: bool,
    /// Keep chunk files after upload (debugging). Default false: the work
    /// directory is cleaned up — fully removed if it was auto-created in
    /// temp, emptied (but left in place) if the caller supplied it.
    pub keep_work_dir: bool,
}

impl UploadOptions {
    pub fn new(
        source: PathBuf,
        raw_path: Option<PathBuf>,
        map_dir: PathBuf,
        token: String,
    ) -> Self {
        Self {
            source,
            raw_path,
            map_dir,
            token,
            chunk_size: DEFAULT_CHUNK_SIZE,
            chunks_per_repo: CHUNKS_PER_REPO,
            private_repos: false,
            keep_work_dir: false,
        }
    }
}

pub struct UploadOutcome {
    pub map_path: PathBuf,
    pub root_name: String,
    pub repos: Vec<String>,
    pub file_count: usize,
    pub total_bytes: u64,
    /// Work directory the chunks were written to (temp or supplied).
    pub work_dir: PathBuf,
    /// True if the work directory was cleaned up after a successful upload.
    pub work_dir_cleaned: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkKind {
    /// Created by us under the system temp dir; removed entirely on cleanup.
    AutoTemp,
    /// Caller-supplied empty dir; cleanup removes its contents only.
    Supplied,
}

fn require_empty_dir(path: &Path, what: &str) -> Result<()> {
    if !path.is_dir() {
        bail!("{what} {} is not a directory", path.display());
    }
    let mut entries = std::fs::read_dir(path)
        .with_context(|| format!("cannot list {what} {}", path.display()))?;
    if entries.next().is_some() {
        bail!(
            "{what} {} must be empty (delete its current contents first)",
            path.display()
        );
    }
    Ok(())
}

fn make_temp_work_dir(root_name: &str) -> Result<PathBuf> {
    let safe: String = root_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    for attempt in 0..100u32 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let candidate = std::env::temp_dir().join(format!(
            "uploadit-{safe}-{}-{nanos}-{attempt}",
            std::process::id()
        ));
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("cannot create temp work dir {}", candidate.display())
                })
            }
        }
    }
    bail!(
        "cannot create a unique temp work directory under {}",
        std::env::temp_dir().display()
    )
}

fn cleanup_work_dir(kind: WorkKind, dir: &Path) -> Result<()> {
    match kind {
        WorkKind::AutoTemp => {
            // The whole dir is ours; remove it. Tolerate already-gone.
            match std::fs::remove_dir_all(dir) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => {
                    Err(e).with_context(|| format!("cannot delete temp dir {}", dir.display()))
                }
            }
        }
        WorkKind::Supplied => {
            // Dir was validated empty at start, so everything inside is
            // chunk output from this run: remove contents, keep the dir.
            for entry in std::fs::read_dir(dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.is_dir() {
                    std::fs::remove_dir_all(&path)?;
                } else {
                    std::fs::remove_file(&path)?;
                }
            }
            Ok(())
        }
    }
}

pub fn upload_with(
    opts: &UploadOptions,
    provider: &dyn RepoProvider,
    progress: &ProgressFn,
) -> Result<UploadOutcome> {
    if !opts.map_dir.is_dir() {
        bail!(
            "map directory {} is not a directory",
            opts.map_dir.display()
        );
    }
    let scanned = scan(&opts.source)?;
    let total_bytes: u64 = scanned
        .files
        .iter()
        .map(|f| {
            std::fs::metadata(&f.full_path)
                .map(|m| m.len())
                .unwrap_or(0)
        })
        .sum();

    // Resolve the work directory before doing any expensive work.
    let (kind, work_dir) = match &opts.raw_path {
        Some(p) => {
            require_empty_dir(p, "raw_path")?;
            (WorkKind::Supplied, p.clone())
        }
        None => (WorkKind::AutoTemp, make_temp_work_dir(&scanned.root_name)?),
    };
    if kind == WorkKind::AutoTemp {
        progress(Progress::new(
            "workdir",
            format!("using temp work directory {}", work_dir.display()),
            0,
            0,
        ));
    }

    let result = run_upload(opts, provider, progress, &scanned, total_bytes, &work_dir);
    match result {
        Ok(mut outcome) => {
            outcome.work_dir = work_dir.clone();
            if opts.keep_work_dir {
                progress(Progress::new(
                    "cleanup",
                    format!(
                        "keeping work directory {} ({} repo group(s) inside) as requested",
                        work_dir.display(),
                        outcome.repos.len()
                    ),
                    0,
                    0,
                ));
            } else {
                match cleanup_work_dir(kind, &work_dir) {
                    Ok(()) => {
                        outcome.work_dir_cleaned = true;
                        progress(Progress::new(
                            "cleanup",
                            format!("cleaned up work directory {}", work_dir.display()),
                            0,
                            0,
                        ));
                    }
                    Err(e) => {
                        progress(Progress::new(
                            "cleanup",
                            format!(
                                "warning: upload succeeded but cleaning {} failed: {e:#}; \
                                 delete it manually",
                                work_dir.display()
                            ),
                            0,
                            0,
                        ));
                    }
                }
            }
            Ok(outcome)
        }
        Err(e) => {
            if kind == WorkKind::AutoTemp && !opts.keep_work_dir {
                let _ = std::fs::remove_dir_all(&work_dir);
                Err(e)
            } else if opts.keep_work_dir {
                Err(e.context(format!(
                    "work directory kept for inspection at {}",
                    work_dir.display()
                )))
            } else {
                Err(e)
            }
        }
    }
}

fn run_upload(
    opts: &UploadOptions,
    provider: &dyn RepoProvider,
    progress: &ProgressFn,
    scanned: &Scan,
    total_bytes: u64,
    work_dir: &Path,
) -> Result<UploadOutcome> {
    progress(Progress::new(
        "scan",
        format!(
            "found {} files ({} to merge) in {}",
            scanned.files.len(),
            space::format_bytes(total_bytes),
            scanned.root_name
        ),
        0,
        scanned.files.len() as u64,
    ));
    // Disk preflight: chunks alone need `total_bytes`; git's object store
    // transiently approaches another copy, so warn below 2x headroom.
    let free = space::require_free_space(work_dir, total_bytes, "Upload")?;
    if total_bytes > 0 && free < total_bytes.saturating_mul(2) {
        progress(Progress::new(
            "space",
            format!(
                "warning: only {} free near {} for {} of data; git may need \
                 close to 2x that while pushing",
                space::format_bytes(free),
                work_dir.display(),
                space::format_bytes(total_bytes)
            ),
            0,
            0,
        ));
    }

    let merged = merge_into_chunks(
        &scanned.files,
        work_dir,
        opts.chunk_size,
        opts.chunks_per_repo,
    )?;
    progress(Progress::new(
        "merge",
        format!(
            "merged into {} chunk file(s); {} total",
            merged.chunk_count,
            space::format_bytes(merged.total_bytes)
        ),
        merged.chunk_count,
        merged.chunk_count,
    ));

    let groups = group_names(work_dir)?;
    let mut repos: Vec<String> = Vec::with_capacity(groups.len());
    if !groups.is_empty() {
        let username = provider.validate_token(&opts.token)?;
        progress(Progress::new(
            "validate",
            format!("token valid for @{username}"),
            0,
            groups.len() as u64,
        ));
    }
    for (i, group) in groups.iter().enumerate() {
        let group_idx: u64 = group.parse().unwrap_or(i as u64);
        let name = make_repo_name(&scanned.root_name, group_idx);
        progress(Progress::new(
            "repo",
            format!("creating repo {name} ({}/{})", i + 1, groups.len()),
            i as u64,
            groups.len() as u64,
        ));
        let remote_url = provider.create_repo(&opts.token, &name, opts.private_repos)?;
        let dir = work_dir.join(group);
        git_ops::init_repo(&dir, &remote_url)?;
        git_ops::commit_all(&dir, "uploadit chunks")?;
        progress(Progress::new(
            "push",
            format!("pushing {name} ..."),
            i as u64,
            groups.len() as u64,
        ));
        git_ops::push(&dir, Some(&opts.token))?;
        repos.push(remote_url);
        progress(Progress::new(
            "push",
            format!("pushed {name}"),
            (i + 1) as u64,
            groups.len() as u64,
        ));
    }

    let mut manifest = Manifest::new(scanned.root_name.clone());
    manifest.chunk_size = opts.chunk_size;
    manifest.chunks_per_repo = opts.chunks_per_repo;
    manifest.dirs = scanned.dirs.clone();
    manifest.files = merged.files;
    manifest.repos = repos.clone();
    manifest.validate()?;

    let map_path = opts.map_dir.join(format!("{}.map", scanned.root_name));
    manifest.save(&map_path)?;
    progress(Progress::new(
        "done",
        format!(
            "upload complete: {} repo(s); map written to {} \
             (keep it safe — without it the data cannot be reassembled)",
            repos.len(),
            map_path.display()
        ),
        groups.len() as u64,
        groups.len() as u64,
    ));

    Ok(UploadOutcome {
        map_path,
        root_name: scanned.root_name.clone(),
        repos,
        file_count: manifest.files.len(),
        total_bytes: merged.total_bytes,
        work_dir: work_dir.to_path_buf(),
        work_dir_cleaned: false,
    })
}

/// Upload using the real GitHub API.
pub fn upload(opts: &UploadOptions, progress: &ProgressFn) -> Result<UploadOutcome> {
    let provider = GitHubProvider::new()?;
    upload_with(opts, &provider, progress)
}
