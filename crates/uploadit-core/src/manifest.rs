//! The `.map` manifest: everything needed to reconstruct a folder.
//!
//! Version 2 is a JSON object with named fields (including per-file SHA-256
//! hashes). Version 1 was the Python tool's positional array
//! `[[dirs], [files], [merge-ranges], [recreation-ranges], root, [repos]]`;
//! `load_manifest` still reads those (e.g. `stuff/ubuntu.map`) and converts
//! them, using the old hard-coded 50 MB / 10-per-repo chunking.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use crate::{CHUNKS_PER_REPO, DEFAULT_CHUNK_SIZE, MANIFEST_VERSION};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    /// Path relative to the reconstruction root, e.g. `photos/sub/a.jpg`.
    pub path: String,
    /// Byte range of this file in the concatenated chunk stream.
    pub start: u64,
    pub end: u64,
    /// Hex SHA-256 of the file contents, when known (v2 manifests).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Manifest {
    pub version: u32,
    pub root_name: String,
    pub chunk_size: u64,
    pub chunks_per_repo: u64,
    /// Directory paths relative to the reconstruction root (root first).
    pub dirs: Vec<String>,
    pub files: Vec<FileEntry>,
    /// Clone URLs, one per repo, in chunk-group order.
    pub repos: Vec<String>,
}

