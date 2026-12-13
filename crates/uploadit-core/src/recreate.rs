//! Rebuild the original files from chunk files in the cloned repos.
//!
//! A file's bytes are `manifest[file].start..end` in the concatenated chunk
//! stream, so the chunks it touches are `first = start / chunk_size` through
//! `last = (end - 1) / chunk_size`. Using `end - 1` (not `end`) is what makes
//! files ending exactly on a chunk boundary work — the Python version used
//! `end / chunk_size` and tried to read a nonexistent extra chunk. Empty
//! files touch no chunks at all and are created empty.
//!
//! Trust boundary: `join_under` keeps manifest paths inside `destination`,
//! but `destination` itself must be a fresh/trusted directory (the download
//! pipeline guarantees an empty one and never creates symlinks). A
//! pre-planted symlink inside the destination pointing outside is NOT
//! defended against — see the ignored test in `tests/adversarial.rs`.

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::manifest::{join_under, Manifest};

const BUFFER: usize = 64 * 1024;

pub fn recreate(manifest: &Manifest, download_path: &Path, destination: &Path) -> Result<()> {
    manifest.validate()?;
    std::fs::create_dir_all(destination)
        .with_context(|| format!("cannot create {}", destination.display()))?;

    for file in &manifest.files {
        let out_path: PathBuf = join_under(destination, &file.path);
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        let mut out = File::create(&out_path)
            .with_context(|| format!("cannot create {}", out_path.display()))?;
        let mut hasher = Sha256::new();

        if file.start < file.end {
            let first_chunk = file.start / manifest.chunk_size;
            let last_chunk = (file.end - 1) / manifest.chunk_size;
            let mut pos = file.start;
            for chunk in first_chunk..=last_chunk {
                let chunk_file = manifest.chunk_path(download_path, chunk)?;
                let mut input = File::open(&chunk_file).with_context(|| {
                    format!(
                        "missing chunk file {} (is the download complete?)",
                        chunk_file.display()
                    )
                })?;
                let offset_in_chunk = pos - chunk * manifest.chunk_size;
                if offset_in_chunk > 0 {
                    input.seek(SeekFrom::Start(offset_in_chunk))?;
                }
                // Saturating: for a chunk near u64::MAX the mathematical
                // end of the chunk can exceed u64 (e.g. chunk_size=10,
                // end=u64::MAX); saturating to u64::MAX keeps `want`
                // correct instead of panicking/wrapping.
                let chunk_end = chunk.saturating_add(1).saturating_mul(manifest.chunk_size);
                let want = std::cmp::min(file.end, chunk_end) - pos;
                copy_exact(&mut input, &mut out, &mut hasher, want).with_context(|| {
                    format!("chunk {} is truncated while restoring {}", chunk, file.path)
                })?;
                pos += want;
            }
        }

        out.flush()?;
        if let Some(expected) = &file.sha256 {
            let actual = format!("{:x}", hasher.finalize());
            if &actual != expected {
                bail!(
                    "SHA-256 mismatch for {}: expected {expected}, got {actual} \
                     (data corrupted in transit? re-download to retry)",
                    file.path
                );
            }
        }
    }
    Ok(())
}

fn copy_exact(input: &mut File, out: &mut File, hasher: &mut Sha256, mut want: u64) -> Result<()> {
    let mut buf = vec![0u8; BUFFER];
    while want > 0 {
        let to_read = std::cmp::min(want, BUFFER as u64) as usize;
        let n = input.read(&mut buf[..to_read])?;
        if n == 0 {
            bail!("unexpected end of chunk data");
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n])?;
        want -= n as u64;
    }
    Ok(())
}
