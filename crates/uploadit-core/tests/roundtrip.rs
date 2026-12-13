//! End-to-end and regression tests. Everything runs offline: the fake
//! repo provider backed by local bare git repos stands in for GitHub.

use uploadit_core::download::download;
use uploadit_core::github::RepoProvider;
use uploadit_core::manifest::{load_manifest, Manifest};
use uploadit_core::merge::merge_into_chunks;
use uploadit_core::recreate::recreate;
use uploadit_core::scan::scan;
use uploadit_core::upload::{upload_with, UploadOptions};
use uploadit_core::ProgressFn;

use anyhow::Result;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn temp_base(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("uploadit-e2e-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_tree(root: &Path, files: &BTreeMap<&str, &[u8]>) -> Result<()> {
    for (rel, data) in files {
        let p = root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&p, data)?;
    }
    Ok(())
}

fn read_tree(root: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut out = BTreeMap::new();
    fn walk(dir: &Path, base: &Path, out: &mut BTreeMap<String, Vec<u8>>) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                walk(&path, base, out)?;
            } else {
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .to_string();
                out.insert(rel, fs::read(&path)?);
            }
        }
        Ok(())
    }
    walk(root, root, &mut out)?;
    Ok(out)
}

/// Fake GitHub: creates a local bare repo per requested name and returns
/// its path as the "clone URL".
struct LocalProvider {
    base: PathBuf,
}

impl RepoProvider for LocalProvider {
    fn validate_token(&self, _token: &str) -> anyhow::Result<String> {
        Ok("tester".to_string())
    }
    fn create_repo(&self, _token: &str, name: &str, _private: bool) -> anyhow::Result<String> {
        let bare = self.base.join(format!("{name}.git"));
        if !bare.exists() {
            let st = Command::new("git")
                .args(["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()])
                .status()?;
            assert!(st.success(), "git init --bare failed");
        }
        Ok(bare.to_string_lossy().to_string())
    }
}

fn no_progress() -> &'static ProgressFn<'static> {
    &|_: uploadit_core::Progress| {}
}

#[test]
fn upload_then_download_roundtrip() {
    let base = temp_base("e2e");
    let src = base.join("my photos"); // space in top folder name, on purpose
    fs::create_dir_all(src.join("sub dir")).unwrap();
    fs::create_dir_all(src.join("empty dir")).unwrap();
    // Global byte stream with chunk_size=10, chunks_per_repo=2:
    // "a bound" is exactly 20 bytes and lands across a repo-group boundary
    // in read order; trailing file keeps another boundary exact as well.
    let mut files: BTreeMap<&str, &[u8]> = BTreeMap::new();
    files.insert("a bound.bin", b"0123456789ABCDEFGHIJ"); // 20 bytes exact
    files.insert("b small.txt", b"hi");
    files.insert("sub dir/c.bin", b"xyzxyzxyzxyzxyz"); // 15 bytes, crosses chunks
    files.insert("sub dir/empty", b"");
    files.insert("z last.bin", b"12345");
    write_tree(&src, &files).unwrap();

    let raw = base.join("raw");
    let map_dir = base.join("maps");
    fs::create_dir_all(&raw).unwrap();
    fs::create_dir_all(&map_dir).unwrap();

    let provider = LocalProvider {
        base: base.join("github"),
    };
    fs::create_dir_all(&provider.base).unwrap();

    // Total 20+2+15+0+5 = 42 bytes -> 5 chunks -> 3 repos (2 per repo).
    let opts = UploadOptions {
        source: src.clone(),
        raw_path: Some(raw.clone()),
        map_dir: map_dir.clone(),
        token: "unused-locally".to_string(),
        chunk_size: 10,
        chunks_per_repo: 2,
        private_repos: false,
        keep_work_dir: false,
    };
    let outcome = upload_with(&opts, &provider, no_progress()).unwrap();
    assert_eq!(outcome.repos.len(), 3);
    assert_eq!(outcome.total_bytes, 42);
    // Supplied raw dir: emptied after success, but the dir itself remains.
    assert!(outcome.work_dir_cleaned);
    assert!(raw.is_dir());
    assert_eq!(fs::read_dir(&raw).unwrap().count(), 0);

    let manifest = load_manifest(&outcome.map_path).unwrap();
    assert_eq!(manifest.version, 2);
    assert_eq!(manifest.root_name, "my photos");
    assert!(manifest.dirs.iter().any(|d| d == "my photos/empty dir"));
    assert_eq!(manifest.files.len(), 5);
    assert!(manifest.files.iter().all(|f| f.sha256.is_some()));

    // Fresh destination, download from the local "GitHub" only.
    let dest = base.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let dl = download(&outcome.map_path, &dest, None, false, no_progress()).unwrap();
    assert!(dl.clones_cleaned);
    assert!(!dest.join("download_path").exists());

    let recreated_root = dl.recreation_path.join("my photos");
    let got = read_tree(&recreated_root).unwrap();
    let expected: BTreeMap<String, Vec<u8>> = files
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_vec()))
        .collect();
    assert_eq!(got, expected);
    assert!(recreated_root.join("empty dir").is_dir());
    let _ = fs::remove_dir_all(&base);
}

