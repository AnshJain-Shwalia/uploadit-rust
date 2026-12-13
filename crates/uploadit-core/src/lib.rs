//! uploadit-core: scan a folder, merge its files into fixed-size chunks,
//! push each group of chunks to its own GitHub repo, and later reconstruct
//! the original folder from the repos plus a small `.map` manifest.
//!
//! This crate has no GUI or Python dependencies; the Tauri shell is a thin
//! wrapper around it, and the whole pipeline is exercised by offline tests.

pub mod download;
pub mod git_ops;
pub mod github;
pub mod manifest;
pub mod merge;
pub mod recreate;
pub mod scan;
pub mod space;
pub mod upload;

/// Default chunk size (50 MB, safely under GitHub's file limits).
pub const DEFAULT_CHUNK_SIZE: u64 = 50 * 1000 * 1000;
/// How many chunk files live in one repo (50 MB x 10 = 500 MB per repo).
pub const CHUNKS_PER_REPO: u64 = 10;
/// Current manifest format version.
pub const MANIFEST_VERSION: u32 = 2;

/// Progress report emitted by long-running operations.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Progress {
    pub stage: String,
    pub message: String,
    pub current: u64,
    pub total: u64,
}

impl Progress {
    pub fn new(stage: &str, message: impl Into<String>, current: u64, total: u64) -> Self {
        Self {
            stage: stage.to_string(),
            message: message.into(),
            current,
            total,
        }
    }
}

/// Callback receiving progress updates (kept UI-agnostic on purpose).
pub type ProgressFn<'a> = dyn Fn(Progress) + Send + Sync + 'a;