impl Manifest {
    pub fn new(root_name: String) -> Self {
        Self {
            version: MANIFEST_VERSION,
            root_name,
            chunk_size: DEFAULT_CHUNK_SIZE,
            chunks_per_repo: CHUNKS_PER_REPO,
            dirs: Vec::new(),
            files: Vec::new(),
            repos: Vec::new(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != MANIFEST_VERSION {
            bail!(
                "unsupported manifest version {} (expected {})",
                self.version,
                MANIFEST_VERSION
            );
        }
        if self.chunk_size == 0 || self.chunks_per_repo == 0 {
            bail!("manifest has zero chunk_size/chunks_per_repo");
        }
        if self.root_name.is_empty() {
            bail!("manifest has empty root_name");
        }
        // File ranges must be sane: start <= end, no overlaps (ranges are
        // slices of one concatenated stream), paths must name an actual
        // file under the destination after stripping (join_under drops
        // ".."/absolute/./etc.), and paths must be unique after that
        // stripping -- otherwise recreate would silently overwrite an
        // earlier file with a later one.
        let mut seen_paths: HashSet<String> = HashSet::new();
        for file in &self.files {
            if file.start > file.end {
                bail!(
                    "manifest file {} has start {} greater than its end {}",
                    file.path,
                    file.start,
                    file.end
                );
            }
            let normalized = Path::new(&file.path)
                .components()
                .filter_map(|c| match c {
                    Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("/");
            if normalized.is_empty() {
                bail!(
                    "manifest file path {:?} has no filename components",
                    file.path
                );
            }
            if !seen_paths.insert(normalized) {
                bail!("manifest has duplicate file path {}", file.path);
            }
        }
        let mut ranges: Vec<(u64, u64)> = self.files.iter().map(|f| (f.start, f.end)).collect();
        ranges.sort();
        for pair in ranges.windows(2) {
            if pair[1].0 < pair[0].1 {
                bail!(
                    "manifest file ranges overlap: {}..{} and {}..{}",
                    pair[0].0,
                    pair[0].1,
                    pair[1].0,
                    pair[1].1
                );
            }
        }
        // Every chunk referenced by the file ranges must have a repo.
        let max_end = self.files.iter().map(|f| f.end).max().unwrap_or(0);
        if max_end > 0 {
            let last_chunk = (max_end - 1) / self.chunk_size;
            let needed_repos = (last_chunk / self.chunks_per_repo + 1) as usize;
            if self.repos.len() < needed_repos {
                bail!(
                    "manifest references data in {} repo group(s) but lists only {} repo(s)",
                    needed_repos,
                    self.repos.len()
                );
            }
        }
        Ok(())
    }

    /// Directory name a repo is cloned into locally: basename of the URL,
    /// minus a trailing `.git`. Trailing separators are stripped first
    /// (git does the same when cloning `.../name.git/`), and both `/`
    /// and `\` count as separators so a Windows-style path in a manifest
    /// cannot smuggle a multi-component or absolute path into the result.
    pub fn repo_dir_name(repo: &str) -> String {
        let trimmed = repo.trim_end_matches(['/', '\\']);
        let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
        base.strip_suffix(".git").unwrap_or(base).to_string()
    }

    /// Path of chunk `chunk` inside the clone of its repo.
    pub fn chunk_path(&self, download_path: &Path, chunk: u64) -> Result<PathBuf> {
        let group = (chunk / self.chunks_per_repo) as usize;
        let repo = self
            .repos
            .get(group)
            .with_context(|| format!("no repo for chunk {chunk} (group {group})"))?;
        let repo_dir = Self::repo_dir_name(repo);
        // "" would collapse every repo onto the download dir itself, and
        // "." / ".." would escape it; neither is a directory git would
        // have cloned into, so refuse rather than guess.
        if repo_dir.is_empty() || repo_dir == "." || repo_dir == ".." {
            bail!("repo {repo:?} has no usable directory name for chunk {chunk}");
        }
        Ok(download_path.join(repo_dir).join(format!("{chunk}.baz")))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let text = serde_json::to_string_pretty(self)?;
        std::fs::write(path, text)
            .with_context(|| format!("failed to write map file {}", path.display()))?;
        Ok(())
    }
}

/// Join `base` with a manifest-relative path, refusing to escape `base`:
/// absolute components and `..` are stripped rather than honoured.
pub fn join_under(base: &Path, rel: &str) -> PathBuf {
    let mut out = base.to_path_buf();
    for comp in Path::new(rel).components() {
        if let Component::Normal(part) = comp {
            out.push(part);
        }
    }
    out
}

pub fn load_manifest(path: &Path) -> Result<Manifest> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read map file {}", path.display()))?;
    load_manifest_str(&text)
}

pub fn load_manifest_str(text: &str) -> Result<Manifest> {
    let value: serde_json::Value =
        serde_json::from_str(text).context("map file is not valid JSON")?;
    match &value {
        serde_json::Value::Array(_) => manifest_from_legacy(&value),
        serde_json::Value::Object(_) => {
            let m: Manifest = serde_json::from_value(value)
                .context("map file is not a v2 manifest (missing/altered fields)")?;
            m.validate()?;
            Ok(m)
        }
        _ => bail!("map file must contain a JSON object or legacy array"),
    }
}

/// Convert the Python tool's positional array format to a v2 manifest.
fn manifest_from_legacy(v: &serde_json::Value) -> Result<Manifest> {
    let arr = v.as_array().context("legacy map is not an array")?;
    if arr.len() != 6 {
        bail!("legacy map has {} elements, expected 6", arr.len());
    }
    let strings = |idx: usize, what: &str| -> Result<Vec<String>> {
        let items = arr[idx]
            .as_array()
            .with_context(|| format!("legacy map field {idx} ({what}) is not an array"))?;
        items
            .iter()
            .map(|x| {
                x.as_str()
                    .map(str::to_string)
                    .with_context(|| format!("legacy map field {idx} ({what}) has a non-string"))
            })
            .collect()
    };
    let dirs = strings(0, "dirs")?;
    let root_name = arr[4]
        .as_str()
        .context("legacy map root name is not a string")?
        .to_string();
    let mut repos = strings(5, "repos")?;
    // The Python tool appended repos in os.listdir() order; the group number
    // is the suffix after the last '_' in "<root>_<group>", so re-sort by it.
    let group_of = |url: &str| -> Option<u64> {
        Manifest::repo_dir_name(url)
            .rsplit('_')
            .next()
            .and_then(|s| s.parse().ok())
    };
    if repos.iter().all(|r| group_of(r).is_some()) {
        repos.sort_by_key(|r| group_of(r).unwrap_or(0));
    }

    let ranges = arr[3]
        .as_array()
        .context("legacy map recreation ranges are not an array")?;
    let mut files = Vec::with_capacity(ranges.len());
    for r in ranges {
        let r = r.as_array().context("legacy file range is not an array")?;
        if r.len() != 3 {
            bail!("legacy file range has {} fields, expected 3", r.len());
        }
        files.push(FileEntry {
            path: r[0]
                .as_str()
                .context("legacy file range path is not a string")?
                .to_string(),
            start: r[1]
                .as_u64()
                .context("legacy range start is not a number")?,
            end: r[2].as_u64().context("legacy range end is not a number")?,
            sha256: None,
        });
    }

    let m = Manifest {
        version: MANIFEST_VERSION,
        root_name,
        chunk_size: DEFAULT_CHUNK_SIZE,
        chunks_per_repo: CHUNKS_PER_REPO,
        dirs,
        files,
        repos,
    };
    m.validate()?;
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_dir_name_strips_git_suffix() {
        assert_eq!(
            Manifest::repo_dir_name("https://github.com/u/photos_0.git"),
            "photos_0"
        );
        assert_eq!(
            Manifest::repo_dir_name("https://github.com/u/photos_0"),
            "photos_0"
        );
        assert_eq!(Manifest::repo_dir_name("/tmp/gh/photos_0.git"), "photos_0");
    }

    #[test]
    fn legacy_array_is_converted_and_repos_resorted() {
        let legacy = r#"[["ubuntu","ubuntu/sub"],[],[],
            [["ubuntu/a.iso",0,123],["ubuntu/sub/b",123,456]],
            "ubuntu",
            ["https://github.com/u/ubuntu_1.git","https://github.com/u/ubuntu_0.git"]]"#;
        let m = load_manifest_str(legacy).unwrap();
        assert_eq!(m.root_name, "ubuntu");
        assert_eq!(m.files.len(), 2);
        assert_eq!(m.files[1].path, "ubuntu/sub/b");
        assert_eq!(m.chunk_size, DEFAULT_CHUNK_SIZE);
        assert_eq!(
            m.repos[0], "https://github.com/u/ubuntu_0.git",
            "repos must be resorted into group order"
        );
        // Chunk 0 lives in repo group 0 -> ubuntu_0 clone dir.
        assert_eq!(
            m.chunk_path(Path::new("/dl"), 0).unwrap(),
            Path::new("/dl/ubuntu_0/0.baz")
        );
        // With 10 chunks per repo, chunk 10 is in group 1 -> ubuntu_1.
        assert_eq!(
            m.chunk_path(Path::new("/dl"), 10).unwrap(),
            Path::new("/dl/ubuntu_1/10.baz")
        );
    }

    #[test]
    fn v2_round_trips_and_bad_json_fails() {
        let mut m = Manifest::new("root".into());
        m.dirs.push("root".into());
        m.files.push(FileEntry {
            path: "root/a".into(),
            start: 0,
            end: 3,
            sha256: Some("abc".into()),
        });
        m.repos.push("https://github.com/u/root_0".into());
        let text = serde_json::to_string(&m).unwrap();
        assert_eq!(load_manifest_str(&text).unwrap(), m);
        assert!(load_manifest_str("not json").is_err());
        assert!(load_manifest_str(r#"{"hello":1}"#).is_err());
    }

    #[test]
    fn join_under_cannot_escape() {
        assert_eq!(
            join_under(Path::new("/out"), "../evil/../../etc/passwd"),
            Path::new("/out/evil/etc/passwd")
        );
        assert_eq!(
            join_under(Path::new("/out"), "/etc/passwd"),
            Path::new("/out/etc/passwd")
        );
    }
}