/// Direct merge->recreate cases, including the exact-boundary regression
/// from the Python version (a file ending exactly on a chunk boundary as
/// the very last bytes used to read a nonexistent next chunk).
#[test]
fn merge_recreate_boundary_cases() {
    let cases: Vec<Vec<(&str, Vec<u8>)>> = vec![
        vec![("only.bin", b"A".to_vec())],
        vec![("only.bin", b"A".repeat(10))], // exactly 1 chunk
        vec![("only.bin", b"A".repeat(20))], // exactly 2 chunks, last
        vec![("only.bin", b"A".repeat(25))],
        vec![
            ("a", b"12345".to_vec()),
            ("b", Vec::new()),
            ("c", b"zz".to_vec()),
        ],
        vec![("a", b"A".repeat(10)), ("zempty", Vec::new())],
    ];
    for (i, files) in cases.iter().enumerate() {
        let base = temp_base(&format!("direct{i}"));
        let src = base.join("root");
        let files_map: BTreeMap<&str, &[u8]> =
            files.iter().map(|(k, v)| (*k, v.as_slice())).collect();
        write_tree(&src, &files_map).unwrap();
        let scanned = scan(&src).unwrap();
        let raw = base.join("raw");
        fs::create_dir_all(&raw).unwrap();
        let merged = merge_into_chunks(&scanned.files, &raw, 10, 2).unwrap();

        // mimic the repo step: raw/<group> -> download/<root>_<group>
        let download_path = base.join("download");
        let mut repos = Vec::new();
        for group in 0..merged.chunk_count.div_ceil(2) {
            let from = raw.join(group.to_string());
            if from.exists() {
                let to = download_path.join(format!("root_{group}"));
                fs::create_dir_all(&download_path).unwrap();
                fs::rename(&from, &to).unwrap();
            }
            repos.push(format!("https://github.com/u/root_{group}"));
        }
        let mut manifest = Manifest::new("root".into());
        manifest.chunk_size = 10;
        manifest.chunks_per_repo = 2;
        manifest.dirs = scanned.dirs.clone();
        manifest.files = merged.files;
        manifest.repos = repos;

        let out = base.join("out");
        recreate(&manifest, &download_path, &out).unwrap();
        let got = read_tree(&out.join("root")).unwrap();
        let expected: BTreeMap<String, Vec<u8>> = files
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        assert_eq!(got, expected, "case {i}");
        let _ = fs::remove_dir_all(&base);
    }
}

