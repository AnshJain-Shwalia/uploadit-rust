//! Streaming merge: concatenate all files into fixed-size `.baz` chunks.
//!
//! Layout under the raw work dir (same idea as the Python tool):
//! `raw/<group>/<global_chunk_index>.baz`, where `group = chunk / chunks_per_repo`.
//! Each group directory later becomes one git repo. Memory use is one
//! 64 KiB buffer regardless of file sizes, and no trailing empty chunk is
//! produced when the data ends exactly on a chunk boundary.

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::manifest::FileEntry;
use crate::scan::ScannedFile;

const BUFFER: usize = 64 * 1024;

struct ChunkWriter {
    raw: PathBuf,
    chunk_size: u64,
    chunks_per_repo: u64,
    index: u64,
    remaining: u64,
    current: Option<File>,
}

impl ChunkWriter {
    fn new(raw: &Path, chunk_size: u64, chunks_per_repo: u64) -> Self {
        Self {
            raw: raw.to_path_buf(),
            chunk_size,
            chunks_per_repo,
            index: 0,
            remaining: chunk_size,
            current: None,
        }
    }

    fn group_dir(&self, chunk: u64) -> PathBuf {
        self.raw.join((chunk / self.chunks_per_repo).to_string())
    }

    fn ensure_open(&mut self) -> Result<&mut File> {
        if self.current.is_none() {
            let dir = self.group_dir(self.index);
            std::fs::create_dir_all(&dir)
                .with_context(|| format!("cannot create chunk dir {}", dir.display()))?;
            let path = dir.join(format!("{}.baz", self.index));
            self.current = Some(
                File::create(&path)
                    .with_context(|| format!("cannot create chunk file {}", path.display()))?,
            );
            self.remaining = self.chunk_size;
        }
        Ok(self.current.as_mut().unwrap())
    }

    fn finish_chunk(&mut self) {
        self.current = None;
        self.index += 1;
        self.remaining = self.chunk_size;
    }

    fn write_all_chunked(&mut self, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            let n = std::cmp::min(self.remaining, data.len() as u64) as usize;
            self.ensure_open()?.write_all(&data[..n])?;
            self.remaining -= n as u64;
            data = &data[n..];
            if self.remaining == 0 {
                self.finish_chunk();
            }
        }
        Ok(())
    }

    /// Number of chunk files written so far (including a partial open one).
    fn chunk_count(&self) -> u64 {
        if self.current.is_some() {
            self.index + 1
        } else {
            self.index
        }
    }
}

pub struct MergeOutcome {
    pub files: Vec<FileEntry>,
    pub chunk_count: u64,
    pub total_bytes: u64,
}

/// Merge `sources` (already in deterministic order) into chunks under `raw`.
/// `raw` must already exist.
pub fn merge_into_chunks(
    sources: &[ScannedFile],
    raw: &Path,
    chunk_size: u64,
    chunks_per_repo: u64,
) -> Result<MergeOutcome> {
    anyhow::ensure!(chunk_size > 0, "chunk_size must be positive");
    anyhow::ensure!(chunks_per_repo > 0, "chunks_per_repo must be positive");
    let mut writer = ChunkWriter::new(raw, chunk_size, chunks_per_repo);
    let mut entries = Vec::with_capacity(sources.len());
    let mut offset: u64 = 0;
    let mut buf = vec![0u8; BUFFER];

    for src in sources {
        let mut file = File::open(&src.full_path)
            .with_context(|| format!("cannot open {}", src.full_path.display()))?;
        let mut hasher = Sha256::new();
        let start = offset;
        loop {
            let n = file
                .read(&mut buf)
                .with_context(|| format!("cannot read {}", src.full_path.display()))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            writer.write_all_chunked(&buf[..n])?;
            offset += n as u64;
        }
        entries.push(FileEntry {
            path: src.rel_path.clone(),
            start,
            end: offset,
            sha256: Some(format!("{:x}", hasher.finalize())),
        });
    }

    Ok(MergeOutcome {
        files: entries,
        chunk_count: writer.chunk_count(),
        total_bytes: offset,
    })
}

/// Group directories present under `raw`, sorted numerically (["0","1",...]).
pub fn group_names(raw: &Path) -> Result<Vec<String>> {
    let mut groups: Vec<(u64, String)> = Vec::new();
    for entry in std::fs::read_dir(raw)
        .with_context(|| format!("cannot list raw work dir {}", raw.display()))?
    {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Ok(n) = name.parse::<u64>() {
                groups.push((n, name));
            }
        }
    }
    groups.sort();
    Ok(groups.into_iter().map(|(_, n)| n).collect())
}