#[test]
fn corrupted_chunk_is_detected_by_hash() {
    let base = temp_base("corrupt");
    let src = base.join("root");
    write_tree(&src, &BTreeMap::from([("a.bin", &b"0123456789ABCDEF"[..])])).unwrap();
    let scanned = scan(&src).unwrap();
    let raw = base.join("raw");
    fs::create_dir_all(&raw).unwrap();
    let merged = merge_into_chunks(&scanned.files, &raw, 10, 10).unwrap();
    let download_path = base.join("download");
    fs::create_dir_all(&download_path).unwrap();
    fs::rename(raw.join("0"), download_path.join("root_0")).unwrap();
    // Same length, different bytes: only the hash can catch this.
    fs::write(download_path.join("root_0/1.baz"), b"XXXXXX").unwrap();

    let mut manifest = Manifest::new("root".into());
    manifest.chunk_size = 10;
    manifest.chunks_per_repo = 10;
    manifest.files = merged.files;
    manifest.repos = vec!["https://github.com/u/root_0".into()];
    let err = recreate(&manifest, &download_path, &base.join("out")).unwrap_err();
    assert!(
        err.to_string().contains("SHA-256 mismatch"),
        "unexpected error: {err}"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn empty_folder_uploads_with_no_repos_and_no_phantom_chunk() {
    let base = temp_base("empty");
    let src = base.join("emptyroot");
    fs::create_dir_all(src.join("inner")).unwrap();
    let raw = base.join("raw");
    let map_dir = base.join("maps");
    fs::create_dir_all(&raw).unwrap();
    fs::create_dir_all(&map_dir).unwrap();
    let provider = LocalProvider {
        base: base.join("github"),
    };
    fs::create_dir_all(&provider.base).unwrap();
    let opts = UploadOptions {
        source: src,
        raw_path: Some(raw),
        map_dir,
        token: "x".into(),
        chunk_size: 10,
        chunks_per_repo: 2,
        private_repos: false,
        keep_work_dir: false,
    };
    let outcome = upload_with(&opts, &provider, no_progress()).unwrap();
    assert!(outcome.repos.is_empty());
    let dest = base.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let dl = download(&outcome.map_path, &dest, None, false, no_progress()).unwrap();
    assert!(dl.recreation_path.join("emptyroot/inner").is_dir());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn auto_temp_work_dir_is_created_and_cleaned_up() {
    let base = temp_base("autotemp");
    let src = base.join("root");
    write_tree(&src, &BTreeMap::from([("a.txt", &b"hello temp"[..])])).unwrap();
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let provider = LocalProvider {
        base: base.join("github"),
    };
    fs::create_dir_all(&provider.base).unwrap();

    let opts = UploadOptions {
        source: src,
        raw_path: None, // auto temp
        map_dir: map_dir.clone(),
        token: "x".into(),
        chunk_size: 10,
        chunks_per_repo: 2,
        private_repos: false,
        keep_work_dir: false,
    };
    let outcome = upload_with(&opts, &provider, no_progress()).unwrap();
    assert!(outcome.work_dir_cleaned);
    assert!(
        !outcome.work_dir.exists(),
        "auto temp dir {} should be deleted",
        outcome.work_dir.display()
    );
    assert!(outcome.map_path.exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn keep_work_dir_preserves_auto_temp_for_inspection() {
    let base = temp_base("keeptemp");
    let src = base.join("root");
    write_tree(&src, &BTreeMap::from([("a.txt", &b"hello temp"[..])])).unwrap();
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let provider = LocalProvider {
        base: base.join("github"),
    };
    fs::create_dir_all(&provider.base).unwrap();

    let opts = UploadOptions {
        source: src,
        raw_path: None,
        map_dir,
        token: "x".into(),
        chunk_size: 10,
        chunks_per_repo: 2,
        private_repos: false,
        keep_work_dir: true,
    };
    let outcome = upload_with(&opts, &provider, no_progress()).unwrap();
    assert!(!outcome.work_dir_cleaned);
    assert!(outcome.work_dir.join("0/0.baz").exists());
    let _ = fs::remove_dir_all(&outcome.work_dir);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn legacy_python_map_still_loads() {
    // stuff/ubuntu.map from the original Python tool, if running in-tree.
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../stuff/ubuntu.map");
    if path.exists() {
        let m = load_manifest(&path).unwrap();
        assert_eq!(m.root_name, "ubuntu");
        assert_eq!(m.repos.len(), 7);
        assert_eq!(m.chunk_size, 50 * 1000 * 1000);
    }
}
