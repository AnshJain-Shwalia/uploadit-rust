//! Adversarial tests: boundary conditions, corruption, malformed manifests,
//! traversal attempts, hostile filenames, and pipeline failure cleanup.
//! All offline, using local bare git repos as the fake GitHub (same style as
//! roundtrip.rs).

use uploadit_core::download::download;
use uploadit_core::git_ops;
use uploadit_core::github::{repo_name, RepoProvider};
use uploadit_core::manifest::{join_under, load_manifest, load_manifest_str, FileEntry, Manifest};
use uploadit_core::merge::{group_names, merge_into_chunks};
use uploadit_core::recreate::recreate;
use uploadit_core::scan::{scan, ScannedFile};
use uploadit_core::space::{format_bytes, free_space_at, require_free_space};
use uploadit_core::upload::{upload_with, UploadOptions, UploadOutcome};
use uploadit_core::{Progress, ProgressFn};

use anyhow::{bail, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_base(tag: &str) -> PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
    let safe: String = tag
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let dir = std::env::temp_dir().join(format!("uploadit-adv-{}-{n}-{safe}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn cleanup(base: &Path) {
    let _ = fs::remove_dir_all(base);
}

fn write_tree(root: &Path, files: &[(&str, &[u8])]) -> Result<()> {
    for (rel, data) in files {
        let p = root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&p, data)?;
    }
    Ok(())
}

fn write_owned_tree(root: &Path, files: &[(String, Vec<u8>)]) -> Result<()> {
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

fn sha_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

fn entry(path: &str, start: u64, end: u64, expected_content: Option<&[u8]>) -> FileEntry {
    FileEntry {
        path: path.to_string(),
        start,
        end,
        sha256: expected_content.map(sha_hex),
    }
}

fn no_progress() -> &'static ProgressFn<'static> {
    &|_: Progress| {}
}

#[derive(Default)]
struct ProviderState {
    validate_tokens: Vec<String>,
    create_calls: Vec<(String, String, bool)>, // token, repo name, private
}

/// Recording / failing provider for pipeline failure tests.
struct FakeProvider {
    base: PathBuf,
    validate_error: Option<String>,
    fail_create_on_call: Option<usize>, // 1-based
    url_suffix: String,
    bare_suffix: String,
    state: Mutex<ProviderState>,
}

impl FakeProvider {
    fn new(base: PathBuf) -> Self {
        Self {
            base,
            validate_error: None,
            fail_create_on_call: None,
            url_suffix: String::new(),
            bare_suffix: ".git".to_string(),
            state: Mutex::new(ProviderState::default()),
        }
    }
    fn validate_count(&self) -> usize {
        self.state.lock().unwrap().validate_tokens.len()
    }
    fn create_calls(&self) -> Vec<(String, String, bool)> {
        self.state.lock().unwrap().create_calls.clone()
    }
}

impl RepoProvider for FakeProvider {
    fn validate_token(&self, token: &str) -> Result<String> {
        self.state
            .lock()
            .unwrap()
            .validate_tokens
            .push(token.to_string());
        if let Some(msg) = &self.validate_error {
            bail!("{msg}");
        }
        Ok("tester".to_string())
    }
    fn create_repo(&self, token: &str, name: &str, private: bool) -> Result<String> {
        let call_no = {
            let mut st = self.state.lock().unwrap();
            st.create_calls
                .push((token.to_string(), name.to_string(), private));
            st.create_calls.len()
        };
        if self.fail_create_on_call == Some(call_no) {
            bail!("repo creation boom on call {call_no}");
        }
        let bare = self.base.join(format!("{name}{}", self.bare_suffix));
        if !bare.exists() {
            let st = Command::new("git")
                .args(["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()])
                .status()?;
            assert!(st.success(), "git init --bare failed");
        }
        Ok(format!("{}{}", bare.to_string_lossy(), self.url_suffix))
    }
}

struct MergedSetup {
    base: PathBuf,
    download_path: PathBuf,
    manifest: Manifest,
}

/// scan -> merge -> lay chunks out as cloned repos named root_<group>.
fn merged_setup(
    tag: &str,
    files: &[(String, Vec<u8>)],
    chunk_size: u64,
    chunks_per_repo: u64,
) -> MergedSetup {
    let base = temp_base(tag);
    let src = base.join("root");
    write_owned_tree(&src, files).unwrap();
    let scanned = scan(&src).unwrap();
    let raw = base.join("raw");
    fs::create_dir_all(&raw).unwrap();
    let merged = merge_into_chunks(&scanned.files, &raw, chunk_size, chunks_per_repo).unwrap();
    let download_path = base.join("download");
    fs::create_dir_all(&download_path).unwrap();
    let mut repos = Vec::new();
    for group in 0..merged.chunk_count.div_ceil(chunks_per_repo) {
        let from = raw.join(group.to_string());
        if from.exists() {
            fs::rename(&from, download_path.join(format!("root_{group}"))).unwrap();
        }
        repos.push(format!("https://github.com/u/root_{group}"));
    }
    let mut manifest = Manifest::new("root".into());
    manifest.chunk_size = chunk_size;
    manifest.chunks_per_repo = chunks_per_repo;
    manifest.dirs = scanned.dirs.clone();
    manifest.files = merged.files;
    manifest.repos = repos;
    MergedSetup {
        base,
        download_path,
        manifest,
    }
}

fn owned(files: &[(&str, Vec<u8>)]) -> Vec<(String, Vec<u8>)> {
    files
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

fn assert_roundtrip(tag: &str, files: &[(String, Vec<u8>)], chunk_size: u64, cpr: u64) {
    let setup = merged_setup(tag, files, chunk_size, cpr);
    let out = setup.base.join("out");
    recreate(&setup.manifest, &setup.download_path, &out).unwrap();
    let got = read_tree(&out.join("root")).unwrap();
    let expected: BTreeMap<String, Vec<u8>> =
        files.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    assert_eq!(got, expected, "roundtrip {tag}");
    cleanup(&setup.base);
}

// ---- Chunk-boundary matrix (single file, chunk=10, cpr=2) ----

macro_rules! boundary_case {
    ($name:ident, $size:expr, $tag:literal) => {
        #[test]
        fn $name() {
            let size: usize = $size;
            let data: Vec<u8> = (0..size).map(|i| b'A' + (i % 26) as u8).collect();
            assert_roundtrip($tag, &[("only.bin".to_string(), data)], 10, 2);
        }
    };
}

boundary_case!(boundary_size_0_empty_only_file, 0, "bnd0");
boundary_case!(boundary_size_1, 1, "bnd1");
boundary_case!(boundary_size_9_chunk_minus_1, 9, "bnd9");
boundary_case!(boundary_size_10_exactly_one_chunk, 10, "bnd10");
boundary_case!(boundary_size_11_chunk_plus_1, 11, "bnd11");
boundary_case!(boundary_size_19, 19, "bnd19");
boundary_case!(boundary_size_20_exact_repo_group, 20, "bnd20");
boundary_case!(boundary_size_21_group_plus_1, 21, "bnd21");
boundary_case!(boundary_size_39, 39, "bnd39");
boundary_case!(boundary_size_40_exact_two_groups, 40, "bnd40");
boundary_case!(boundary_size_41, 41, "bnd41");
boundary_case!(boundary_size_99_many_chunks_groups, 99, "bnd99");

#[test]
fn middle_file_ends_on_chunk_boundary() {
    assert_roundtrip(
        "midchunk",
        &owned(&[
            ("a", b"12345".to_vec()), // 5
            ("b", b"12345".to_vec()), // ends at 10 = chunk boundary
            ("c", b"z".repeat(7)),    // 7
        ]),
        10,
        2,
    );
}

#[test]
fn middle_file_ends_on_repo_group_boundary() {
    assert_roundtrip(
        "midgroup",
        &owned(&[
            ("a", b"A".repeat(7)),  // 7
            ("b", b"B".repeat(13)), // ends at 20 = group boundary (2x10)
            ("c", b"C".repeat(3)),
            ("d", b"D".repeat(17)), // crosses next group
        ]),
        10,
        2,
    );
}

#[test]
fn last_file_ends_on_repo_group_boundary_after_small_files() {
    assert_roundtrip(
        "lastgroup",
        &owned(&[
            ("a", b"1".to_vec()),
            ("b", b"2".repeat(9)),  // ends at 10
            ("c", b"3".repeat(10)), // ends at 20, last byte on group boundary
        ]),
        10,
        2,
    );
}

#[test]
fn first_file_exactly_fills_group_then_more_files() {
    assert_roundtrip(
        "firstgroup",
        &owned(&[
            ("a", b"A".repeat(20)),
            ("b", b"B".repeat(20)),
            ("c", b"C".to_vec()),
        ]),
        10,
        2,
    );
}

#[test]
fn many_tiny_files_cross_repo_groups() {
    let mut files = Vec::new();
    for i in 0..25 {
        // 1-byte files: 25 chunks-worth of stream crosses 2 repo groups.
        files.push((format!("f{i:02}"), vec![b'a' + (i % 26) as u8]));
    }
    assert_roundtrip("tinymany", &files, 10, 2);
}

#[test]
fn empty_files_at_chunk_and_group_boundaries() {
    assert_roundtrip(
        "emptybnd",
        &owned(&[
            ("a", b"A".repeat(10)),  // ends at chunk boundary
            ("b-empty", Vec::new()), // empty exactly on chunk boundary
            ("c", b"C".repeat(10)),  // ends at group boundary (20)
            ("d-empty", Vec::new()), // empty exactly on group boundary
            ("e", b"e".to_vec()),
        ]),
        10,
        2,
    );
}

#[test]
fn file_spanning_many_chunks_and_groups() {
    assert_roundtrip(
        "spanmany",
        &owned(&[("big", b"Z".repeat(95)), ("tail", b"t".to_vec())]),
        10,
        2,
    );
}

#[test]
fn chunk_size_one_and_cpr_one() {
    assert_roundtrip(
        "cs1cpr1",
        &owned(&[
            ("a", b"abc".to_vec()),
            ("b", Vec::new()),
            ("c", b"d".to_vec()),
        ]),
        1,
        1,
    );
}

#[test]
fn chunk_size_three_cpr_two_boundaries() {
    assert_roundtrip(
        "cs3",
        &owned(&[
            ("a", b"12".to_vec()),
            ("b", b"3456".to_vec()), // ends at 6 = group boundary (2*3)
            ("c", b"7".repeat(7)),
        ]),
        3,
        2,
    );
}

#[test]
fn chunks_per_repo_huge_groups_everything_together() {
    assert_roundtrip(
        "cprhuge",
        &owned(&[("a", b"A".repeat(25)), ("b", b"B".to_vec())]),
        10,
        u64::MAX,
    );
}

#[test]
fn chunk_size_larger_than_total_data() {
    assert_roundtrip("csbig", &owned(&[("a", b"tiny".to_vec())]), 1_000_000, 2);
}

// ---- Merge-level behaviour ----

#[test]
fn merge_zero_chunk_size_errors() {
    let base = temp_base("mergezcs");
    let src = base.join("root");
    write_tree(&src, &[("a.txt", b"hello")]).unwrap();
    let scanned = scan(&src).unwrap();
    let raw = base.join("raw");
    fs::create_dir_all(&raw).unwrap();
    let err = merge_into_chunks(&scanned.files, &raw, 0, 2).err().unwrap();
    assert!(err.to_string().contains("chunk_size"), "{err:#}");
    cleanup(&base);
}

#[test]
fn merge_zero_chunks_per_repo_errors() {
    let base = temp_base("mergezcpr");
    let src = base.join("root");
    write_tree(&src, &[("a.txt", b"hello")]).unwrap();
    let scanned = scan(&src).unwrap();
    let raw = base.join("raw");
    fs::create_dir_all(&raw).unwrap();
    let err = merge_into_chunks(&scanned.files, &raw, 10, 0)
        .err()
        .unwrap();
    assert!(err.to_string().contains("chunks_per_repo"), "{err:#}");
    cleanup(&base);
}

#[test]
fn merge_missing_source_file_errors() {
    let base = temp_base("mergemiss");
    let raw = base.join("raw");
    fs::create_dir_all(&raw).unwrap();
    let sources = vec![ScannedFile {
        full_path: base.join("no-such-file.bin"),
        rel_path: "root/no-such-file.bin".to_string(),
    }];
    assert!(merge_into_chunks(&sources, &raw, 10, 2).is_err());
    cleanup(&base);
}

#[test]
fn merge_directory_as_source_errors() {
    let base = temp_base("mergedirsrc");
    fs::create_dir_all(base.join("adir")).unwrap();
    let raw = base.join("raw");
    fs::create_dir_all(&raw).unwrap();
    let sources = vec![ScannedFile {
        full_path: base.join("adir"),
        rel_path: "root/adir".to_string(),
    }];
    // Opening a directory succeeds on Linux; reading it must error, not
    // silently produce an empty entry.
    assert!(merge_into_chunks(&sources, &raw, 10, 2).is_err());
    cleanup(&base);
}

#[test]
fn merge_empty_source_list_produces_no_chunks_or_groups() {
    let base = temp_base("mergeempty");
    let raw = base.join("raw");
    fs::create_dir_all(&raw).unwrap();
    let outcome = merge_into_chunks(&[], &raw, 10, 2).unwrap();
    assert_eq!(outcome.chunk_count, 0);
    assert_eq!(outcome.total_bytes, 0);
    assert!(outcome.files.is_empty());
    assert!(group_names(&raw).unwrap().is_empty());
    assert_eq!(fs::read_dir(&raw).unwrap().count(), 0);
    cleanup(&base);
}

#[test]
fn merge_chunk_files_exact_sizes_no_phantom_chunk() {
    let base = temp_base("mergeexact");
    let src = base.join("root");
    write_tree(&src, &[("a.bin", &b"X".repeat(25))]).unwrap();
    let scanned = scan(&src).unwrap();
    let raw = base.join("raw");
    fs::create_dir_all(&raw).unwrap();
    let merged = merge_into_chunks(&scanned.files, &raw, 10, 2).unwrap();
    assert_eq!(merged.chunk_count, 3);
    assert_eq!(fs::read(raw.join("0/0.baz")).unwrap().len(), 10);
    assert_eq!(fs::read(raw.join("0/1.baz")).unwrap().len(), 10);
    assert_eq!(fs::read(raw.join("1/2.baz")).unwrap().len(), 5);
    assert!(!raw.join("1/3.baz").exists(), "no phantom trailing chunk");
    assert_eq!(
        group_names(&raw).unwrap(),
        vec!["0".to_string(), "1".to_string()]
    );
    cleanup(&base);
}

#[test]
fn merge_exact_boundary_produces_no_phantom_chunk() {
    let base = temp_base("mergeexact20");
    let src = base.join("root");
    write_tree(&src, &[("a.bin", &b"Y".repeat(20))]).unwrap();
    let scanned = scan(&src).unwrap();
    let raw = base.join("raw");
    fs::create_dir_all(&raw).unwrap();
    let merged = merge_into_chunks(&scanned.files, &raw, 10, 2).unwrap();
    assert_eq!(merged.chunk_count, 2);
    assert!(!raw.join("1/2.baz").exists());
    assert_eq!(group_names(&raw).unwrap(), vec!["0".to_string()]);
    cleanup(&base);
}

#[test]
fn group_names_numeric_sort_ignores_files_and_nonnumeric_dirs() {
    let base = temp_base("groupnames");
    let raw = base.join("raw");
    for d in ["10", "2", "1", "junk", "01x"] {
        fs::create_dir_all(raw.join(d)).unwrap();
    }
    fs::write(raw.join("3"), b"a file, not a dir").unwrap();
    assert_eq!(
        group_names(&raw).unwrap(),
        vec!["1".to_string(), "2".to_string(), "10".to_string()]
    );
    cleanup(&base);
}

// ---- Corruption ----

fn corrupt_setup(tag: &str) -> MergedSetup {
    // 25 bytes, chunk=10, cpr=10 => one repo root_0 with chunks 0,1,2.
    merged_setup(
        tag,
        &owned(&[("a.bin", b"0123456789ABCDEFGHIJKLMNO".to_vec())]),
        10,
        10,
    )
}

#[test]
fn truncated_last_chunk_errors() {
    let s = corrupt_setup("trunclast");
    let chunk = s.download_path.join("root_0/2.baz");
    fs::write(&chunk, b"OP").unwrap(); // expected 5 bytes (MNOPO? last 5)
    let err = recreate(&s.manifest, &s.download_path, &s.base.join("out")).unwrap_err();
    assert!(format!("{err:#}").contains("truncated"), "{err:#}");
    cleanup(&s.base);
}

#[test]
fn truncated_middle_chunk_errors() {
    let s = corrupt_setup("truncmid");
    fs::write(s.download_path.join("root_0/1.baz"), b"AB").unwrap();
    let err = recreate(&s.manifest, &s.download_path, &s.base.join("out")).unwrap_err();
    assert!(format!("{err:#}").contains("truncated"), "{err:#}");
    cleanup(&s.base);
}

#[test]
fn missing_chunk_file_errors() {
    let s = corrupt_setup("misschunk");
    fs::remove_file(s.download_path.join("root_0/1.baz")).unwrap();
    let err = recreate(&s.manifest, &s.download_path, &s.base.join("out")).unwrap_err();
    assert!(format!("{err:#}").contains("missing chunk file"), "{err:#}");
    cleanup(&s.base);
}

#[test]
fn byte_flipped_middle_chunk_detected_by_hash() {
    let s = corrupt_setup("flipmid");
    fs::write(s.download_path.join("root_0/1.baz"), b"XXXXXXXXXX").unwrap();
    let err = recreate(&s.manifest, &s.download_path, &s.base.join("out")).unwrap_err();
    assert!(format!("{err:#}").contains("SHA-256 mismatch"), "{err:#}");
    cleanup(&s.base);
}

#[test]
fn extra_trailing_bytes_in_chunk_are_ignored_output_still_correct() {
    // Documented leniency: recreate reads only the bytes each file range
    // needs and verifies hashes over those bytes, so garbage appended
    // beyond chunk_size does not corrupt the output (and is not flagged).
    let s = corrupt_setup("extratrail");
    let mut v = fs::read(s.download_path.join("root_0/2.baz")).unwrap();
    v.extend_from_slice(b"GARBAGE-EXTRA");
    fs::write(s.download_path.join("root_0/2.baz"), &v).unwrap();
    recreate(&s.manifest, &s.download_path, &s.base.join("out")).unwrap();
    let got = fs::read(s.base.join("out/root/a.bin")).unwrap();
    assert_eq!(got, b"0123456789ABCDEFGHIJKLMNO");
    cleanup(&s.base);
}

#[test]
fn chunk_file_replaced_by_directory_errors() {
    let s = corrupt_setup("chunkdir");
    let p = s.download_path.join("root_0/0.baz");
    fs::remove_file(&p).unwrap();
    fs::create_dir(&p).unwrap();
    assert!(recreate(&s.manifest, &s.download_path, &s.base.join("out")).is_err());
    cleanup(&s.base);
}

#[test]
fn empty_chunk_file_when_data_expected_errors() {
    let s = corrupt_setup("chunkempty");
    fs::write(s.download_path.join("root_0/0.baz"), b"").unwrap();
    let err = recreate(&s.manifest, &s.download_path, &s.base.join("out")).unwrap_err();
    assert!(format!("{err:#}").contains("truncated"), "{err:#}");
    cleanup(&s.base);
}

#[test]
fn recreate_huge_end_does_not_panic_on_chunk_end_overflow() {
    // chunk_size=10, end=u64::MAX: the chunk containing the last byte is
    // floor((MAX-1)/10), and (that+1)*10 = MAX+5 overflows u64 (panic in
    // debug, wrap in release). Must succeed/error cleanly, never panic.
    let base = temp_base("hugeoverflow");
    let download_path = base.join("download");
    let repo_dir = download_path.join("root_0");
    fs::create_dir_all(&repo_dir).unwrap();
    let chunk_size = 10u64;
    let start = u64::MAX - 5; // exactly the start of the last chunk
    let end = u64::MAX;
    let chunk = start / chunk_size;
    fs::write(repo_dir.join(format!("{chunk}.baz")), b"0123456789").unwrap();
    let mut m = Manifest::new("root".into());
    m.chunk_size = chunk_size;
    m.chunks_per_repo = u64::MAX;
    m.files = vec![entry("root/a.txt", start, end, Some(b"01234"))];
    m.repos = vec!["https://github.com/u/root_0".into()];
    let out = base.join("out");
    // With saturating arithmetic chunk_end saturates to u64::MAX, want=5,
    // and the file is exactly "01234". Before the fix this panicked.
    recreate(&m, &download_path, &out).unwrap();
    assert_eq!(fs::read(out.join("root/a.txt")).unwrap(), b"01234");
    cleanup(&base);
}

// ---- Malformed manifests ----

fn base_manifest() -> Manifest {
    let mut m = Manifest::new("root".into());
    m.chunk_size = 10;
    m.chunks_per_repo = 2;
    m.dirs = vec!["root".into()];
    m.files = vec![entry("root/a", 0, 3, Some(b"abc"))];
    m.repos = vec!["https://github.com/u/root_0".into()];
    m
}

fn v2_without(field: &str) -> String {
    let mut v = serde_json::to_value(base_manifest()).unwrap();
    v.as_object_mut().unwrap().remove(field);
    v.to_string()
}

#[test]
fn legacy_wrong_length_arrays_error() {
    for bad in [
        "[]",
        r#"[["root"]]"#,
        r#"[[],[],[],[],"root"]"#,            // 5 elements
        r#"[[],[],[],[],"root",[],"extra"]"#, // 7 elements
    ] {
        assert!(load_manifest_str(bad).is_err(), "should reject: {bad}");
    }
}

#[test]
fn legacy_range_tuple_wrong_lengths_error() {
    for ranges in [r#"[["root/a",0]]"#, r#"[["root/a",0,3,99]]"#, r#"[[]]"#] {
        let text = format!(r#"[[],[],[],{ranges},"root",[]]"#);
        assert!(load_manifest_str(&text).is_err(), "should reject: {text}");
    }
}

#[test]
fn legacy_range_float_negative_and_string_numbers_error() {
    for ranges in [
        r#"[["root/a",1.5,3]]"#,
        r#"[["root/a",0,3.5]]"#,
        r#"[["root/a",-1,3]]"#,
        r#"[["root/a",0,-3]]"#,
        r#"[["root/a","0",3]]"#,
    ] {
        let text = format!(r#"[[],[],[],{ranges},"root",["https://github.com/u/root_0"]]"#);
        assert!(load_manifest_str(&text).is_err(), "should reject: {text}");
    }
}

#[test]
fn legacy_non_string_fields_error() {
    for text in [
        r#"[[42],[],[],[],"root",[]]"#,                 // dirs element
        r#"[[],[],[],[],42,[]]"#,                       // root name
        r#"[[],[],[],[],"root",[42]]"#,                 // repo element
        r#"[[],[],[],[["root/a",0,3]],"root",[null]]"#, // null repo
        r#"[[],[],[],[[42,0,3]],"root",[]]"#,           // path not string
    ] {
        assert!(load_manifest_str(text).is_err(), "should reject: {text}");
    }
}

#[test]
fn legacy_ranges_not_arrays_error() {
    for text in [
        r#"[[],[],{},"root",[]]"#, // only 5 els handle elsewhere; here ranges obj below
        r#"[[],[],[],{},"root",[]]"#, // recreation ranges is an object
        r#"[[],[],[],[42],"root",[]]"#, // a range is a number
        r#"[[],[],[],["root/a"],"root",[]]"#, // a range is a string
    ] {
        assert!(load_manifest_str(text).is_err(), "should reject: {text}");
    }
}

#[test]
fn json_top_level_scalars_error() {
    for text in [r#""hello""#, "42", "null", "true", "3.14"] {
        assert!(load_manifest_str(text).is_err(), "should reject: {text}");
    }
}

#[test]
fn invalid_json_syntax_errors() {
    for text in [
        "",
        "   ",
        "{",
        r#"{"version":2,"#,
        "[1,2",
        "not json at all",
    ] {
        assert!(load_manifest_str(text).is_err(), "should reject: {text:?}");
    }
}

#[test]
fn v2_missing_each_required_field_errors() {
    for field in [
        "version",
        "root_name",
        "chunk_size",
        "chunks_per_repo",
        "dirs",
        "files",
        "repos",
    ] {
        let text = v2_without(field);
        assert!(
            load_manifest_str(&text).is_err(),
            "missing {field} should be rejected"
        );
    }
}

#[test]
fn v2_zero_chunk_size_and_zero_cpr_error() {
    let mut m = base_manifest();
    m.chunk_size = 0;
    assert!(load_manifest_str(&serde_json::to_string(&m).unwrap()).is_err());
    assert!(m.validate().is_err());
    let mut m2 = base_manifest();
    m2.chunks_per_repo = 0;
    assert!(load_manifest_str(&serde_json::to_string(&m2).unwrap()).is_err());
    assert!(m2.validate().is_err());
}

#[test]
fn v2_negative_float_and_string_chunk_fields_error() {
    for (field, value) in [
        ("chunk_size", serde_json::json!(-1)),
        ("chunk_size", serde_json::json!(10.5)),
        ("chunks_per_repo", serde_json::json!(-2)),
        ("chunks_per_repo", serde_json::json!("2")),
        ("version", serde_json::json!(-1)),
    ] {
        let mut v = serde_json::to_value(base_manifest()).unwrap();
        v[field] = value.clone();
        assert!(
            load_manifest_str(&v.to_string()).is_err(),
            "{field}={value} should be rejected"
        );
    }
}

#[test]
fn v2_unknown_versions_error() {
    for version in [0u32, 1, 3, 999, u32::MAX] {
        let mut m = base_manifest();
        m.version = version;
        assert!(
            load_manifest_str(&serde_json::to_string(&m).unwrap()).is_err(),
            "version {version} should be rejected"
        );
        assert!(m.validate().is_err(), "version {version}");
    }
}

#[test]
fn v2_empty_root_name_errors() {
    let mut m = base_manifest();
    m.root_name = String::new();
    assert!(m.validate().is_err());
    assert!(load_manifest_str(&serde_json::to_string(&m).unwrap()).is_err());
}

#[test]
fn v2_repos_too_short_for_referenced_chunks_errors() {
    let mut m = base_manifest();
    // end=25, chunk=10, cpr=2 => chunks 0,1,2 => groups 0,1 => 2 repos needed.
    m.files = vec![entry("root/a", 0, 25, None)];
    m.repos = vec!["https://github.com/u/root_0".into()];
    assert!(m.validate().is_err());
    assert!(load_manifest_str(&serde_json::to_string(&m).unwrap()).is_err());
}

#[test]
fn v2_huge_end_with_too_few_repos_errors_fast() {
    for end in [1_000_000_000u64, u64::MAX] {
        let mut m = base_manifest();
        m.files = vec![entry("root/a", 0, end, None)];
        m.repos = vec!["https://github.com/u/root_0".into()];
        // validate must reject via repo-count arithmetic, not loop.
        assert!(m.validate().is_err(), "end={end}");
        assert!(
            load_manifest_str(&serde_json::to_string(&m).unwrap()).is_err(),
            "end={end}"
        );
    }
}

#[test]
fn start_greater_than_end_errors() {
    let mut m = base_manifest();
    m.files = vec![entry("root/a", 10, 5, None)];
    assert!(m.validate().is_err());
    assert!(load_manifest_str(&serde_json::to_string(&m).unwrap()).is_err());
    // And recreate must not silently manufacture an empty file for it
    // (validate runs first inside recreate).
    let base = temp_base("startgtend");
    let dl = base.join("download");
    fs::create_dir_all(&dl).unwrap();
    assert!(recreate(&m, &dl, &base.join("out")).is_err());
    assert!(!base.join("out/root/a").exists());
    cleanup(&base);
}

#[test]
fn overlapping_file_ranges_error() {
    let mut m = base_manifest();
    m.files = vec![
        entry("root/a", 0, 10, Some(b"0123456789")),
        entry("root/b", 5, 15, Some(b"56789ABCDE")),
    ];
    assert!(m.validate().is_err());
    assert!(load_manifest_str(&serde_json::to_string(&m).unwrap()).is_err());
}

#[test]
fn nested_empty_range_inside_another_errors_but_boundary_empty_ok() {
    let mut m = base_manifest();
    m.files = vec![
        entry("root/a", 0, 10, None),
        entry("root/empty-inside", 5, 5, None),
    ];
    assert!(m.validate().is_err());
    // Empty file exactly at a boundary between two files is legitimate.
    let mut ok = base_manifest();
    ok.files = vec![
        entry("root/a", 0, 10, None),
        entry("root/empty", 10, 10, None),
        entry("root/b", 10, 15, None),
    ];
    assert!(ok.validate().is_ok());
}

#[test]
fn duplicate_file_paths_error() {
    let mut m = base_manifest();
    m.files = vec![
        entry("root/a", 0, 3, Some(b"abc")),
        entry("root/a", 3, 6, Some(b"def")),
    ];
    assert!(m.validate().is_err());
    assert!(load_manifest_str(&serde_json::to_string(&m).unwrap()).is_err());
}

#[test]
fn duplicate_normalized_file_paths_error() {
    // Note: "root/x/../a" is NOT a duplicate under join_under semantics
    // (the ".." is stripped, giving root/x/a), so it is not listed here.
    for alias in ["root/./a", "root//a", "/root/a"] {
        let mut m = base_manifest();
        m.files = vec![
            entry("root/a", 0, 3, Some(b"abc")),
            entry(alias, 3, 6, Some(b"def")),
        ];
        assert!(m.validate().is_err(), "alias {alias:?} duplicates root/a");
    }
}

#[test]
fn empty_or_dot_only_file_paths_error() {
    for path in ["", ".", "/", "..", "../", "./", "/.."] {
        let mut m = base_manifest();
        m.files = vec![entry(path, 0, 0, None)];
        assert!(m.validate().is_err(), "path {path:?} should be rejected");
    }
}

#[test]
fn gap_in_ranges_is_allowed_by_design() {
    // Bytes 0..5 are simply not referenced by any file. With a matching
    // hash this recreates exactly the declared slice (documented leniency).
    let base = temp_base("gaprange");
    let dl = base.join("download/root_0");
    fs::create_dir_all(&dl).unwrap();
    fs::write(dl.join("0.baz"), b"0123456789").unwrap();
    let mut m = base_manifest();
    m.files = vec![entry("root/a", 5, 8, Some(b"567"))];
    recreate(&m, &base.join("download"), &base.join("out")).unwrap();
    assert_eq!(fs::read(base.join("out/root/a")).unwrap(), b"567");
    cleanup(&base);
}

#[test]
fn out_of_order_disjoint_ranges_recreate_correctly() {
    let base = temp_base("orderranges");
    let dl = base.join("download/root_0");
    fs::create_dir_all(&dl).unwrap();
    fs::write(dl.join("0.baz"), b"012345").unwrap();
    let mut m = base_manifest();
    m.files = vec![
        entry("root/b", 3, 6, Some(b"345")),
        entry("root/a", 0, 3, Some(b"012")),
    ];
    recreate(&m, &base.join("download"), &base.join("out")).unwrap();
    assert_eq!(fs::read(base.join("out/root/a")).unwrap(), b"012");
    assert_eq!(fs::read(base.join("out/root/b")).unwrap(), b"345");
    cleanup(&base);
}

#[test]
fn malformed_sha256_string_fails_at_recreate_not_panic() {
    let base = temp_base("badsha");
    let dl = base.join("download/root_0");
    fs::create_dir_all(&dl).unwrap();
    fs::write(dl.join("0.baz"), b"abc").unwrap();
    let mut m = base_manifest();
    m.files = vec![FileEntry {
        path: "root/a".into(),
        start: 0,
        end: 3,
        sha256: Some("not-a-hex-hash".into()),
    }];
    let err = recreate(&m, &base.join("download"), &base.join("out")).unwrap_err();
    assert!(format!("{err:#}").contains("SHA-256 mismatch"), "{err:#}");
    cleanup(&base);
}

// ---- Path traversal in manifests ----

/// Sets up one chunk containing "0123456789" and a manifest with a single
/// 0..3 file at `file_path`. Returns (base, out_dir).
fn traversal_setup(tag: &str, file_path: &str) -> (PathBuf, PathBuf) {
    let base = temp_base(tag);
    let dl = base.join("download/root_0");
    fs::create_dir_all(&dl).unwrap();
    fs::write(dl.join("0.baz"), b"0123456789").unwrap();
    let mut m = Manifest::new("root".into());
    m.chunk_size = 10;
    m.chunks_per_repo = 10;
    m.files = vec![entry(file_path, 0, 3, Some(b"012"))];
    m.repos = vec!["https://github.com/u/root_0".into()];
    let out = base.join("out");
    recreate(&m, &base.join("download"), &out).unwrap();
    (base, out)
}

#[test]
fn traversal_dotdot_file_stays_inside_destination() {
    let (base, out) = traversal_setup("travdotdot", "../evil-dotdot-adv.txt");
    assert_eq!(fs::read(out.join("evil-dotdot-adv.txt")).unwrap(), b"012");
    assert!(!base.join("evil-dotdot-adv.txt").exists());
    assert!(!std::env::temp_dir().join("evil-dotdot-adv.txt").exists());
    assert_eq!(read_tree(&out).unwrap().len(), 1);
    cleanup(&base);
}

#[test]
fn traversal_absolute_file_stays_inside_destination() {
    let unique = "evil-abs-adv.txt";
    let abs_path = format!("/tmp/{unique}");
    let (base, out) = traversal_setup("travabs", &abs_path);
    assert_eq!(fs::read(out.join("tmp").join(unique)).unwrap(), b"012");
    assert!(!Path::new("/tmp").join(unique).exists());
    cleanup(&base);
}

#[test]
fn traversal_mixed_a_dotdot_b_stays_inside_destination() {
    let (base, out) = traversal_setup("travmixed", "a/../evil-mixed-adv.txt");
    // join_under strips ".." rather than resolving it, so the file lands
    // at out/a/evil-mixed-adv.txt -- inside, which is what matters.
    assert_eq!(fs::read(out.join("a/evil-mixed-adv.txt")).unwrap(), b"012");
    assert!(!base.join("evil-mixed-adv.txt").exists());
    assert!(!out.join("evil-mixed-adv.txt").exists());
    cleanup(&base);
}

#[test]
fn traversal_windows_drive_style_stays_inside_destination() {
    let file_path = "C:\\evil\\evil-win-adv.txt";
    let (base, out) = traversal_setup("travwin", file_path);
    let tree = read_tree(&out).unwrap();
    assert_eq!(
        tree.len(),
        1,
        "exactly one file, somewhere under out: {tree:?}"
    );
    assert!(tree.values().all(|v| v == b"012"));
    assert!(!base.join("evil-win-adv.txt").exists());
    cleanup(&base);
}

#[test]
fn traversal_multiple_hostile_paths_all_contained() {
    let base = temp_base("travmulti");
    let dl = base.join("download/root_0");
    fs::create_dir_all(&dl).unwrap();
    fs::write(dl.join("0.baz"), b"0123456789").unwrap();
    let mut m = Manifest::new("root".into());
    m.chunk_size = 10;
    m.chunks_per_repo = 10;
    m.files = vec![
        entry("../evil1-adv.txt", 0, 2, Some(b"01")),
        entry("/etc/evil2-adv.txt", 2, 4, Some(b"23")),
        entry("x/../../evil3-adv.txt", 4, 6, Some(b"45")),
        entry("./evil4-adv.txt", 6, 8, Some(b"67")),
    ];
    m.repos = vec!["https://github.com/u/root_0".into()];
    let out = base.join("out");
    recreate(&m, &base.join("download"), &out).unwrap();
    let tree = read_tree(&out).unwrap();
    assert_eq!(tree.len(), 4);
    for (rel, data) in &tree {
        assert!(!rel.starts_with(".."), "escaped: {rel}");
        assert!(!rel.starts_with('/'), "absolute: {rel}");
        assert_eq!(data.len(), 2);
    }
    assert!(!base.join("evil1-adv.txt").exists());
    assert!(!Path::new("/etc/evil2-adv.txt").exists());
    cleanup(&base);
}

#[test]
fn traversal_dirs_via_download_stay_inside_destination() {
    let base = temp_base("travdirsdl");
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let mut m = Manifest::new("root".into());
    m.dirs = vec![
        "../evil-dir-adv".into(),
        "/tmp/abs-dir-adv".into(),
        "root/../sneaky-adv".into(),
        ".".into(),
        "..".into(),
    ];
    let map_path = map_dir.join("root.map");
    m.save(&map_path).unwrap();
    let dest = base.join("dest");
    fs::create_dir_all(&dest).unwrap();
    download(&map_path, &dest, None, false, no_progress()).unwrap();
    assert!(!base.join("evil-dir-adv").exists());
    assert!(!Path::new("/tmp/abs-dir-adv").exists());
    assert!(dest.join("recreation/evil-dir-adv").is_dir());
    assert!(dest.join("recreation/tmp/abs-dir-adv").is_dir());
    assert!(dest.join("recreation/root/sneaky-adv").is_dir());
    cleanup(&base);
}

#[test]
fn traversal_file_via_download_stays_inside_destination() {
    // End-to-end: a manifest whose only file is "../evil-file-adv.txt",
    // backed by a real local bare repo pushed through git_ops.
    let base = temp_base("travfiledl");
    let bare = base.join("root_0.git");
    let st = Command::new("git")
        .args(["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()])
        .status()
        .unwrap();
    assert!(st.success());
    let work = base.join("work");
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join("0.baz"), b"0123456789").unwrap();
    git_ops::init_repo(&work, bare.to_str().unwrap()).unwrap();
    git_ops::commit_all(&work, "chunks").unwrap();
    git_ops::push(&work, None).unwrap();

    let mut m = Manifest::new("root".into());
    m.chunk_size = 10;
    m.chunks_per_repo = 10;
    m.files = vec![entry("../evil-file-adv.txt", 0, 3, Some(b"012"))];
    m.repos = vec![bare.to_string_lossy().to_string()];
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let map_path = map_dir.join("root.map");
    m.save(&map_path).unwrap();

    let dest = base.join("dest");
    fs::create_dir_all(&dest).unwrap();
    download(&map_path, &dest, None, false, no_progress()).unwrap();
    assert_eq!(
        fs::read(dest.join("recreation/evil-file-adv.txt")).unwrap(),
        b"012"
    );
    assert!(!base.join("evil-file-adv.txt").exists());
    assert!(!dest.join("evil-file-adv.txt").exists());
    cleanup(&base);
}

#[test]
fn join_under_never_escapes_for_assorted_inputs() {
    let base = Path::new("/dest-base");
    for rel in [
        "../x",
        "../../x/y",
        "/etc/passwd",
        "a/../../b",
        "./a",
        "a/./b/",
        "//double-slash/x",
        "C:\\windows\\x",
        "..\\windows-x",
    ] {
        let joined = join_under(base, rel);
        // Every component after the base must be a plain Normal component:
        // no ParentDir/RootDir/Prefix can appear because join_under only
        // ever pushes Normal components.
        assert!(joined.starts_with(base), "{rel} -> {joined:?}");
        for comp in joined.components().skip(1) {
            assert!(
                matches!(comp, Component::Normal(_)),
                "{rel} -> {joined:?} has non-normal {comp:?}"
            );
        }
    }
}

/// KNOWN LIMITATION (ignored): `recreate()` assumes its destination is a
/// fresh/empty directory (which the download pipeline guarantees). If a
/// caller pre-plants a symlink inside the destination, file creation
/// follows it out of the destination. Hardening this needs no-follow file
/// creation per component (platform-specific) -- a redesign, not a minimal
/// fix -- so this stays ignored and is reported instead. The download
/// pipeline itself is not exploitable this way: it rejects non-empty
/// destinations and creates the recreation tree itself before any
/// manifest-controlled names are used, and recreating never creates
/// symlinks.
#[test]
#[ignore = "known limitation: recreate trusts a pre-existing destination tree; see comment"]
fn recreate_preplanted_symlink_in_destination_should_not_escape() {
    let base = temp_base("symlinkescape");
    let outside = base.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let out = base.join("out");
    fs::create_dir_all(out.join("root")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, out.join("root/link")).unwrap();

    let dl = base.join("download/root_0");
    fs::create_dir_all(&dl).unwrap();
    fs::write(dl.join("0.baz"), b"0123456789").unwrap();
    let mut m = Manifest::new("root".into());
    m.chunk_size = 10;
    m.chunks_per_repo = 10;
    m.files = vec![entry("root/link/evil-symlink-adv.txt", 0, 3, Some(b"012"))];
    m.repos = vec!["https://github.com/u/root_0".into()];
    let result = recreate(&m, &base.join("download"), &out);
    assert!(
        result.is_err(),
        "writing through a planted symlink must fail"
    );
    assert!(!outside.join("evil-symlink-adv.txt").exists());
    cleanup(&base);
}

// ---- Filenames & scan edge cases ----

/// Full upload -> download roundtrip with the fake provider; returns
/// (base, recreated tree contents relative to <root>, outcome).
fn upload_download_roundtrip(
    tag: &str,
    root_name: &str,
    extra_dirs: &[&str],
    files: &[(&str, &[u8])],
) -> (PathBuf, BTreeMap<String, Vec<u8>>, UploadOutcome) {
    let base = temp_base(tag);
    let src = base.join(root_name);
    fs::create_dir_all(&src).unwrap();
    for d in extra_dirs {
        fs::create_dir_all(src.join(d)).unwrap();
    }
    write_tree(&src, files).unwrap();
    let raw = base.join("raw");
    let map_dir = base.join("maps");
    fs::create_dir_all(&raw).unwrap();
    fs::create_dir_all(&map_dir).unwrap();
    let provider = FakeProvider::new(base.join("github"));
    fs::create_dir_all(&provider.base).unwrap();
    let opts = UploadOptions {
        source: src,
        raw_path: Some(raw),
        map_dir,
        token: "tok".into(),
        chunk_size: 10,
        chunks_per_repo: 2,
        private_repos: false,
        keep_work_dir: false,
    };
    let outcome = upload_with(&opts, &provider, no_progress()).unwrap();
    let dest = base.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let dl = download(&outcome.map_path, &dest, None, false, no_progress()).unwrap();
    let got = read_tree(&dl.recreation_path.join(root_name)).unwrap();
    (base, got, outcome)
}

#[test]
fn tricky_filenames_upload_download_roundtrip() {
    let files: Vec<(&str, &[u8])> = vec![
        ("sp ace.txt", b"spaces"),
        ("-leading-dash.txt", b"dash"),
        ("[brackets].txt", b"brackets"),
        ("semi;colon.txt", b"semi"),
        ("dollar$(touch hacked-adv).txt", b"dollar"),
        ("`backtick`.txt", b"tick"),
        ("'single'.txt", b"single"),
        ("comma,plus+.txt", b"comma"),
        ("paren file (1).txt", b"paren"),
        ("café-☃.txt", "snowman".as_bytes()),
        ("emoji-🐱🐶.bin", b"\x00\x01\x02"),
        (".env", b"SECRET=nope"),
        (".hidden/inner.txt", b"hidden-inner"),
        ("sub dir/-dash-in-sub.txt", b"subdash"),
    ];
    let expected: BTreeMap<String, Vec<u8>> = files
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_vec()))
        .collect();
    let (base, got, _outcome) =
        upload_download_roundtrip("trickyupload", "root", &["empty dir", ".hidden"], &files);
    assert_eq!(got, expected);
    // No shell was involved anywhere, so the $(touch ...) name must not
    // have executed: no "hacked-adv" file in cwd or the temp base.
    assert!(!Path::new("hacked-adv").exists());
    assert!(!base.join("hacked-adv").exists());
    assert!(base.join("dest/recreation/root/empty dir").is_dir());
    cleanup(&base);
}

#[test]
fn leading_dash_root_folder_upload_download_roundtrip() {
    let files: Vec<(&str, &[u8])> = vec![("a.txt", b"hello-dash-root")];
    let (base, got, outcome) = upload_download_roundtrip("dashroot", "-dashroot", &[], &files);
    assert_eq!(
        got.get("a.txt").map(|v| v.as_slice()),
        Some(b"hello-dash-root".as_slice())
    );
    // repo_name trims the leading '-' so managed repos are "dashroot_N".
    assert!(outcome.repos.iter().all(|r| r.contains("dashroot")));
    cleanup(&base);
}

#[test]
fn unicode_and_emoji_names_roundtrip_direct() {
    assert_roundtrip(
        "unicode",
        &owned(&[
            ("café ☃️.txt", "☃".repeat(20).into_bytes()),
            ("日本語ファイル.bin", vec![0u8; 21]),
            ("emoji/🐱🐶🐭.bin", b"menagerie".to_vec()),
        ]),
        10,
        2,
    );
}

#[test]
fn deep_nesting_25_levels_roundtrip() {
    let mut rel = String::new();
    for i in 0..25 {
        rel.push_str(&format!("level{i:02}/"));
    }
    rel.push_str("leaf.txt");
    let mut files = vec![(rel.clone(), b"deep-leaf".to_vec())];
    // Empty dirs interleaved at a few depths.
    files.push(("level00/empty-mid".to_string(), Vec::new()));
    let setup = merged_setup("deepnest", &files, 10, 2);
    let out = setup.base.join("out");
    recreate(&setup.manifest, &setup.download_path, &out).unwrap();
    assert_eq!(fs::read(out.join("root").join(&rel)).unwrap(), b"deep-leaf");
    // Manifest dirs include the deep chain plus an interleaved empty dir.
    assert!(setup.manifest.dirs.iter().any(|d| d.contains("level24")));
    cleanup(&setup.base);
}

#[test]
fn very_long_filename_roundtrip() {
    let name = format!("{}.txt", "a".repeat(240));
    assert_eq!(name.len(), 244);
    assert_roundtrip(
        "longname",
        &owned(&[(&name, b"long-name-data".to_vec())]),
        10,
        2,
    );
}

#[test]
fn empty_dirs_interleaved_with_files_roundtrip_via_download() {
    // Empty dirs at several depths must survive upload->download purely
    // via manifest.dirs (no file data references them).
    let files: Vec<(&str, &[u8])> = vec![
        ("a/one.txt", b"1"),
        ("b/two.txt", b"22"),
        ("a/deep/three.txt", b"333"),
    ];
    let (base, got, _o) = upload_download_roundtrip(
        "emptydirsdl",
        "root",
        &["a/empty-a", "b/empty-b/c", "totally-empty"],
        &files,
    );
    let rec = base.join("dest/recreation/root");
    assert!(rec.join("a/empty-a").is_dir());
    assert!(rec.join("b/empty-b/c").is_dir());
    assert!(rec.join("totally-empty").is_dir());
    assert_eq!(got.len(), 3);
    cleanup(&base);
}

fn assert_scan_rejects_one_file(tag: &str, rel: &str) {
    let base = temp_base(tag);
    let src = base.join("root");
    fs::create_dir_all(&src).unwrap();
    let p = src.join(rel);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&p, b"x").unwrap();
    assert!(scan(&src).is_err(), "{rel:?} should be rejected by scan");
    cleanup(&base);
}

#[test]
fn scan_rejects_glob_and_windows_forbidden_characters() {
    for (i, rel) in [
        "star*.txt",
        "quest?.txt",
        "pipe|.txt",
        "less<.txt",
        "great>.txt",
        "colon:.txt",
        "quote\".txt",
    ]
    .iter()
    .enumerate()
    {
        assert_scan_rejects_one_file(&format!("globchar{i}"), rel);
    }
}

#[test]
fn scan_rejects_trailing_dot_space_and_control_names() {
    assert_scan_rejects_one_file("traildot", "file.");
    assert_scan_rejects_one_file("trailspace", "file ");
    assert_scan_rejects_one_file("newline", "new\nline.txt");
    assert_scan_rejects_one_file("tabname", "ta\tb.txt");
}

#[test]
fn scan_rejects_reserved_device_names() {
    for (i, rel) in [
        "CON", "con.txt", "Aux", "nul", "COM1", "lpt9.txt", "Prn.log",
    ]
    .iter()
    .enumerate()
    {
        assert_scan_rejects_one_file(&format!("reserved{i}"), rel);
    }
}

#[test]
fn scan_allows_near_reserved_names() {
    let base = temp_base("nearreserved");
    let src = base.join("root");
    write_tree(
        &src,
        &[
            ("auxiliary.txt", b"a"),
            ("con-air.txt", b"b"),
            ("com10.txt", b"c"),
            ("lpt.txt", b"d"),
            ("console.txt", b"e"),
        ],
    )
    .unwrap();
    let scanned = scan(&src).unwrap();
    assert_eq!(scanned.files.len(), 5);
    cleanup(&base);
}

fn scan_summary(s: &uploadit_core::scan::Scan) -> (String, Vec<String>, Vec<String>) {
    (
        s.root_name.clone(),
        s.dirs.clone(),
        s.files.iter().map(|f| f.rel_path.clone()).collect(),
    )
}

fn make_scan_tree(tag: &str) -> PathBuf {
    let base = temp_base(tag);
    let src = base.join("root");
    fs::create_dir_all(src.join("sub/deep")).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();
    fs::write(src.join("sub/b.txt"), b"b").unwrap();
    fs::write(src.join("sub/deep/c.txt"), b"c").unwrap();
    base
}

#[test]
fn scan_dot_component_trailing_and_double_slash_match() {
    let base = make_scan_tree("scanvariants");
    let direct = scan_summary(&scan(&base.join("root")).unwrap());
    for variant in [
        base.join("root/"),
        base.join("root//"),
        base.join("./root"),
        base.join("root/."),
        base.join("root/./"),
    ] {
        assert_eq!(
            scan_summary(&scan(&variant).unwrap()),
            direct,
            "{variant:?}"
        );
    }
    cleanup(&base);
}

#[test]
fn scan_via_dotdot_component_matches_direct() {
    let base = make_scan_tree("scandotdot");
    let direct = scan_summary(&scan(&base.join("root")).unwrap());
    // "root/sub/.." terminates in ParentDir (canonicalise fallback path).
    assert_eq!(
        scan_summary(&scan(&base.join("root/sub/..")).unwrap()),
        direct
    );
    // An existing intermediate dir keeps the ".." lexical.
    assert_eq!(
        scan_summary(&scan(&base.join("root/sub/../")).unwrap()),
        direct
    );
    cleanup(&base);
}

fn relative_path(from_dir: &Path, to: &Path) -> PathBuf {
    let from: Vec<String> = from_dir
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect();
    let dest: Vec<String> = to
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect();
    let mut common = 0;
    while common < from.len().min(dest.len()) && from[common] == dest[common] {
        common += 1;
    }
    let mut rel = PathBuf::new();
    for _ in common..from.len() {
        rel.push("..");
    }
    for comp in &dest[common..] {
        rel.push(comp);
    }
    if rel.as_os_str().is_empty() {
        rel.push(".");
    }
    rel
}

#[test]
fn scan_relative_source_matches_absolute() {
    let base = make_scan_tree("scanrelative");
    let direct = scan_summary(&scan(&base.join("root")).unwrap());
    let cwd = std::env::current_dir().unwrap();
    let rel = relative_path(&cwd, &base.join("root"));
    let via_rel = scan_summary(&scan(&rel).unwrap());
    assert_eq!(via_rel, direct);
    cleanup(&base);
}

#[test]
fn scan_deterministic_regardless_of_creation_order() {
    let names = ["z-last.txt", "a-first.txt", "m/sub.txt", "m/a.txt", "b.txt"];
    let make = |tag: &str, order: &[&str]| -> Vec<String> {
        let base = temp_base(tag);
        let src = base.join("root");
        fs::create_dir_all(&src).unwrap();
        for rel in order {
            let p = src.join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&p, rel.as_bytes()).unwrap();
        }
        let scanned = scan(&src).unwrap();
        let rels: Vec<String> = scanned.files.iter().map(|f| f.rel_path.clone()).collect();
        let dirs = scanned.dirs.clone();
        cleanup(&base);
        // dirs must be sorted too; return both flattened with separator.
        let mut out = dirs;
        out.push("|".to_string());
        out.extend(rels);
        out
    };
    let forward = make("detfwd", &names);
    let mut reversed = names;
    reversed.reverse();
    let backward = make("detbwd", &reversed);
    assert_eq!(forward, backward);
    // And the file section is lexicographically sorted.
    let sep = forward.iter().position(|x| x == "|").unwrap();
    let files = &forward[sep + 1..];
    let mut sorted = files.to_vec();
    sorted.sort();
    assert_eq!(files, sorted.as_slice());
}

#[test]
fn scan_empty_folder_only_root_dir() {
    let base = temp_base("scanempty");
    let src = base.join("lonely");
    fs::create_dir_all(&src).unwrap();
    let scanned = scan(&src).unwrap();
    assert_eq!(scanned.root_name, "lonely");
    assert_eq!(scanned.dirs, vec!["lonely".to_string()]);
    assert!(scanned.files.is_empty());
    cleanup(&base);
}

#[cfg(unix)]
#[test]
fn scan_symlink_file_inside_errors() {
    let base = temp_base("scanlinkfile");
    let src = base.join("root");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("real.txt"), b"data").unwrap();
    std::os::unix::fs::symlink(src.join("real.txt"), src.join("link.txt")).unwrap();
    let err = scan(&src).unwrap_err();
    assert!(format!("{err:#}").contains("symlink"), "{err:#}");
    cleanup(&base);
}

#[cfg(unix)]
#[test]
fn scan_symlink_dir_inside_errors() {
    let base = temp_base("scanlinkdir");
    let src = base.join("root");
    fs::create_dir_all(src.join("realdir")).unwrap();
    fs::write(src.join("realdir/f.txt"), b"data").unwrap();
    std::os::unix::fs::symlink(src.join("realdir"), src.join("linkdir")).unwrap();
    let err = scan(&src).unwrap_err();
    assert!(format!("{err:#}").contains("symlink"), "{err:#}");
    cleanup(&base);
}

#[cfg(unix)]
#[test]
fn scan_broken_symlink_inside_errors() {
    let base = temp_base("scanbrokenlink");
    let src = base.join("root");
    fs::create_dir_all(&src).unwrap();
    std::os::unix::fs::symlink("/no/such/target-adv", src.join("broken")).unwrap();
    let err = scan(&src).unwrap_err();
    assert!(format!("{err:#}").contains("symlink"), "{err:#}");
    cleanup(&base);
}

#[cfg(unix)]
#[test]
fn scan_root_symlink_errors_strictly() {
    // Strict by design: pointing scan at a symlink path is rejected with
    // a clear message rather than silently following it.
    let base = temp_base("scanrootlink");
    let src = base.join("realroot");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();
    let link = base.join("linkroot");
    std::os::unix::fs::symlink(&src, &link).unwrap();
    let err = scan(&link).unwrap_err();
    assert!(format!("{err:#}").contains("symlink"), "{err:#}");
    cleanup(&base);
}

#[cfg(unix)]
#[test]
fn scan_fifo_inside_errors_instead_of_silently_skipping() {
    let base = temp_base("scanfifo");
    let src = base.join("root");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();
    let st = Command::new("mkfifo")
        .arg(src.join("pipe"))
        .status()
        .unwrap();
    assert!(st.success(), "mkfifo failed");
    let err = scan(&src).unwrap_err();
    assert!(
        format!("{err:#}").contains("unsupported"),
        "fifo must be rejected explicitly, got: {err:#}"
    );
    cleanup(&base);
}

#[cfg(unix)]
#[test]
fn scan_non_utf8_filename_errors() {
    use std::os::unix::ffi::OsStrExt;
    let base = temp_base("scannonutf8");
    let src = base.join("root");
    fs::create_dir_all(&src).unwrap();
    let bad_name = std::ffi::OsStr::from_bytes(&[b'b', b'a', b'd', 0xff]);
    fs::write(src.join(bad_name), b"x").unwrap();
    assert!(scan(&src).is_err());
    cleanup(&base);
}

// ---- Upload validation & failure cleanup ----

fn upload_opts(source: PathBuf, raw_path: Option<PathBuf>, map_dir: PathBuf) -> UploadOptions {
    UploadOptions {
        source,
        raw_path,
        map_dir,
        token: "tok-adv".into(),
        chunk_size: 10,
        chunks_per_repo: 2,
        private_repos: false,
        keep_work_dir: false,
    }
}

fn make_source(base: &Path, root_name: &str, bytes: &[u8]) -> PathBuf {
    let src = base.join(root_name);
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.bin"), bytes).unwrap();
    src
}

fn temp_workdirs_with_prefix(prefix: &str) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(std::env::temp_dir())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().starts_with(prefix))
                .unwrap_or(false)
        })
        .collect();
    v.sort();
    v
}

fn kept_path_from_error(err: &anyhow::Error) -> PathBuf {
    let text = format!("{err:#}");
    let marker = "work directory kept for inspection at ";
    let pos = text
        .find(marker)
        .unwrap_or_else(|| panic!("error should mention kept work dir: {text}"));
    let rest = &text[pos + marker.len()..];
    let end = rest.find(": ").unwrap_or(rest.len());
    PathBuf::from(rest[..end].trim())
}

fn collecting_progress() -> (Arc<Mutex<Vec<Progress>>>, impl Fn(Progress)) {
    let collected = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&collected);
    (collected, move |p: Progress| sink.lock().unwrap().push(p))
}

fn stages_of(collected: &Arc<Mutex<Vec<Progress>>>) -> Vec<Progress> {
    collected.lock().unwrap().clone()
}

#[test]
fn upload_map_dir_is_file_errors_without_provider_calls() {
    let base = temp_base("upmapfile");
    let src = make_source(&base, "root", b"hello world data");
    let map_file = base.join("not-a-dir");
    fs::write(&map_file, b"x").unwrap();
    let provider = FakeProvider::new(base.join("github"));
    let opts = upload_opts(src, None, map_file);
    let err = upload_with(&opts, &provider, no_progress()).err().unwrap();
    assert!(format!("{err:#}").contains("map directory"), "{err:#}");
    assert_eq!(provider.validate_count(), 0);
    assert!(provider.create_calls().is_empty());
    cleanup(&base);
}

#[test]
fn upload_source_missing_errors_without_provider_calls_or_map() {
    let base = temp_base("upsrcmissing");
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    fs::create_dir_all(base.join("github")).unwrap();
    let provider = FakeProvider::new(base.join("github"));
    let opts = upload_opts(base.join("no-such-source"), None, map_dir.clone());
    assert!(upload_with(&opts, &provider, no_progress()).is_err());
    assert_eq!(provider.validate_count(), 0);
    assert!(provider.create_calls().is_empty());
    assert_eq!(fs::read_dir(&map_dir).unwrap().count(), 0);
    cleanup(&base);
}

#[test]
fn upload_supplied_raw_nonexistent_errors_and_is_not_created() {
    let base = temp_base("uprawmissing");
    let src = make_source(&base, "root", b"hello world data");
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let raw = base.join("no-raw-dir");
    let provider = FakeProvider::new(base.join("github"));
    let opts = upload_opts(src, Some(raw.clone()), map_dir);
    let err = upload_with(&opts, &provider, no_progress()).err().unwrap();
    assert!(format!("{err:#}").contains("raw_path"), "{err:#}");
    assert!(!raw.exists());
    assert!(provider.create_calls().is_empty());
    cleanup(&base);
}

#[test]
fn upload_supplied_raw_is_file_errors() {
    let base = temp_base("uprawfile");
    let src = make_source(&base, "root", b"hello world data");
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let raw = base.join("rawfile");
    fs::write(&raw, b"sentinel").unwrap();
    let provider = FakeProvider::new(base.join("github"));
    let opts = upload_opts(src, Some(raw.clone()), map_dir);
    assert!(upload_with(&opts, &provider, no_progress()).is_err());
    assert_eq!(fs::read(&raw).unwrap(), b"sentinel");
    assert!(provider.create_calls().is_empty());
    cleanup(&base);
}

#[test]
fn upload_supplied_raw_nonempty_errors_and_contents_untouched() {
    let base = temp_base("uprawnonempty");
    let src = make_source(&base, "root", b"hello world data");
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let raw = base.join("raw");
    fs::create_dir_all(&raw).unwrap();
    fs::write(raw.join("keepme.txt"), b"precious").unwrap();
    let provider = FakeProvider::new(base.join("github"));
    let opts = upload_opts(src, Some(raw.clone()), map_dir.clone());
    let err = upload_with(&opts, &provider, no_progress()).err().unwrap();
    assert!(format!("{err:#}").contains("must be empty"), "{err:#}");
    assert_eq!(fs::read(raw.join("keepme.txt")).unwrap(), b"precious");
    assert_eq!(provider.validate_count(), 0);
    assert_eq!(fs::read_dir(&map_dir).unwrap().count(), 0);
    cleanup(&base);
}

#[test]
fn upload_validate_token_fails_auto_temp_cleaned_no_repos_no_map() {
    let base = temp_base("upvalfailclean");
    let root_name = "advvalclean";
    let src = make_source(&base, root_name, b"data-data-data");
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let prefix = format!("uploadit-{root_name}-");
    assert!(temp_workdirs_with_prefix(&prefix).is_empty());
    let mut provider = FakeProvider::new(base.join("github"));
    provider.validate_error = Some("token boom".into());
    let opts = upload_opts(src, None, map_dir.clone());
    let err = upload_with(&opts, &provider, no_progress()).err().unwrap();
    assert!(format!("{err:#}").contains("token boom"), "{err:#}");
    assert!(provider.create_calls().is_empty());
    assert_eq!(fs::read_dir(&map_dir).unwrap().count(), 0);
    assert!(
        temp_workdirs_with_prefix(&prefix).is_empty(),
        "auto temp work dir must be removed after failure"
    );
    cleanup(&base);
}

#[test]
fn upload_validate_token_fails_keep_true_keeps_dir_and_mentions_path() {
    let base = temp_base("upvalfailkeep");
    let src = make_source(&base, "advvalkeep", b"data-data-data");
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let mut provider = FakeProvider::new(base.join("github"));
    provider.validate_error = Some("token boom".into());
    let mut opts = upload_opts(src, None, map_dir);
    opts.keep_work_dir = true;
    let err = upload_with(&opts, &provider, no_progress()).err().unwrap();
    let kept = kept_path_from_error(&err);
    assert!(kept.is_dir(), "kept dir {} should exist", kept.display());
    assert!(kept.join("0/0.baz").exists(), "chunks kept for inspection");
    let _ = fs::remove_dir_all(&kept);
    cleanup(&base);
}

#[test]
fn upload_create_repo_fails_second_auto_temp_cleaned_no_map() {
    let base = temp_base("upsecondclean");
    let root_name = "advsecondclean";
    // 25 bytes, chunk=10, cpr=2 => 3 chunks, 2 repos.
    let src = make_source(&base, root_name, &b"X".repeat(25));
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let prefix = format!("uploadit-{root_name}-");
    let mut provider = FakeProvider::new(base.join("github"));
    fs::create_dir_all(&provider.base).unwrap();
    provider.fail_create_on_call = Some(2);
    let opts = upload_opts(src, None, map_dir.clone());
    let err = upload_with(&opts, &provider, no_progress()).err().unwrap();
    assert!(format!("{err:#}").contains("repo creation boom"), "{err:#}");
    assert_eq!(provider.create_calls().len(), 2);
    // First repo really was created/pushed before the failure...
    assert!(base
        .join("github")
        .join(format!("{root_name}_0.git"))
        .exists());
    // ...but no manifest is written and the temp work dir is gone.
    assert_eq!(fs::read_dir(&map_dir).unwrap().count(), 0);
    assert!(temp_workdirs_with_prefix(&prefix).is_empty());
    cleanup(&base);
}

#[test]
fn upload_create_repo_fails_second_keep_true_keeps_chunks() {
    let base = temp_base("upsecondkeep");
    let src = make_source(&base, "advsecondkeep", &b"X".repeat(25));
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let mut provider = FakeProvider::new(base.join("github"));
    provider.fail_create_on_call = Some(2);
    let mut opts = upload_opts(src, None, map_dir);
    opts.keep_work_dir = true;
    let err = upload_with(&opts, &provider, no_progress()).err().unwrap();
    let kept = kept_path_from_error(&err);
    assert!(kept.join("0/0.baz").exists());
    assert!(kept.join("1/2.baz").exists(), "group 1 chunks kept too");
    let _ = fs::remove_dir_all(&kept);
    cleanup(&base);
}

#[test]
fn upload_create_repo_fails_second_supplied_raw_contents_remain() {
    let base = temp_base("upsecondsupplied");
    let src = make_source(&base, "root", &b"X".repeat(25));
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let raw = base.join("raw");
    fs::create_dir_all(&raw).unwrap();
    let mut provider = FakeProvider::new(base.join("github"));
    provider.fail_create_on_call = Some(2);
    let opts = upload_opts(src, Some(raw.clone()), map_dir.clone());
    assert!(upload_with(&opts, &provider, no_progress()).is_err());
    // Supplied dir: cleanup-on-failure does not apply; contents remain.
    assert!(raw.join("0/0.baz").exists());
    assert!(raw.join("1/2.baz").exists());
    assert_eq!(fs::read_dir(&map_dir).unwrap().count(), 0);
    cleanup(&base);
}

#[test]
fn upload_chunk_size_zero_auto_temp_cleaned() {
    let base = temp_base("upchunkzero");
    let root_name = "advchunkzero";
    let src = make_source(&base, root_name, b"some data here");
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let prefix = format!("uploadit-{root_name}-");
    let provider = FakeProvider::new(base.join("github"));
    let mut opts = upload_opts(src, None, map_dir);
    opts.chunk_size = 0;
    let err = upload_with(&opts, &provider, no_progress()).err().unwrap();
    assert!(format!("{err:#}").contains("chunk_size"), "{err:#}");
    assert!(provider.create_calls().is_empty());
    assert!(temp_workdirs_with_prefix(&prefix).is_empty());
    cleanup(&base);
}

#[test]
fn upload_zero_chunks_per_repo_errors() {
    let base = temp_base("upcprzero");
    let src = make_source(&base, "root", b"some data here");
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let provider = FakeProvider::new(base.join("github"));
    let mut opts = upload_opts(src, None, map_dir);
    opts.chunks_per_repo = 0;
    let err = upload_with(&opts, &provider, no_progress()).err().unwrap();
    assert!(format!("{err:#}").contains("chunks_per_repo"), "{err:#}");
    assert!(provider.create_calls().is_empty());
    cleanup(&base);
}

#[test]
fn upload_map_path_is_directory_errors_and_auto_temp_cleaned() {
    let base = temp_base("upmapisdir");
    let root_name = "advmapdir";
    let src = make_source(&base, root_name, b"0123456789ABCDEF");
    let map_dir = base.join("maps");
    fs::create_dir_all(map_dir.join(format!("{root_name}.map"))).unwrap();
    let prefix = format!("uploadit-{root_name}-");
    let provider = FakeProvider::new(base.join("github"));
    let opts = upload_opts(src, None, map_dir);
    let err = upload_with(&opts, &provider, no_progress()).err().unwrap();
    assert!(
        format!("{err:#}").contains("failed to write map file"),
        "{err:#}"
    );
    assert_eq!(provider.create_calls().len(), 1, "repos pushed before save");
    assert!(temp_workdirs_with_prefix(&prefix).is_empty());
    cleanup(&base);
}

#[test]
fn upload_provider_receives_token_private_flag_and_sanitized_names() {
    let base = temp_base("uprecording");
    // Root folder name with a space exercises repo_name sanitisation.
    let src = make_source(&base, "my root", &b"X".repeat(25));
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let raw = base.join("raw");
    fs::create_dir_all(&raw).unwrap();
    let provider = FakeProvider::new(base.join("github"));
    fs::create_dir_all(&provider.base).unwrap();
    let mut opts = upload_opts(src, Some(raw.clone()), map_dir);
    opts.token = "secret-token-adv".into();
    opts.private_repos = true;
    let outcome = upload_with(&opts, &provider, no_progress()).unwrap();
    assert_eq!(provider.validate_count(), 1);
    let calls = provider.create_calls();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|(t, _, _)| t == "secret-token-adv"));
    assert!(calls.iter().all(|(_, _, p)| *p), "private flag propagated");
    let names: Vec<&str> = calls.iter().map(|(_, n, _)| n.as_str()).collect();
    assert_eq!(names, vec!["my-root_0", "my-root_1"]);
    // Supplied raw dir emptied on success but left in place.
    assert!(outcome.work_dir_cleaned);
    assert!(raw.is_dir());
    assert_eq!(fs::read_dir(&raw).unwrap().count(), 0);
    cleanup(&base);
}

#[test]
fn upload_token_not_written_into_local_git_config() {
    let base = temp_base("uptokenconfig");
    let src = make_source(&base, "root", b"0123456789ABCDEF");
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let provider = FakeProvider::new(base.join("github"));
    fs::create_dir_all(&provider.base).unwrap();
    let mut opts = upload_opts(src, None, map_dir);
    opts.token = "super-secret-token-adv".into();
    opts.keep_work_dir = true;
    let outcome = upload_with(&opts, &provider, no_progress()).unwrap();
    let config = fs::read_to_string(outcome.work_dir.join("0/.git/config")).unwrap();
    assert!(
        !config.contains("super-secret-token-adv"),
        "token leaked into .git/config:\n{config}"
    );
    let _ = fs::remove_dir_all(&outcome.work_dir);
    cleanup(&base);
}

// ---- Progress callbacks ----

#[test]
fn upload_progress_stages_ordered_with_sane_totals() {
    let base = temp_base("upprogress");
    let src = base.join("progroot");
    write_tree(
        &src,
        &[("a.bin", &b"A".repeat(15)), ("b.bin", &b"B".repeat(10))],
    )
    .unwrap();
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let provider = FakeProvider::new(base.join("github"));
    fs::create_dir_all(&provider.base).unwrap();
    let opts = upload_opts(src, None, map_dir);
    let (collected, progress) = collecting_progress();
    let outcome = upload_with(&opts, &provider, &progress).unwrap();
    let stages = stages_of(&collected);
    let names: Vec<&str> = stages.iter().map(|p| p.stage.as_str()).collect();
    let pos = |s: &str| names.iter().position(|n| *n == s).unwrap();
    assert_eq!(names.first(), Some(&"workdir"), "auto temp announced first");
    assert!(pos("scan") < pos("merge"));
    assert!(pos("merge") < pos("validate"));
    assert!(pos("validate") < pos("repo"));
    assert!(pos("repo") < pos("push"));
    assert!(pos("push") < pos("done"));
    assert_eq!(names.last(), Some(&"cleanup"));
    // 25 bytes => 3 chunks => 2 repos.
    let merge = stages.iter().find(|p| p.stage == "merge").unwrap();
    assert_eq!((merge.current, merge.total), (3, 3));
    let scan = stages.iter().find(|p| p.stage == "scan").unwrap();
    assert_eq!(scan.total, 2, "two files scanned");
    let repos: Vec<&Progress> = stages.iter().filter(|p| p.stage == "repo").collect();
    assert_eq!(repos.len(), 2);
    assert!(repos.iter().all(|p| p.total == 2));
    assert!(repos[0].message.contains("progroot_0"));
    let pushed: Vec<&Progress> = stages
        .iter()
        .filter(|p| p.stage == "push" && p.message.starts_with("pushed"))
        .collect();
    assert_eq!(pushed.len(), 2);
    assert_eq!(pushed[1].current, 2);
    let done = stages.iter().find(|p| p.stage == "done").unwrap();
    assert!(done.message.contains("map written to"));
    assert!(stages[0]
        .message
        .contains(&*outcome.work_dir.to_string_lossy()));
    cleanup(&base);
}

#[test]
fn upload_progress_keep_message_does_not_miscount_chunks_as_repos() {
    let base = temp_base("upkeepmsg");
    // 25 bytes => 3 chunks => 2 repos. The keep message must not claim
    // the repo count (2) is the chunk-file count.
    let src = make_source(&base, "root", &b"X".repeat(25));
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let provider = FakeProvider::new(base.join("github"));
    fs::create_dir_all(&provider.base).unwrap();
    let mut opts = upload_opts(src, None, map_dir);
    opts.keep_work_dir = true;
    let (collected, progress) = collecting_progress();
    let outcome = upload_with(&opts, &provider, &progress).unwrap();
    let stages = stages_of(&collected);
    let cleanup_stage = stages.iter().find(|p| p.stage == "cleanup").unwrap();
    assert!(
        cleanup_stage.message.contains("keeping work directory"),
        "{}",
        cleanup_stage.message
    );
    assert!(cleanup_stage
        .message
        .contains(&*outcome.work_dir.to_string_lossy()));
    assert!(
        !cleanup_stage.message.contains("(2 chunk file(s) inside)"),
        "chunk count must not be the repo count: {}",
        cleanup_stage.message
    );
    // Either the true chunk count (3) or repo-group wording is fine.
    assert!(
        cleanup_stage.message.contains("(3 chunk file(s) inside)")
            || cleanup_stage.message.contains("repo group"),
        "{}",
        cleanup_stage.message
    );
    let _ = fs::remove_dir_all(&outcome.work_dir);
    cleanup(&base);
}

#[test]
fn upload_empty_folder_progress_has_no_validate_or_repo_stages() {
    let base = temp_base("upemptyprog");
    let src = base.join("emptyroot");
    fs::create_dir_all(&src).unwrap();
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let mut provider = FakeProvider::new(base.join("github"));
    // Even a provider whose token would fail is never consulted: with no
    // chunks there is nothing to validate or create.
    provider.validate_error = Some("token boom".into());
    let opts = upload_opts(src, None, map_dir);
    let (collected, progress) = collecting_progress();
    let outcome = upload_with(&opts, &provider, &progress).unwrap();
    assert!(outcome.repos.is_empty());
    assert_eq!(provider.validate_count(), 0);
    let stages = stages_of(&collected);
    let names: Vec<&str> = stages.iter().map(|p| p.stage.as_str()).collect();
    assert!(!names.contains(&"validate"));
    assert!(!names.contains(&"repo"));
    assert!(!names.contains(&"push"));
    assert!(names.contains(&"scan"));
    assert!(names.contains(&"merge"));
    assert_eq!(names.last(), Some(&"cleanup"));
    cleanup(&base);
}

// ---- Download validation ----

fn setup_uploaded(tag: &str) -> (PathBuf, PathBuf) {
    let base = temp_base(tag);
    let src = make_source(&base, "root", b"0123456789ABCDEF");
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let provider = FakeProvider::new(base.join("github"));
    fs::create_dir_all(&provider.base).unwrap();
    let opts = upload_opts(src, None, map_dir);
    let outcome = upload_with(&opts, &provider, no_progress()).unwrap();
    (base, outcome.map_path)
}

#[test]
fn download_map_missing_errors_and_destination_untouched() {
    let base = temp_base("dlmapmissing");
    let dest = base.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let err = download(&base.join("nope.map"), &dest, None, false, no_progress())
        .err()
        .unwrap();
    assert!(format!("{err:#}").contains("does not exist"), "{err:#}");
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
    cleanup(&base);
}

#[test]
fn download_map_is_directory_errors() {
    let base = temp_base("dlmapdir");
    let dest = base.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let map_dir_path = base.join("a-dir");
    fs::create_dir_all(&map_dir_path).unwrap();
    assert!(download(&map_dir_path, &dest, None, false, no_progress()).is_err());
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
    cleanup(&base);
}

#[test]
fn download_destination_is_file_errors() {
    let (base, map_path) = setup_uploaded("dldestfile");
    let dest_file = base.join("destfile");
    fs::write(&dest_file, b"x").unwrap();
    let err = download(&map_path, &dest_file, None, false, no_progress())
        .err()
        .unwrap();
    assert!(format!("{err:#}").contains("not a directory"), "{err:#}");
    cleanup(&base);
}

#[test]
fn download_destination_nonexistent_errors_and_not_created() {
    let (base, map_path) = setup_uploaded("dldestmissing");
    let dest = base.join("no-dest");
    assert!(download(&map_path, &dest, None, false, no_progress()).is_err());
    assert!(!dest.exists());
    cleanup(&base);
}

#[test]
fn download_destination_nonempty_errors_contents_untouched() {
    let (base, map_path) = setup_uploaded("dldestnonempty");
    let dest = base.join("dest");
    fs::create_dir_all(&dest).unwrap();
    fs::write(dest.join("sentinel.txt"), b"keep me").unwrap();
    let err = download(&map_path, &dest, None, false, no_progress())
        .err()
        .unwrap();
    assert!(format!("{err:#}").contains("must be empty"), "{err:#}");
    assert_eq!(fs::read(dest.join("sentinel.txt")).unwrap(), b"keep me");
    assert!(!dest.join("download_path").exists());
    assert!(!dest.join("recreation").exists());
    cleanup(&base);
}

#[test]
fn download_destination_with_only_empty_subdir_is_still_nonempty() {
    let (base, map_path) = setup_uploaded("dldestsubdir");
    let dest = base.join("dest");
    fs::create_dir_all(dest.join("subdir")).unwrap();
    assert!(download(&map_path, &dest, None, false, no_progress()).is_err());
    assert!(dest.join("subdir").is_dir());
    assert!(!dest.join("download_path").exists());
    cleanup(&base);
}

#[test]
fn download_malformed_map_leaves_destination_empty() {
    let base = temp_base("dlbadmap");
    let map_path = base.join("bad.map");
    fs::write(&map_path, b"this is not json").unwrap();
    let dest = base.join("dest");
    fs::create_dir_all(&dest).unwrap();
    assert!(download(&map_path, &dest, None, false, no_progress()).is_err());
    assert_eq!(
        fs::read_dir(&dest).unwrap().count(),
        0,
        "no download_path/recreation dirs should be created for a bad map"
    );
    cleanup(&base);
}

#[test]
fn download_keep_clone_dir_true_keeps_clones() {
    let (base, map_path) = setup_uploaded("dlkeepclone");
    let dest = base.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let dl = download(&map_path, &dest, None, true, no_progress()).unwrap();
    assert!(!dl.clones_cleaned);
    assert!(dest.join("download_path/root_0/0.baz").exists());
    assert!(dest.join("download_path/root_0/1.baz").exists());
    let m = load_manifest(&map_path).unwrap();
    assert_eq!(m.files.len(), 1);
    assert_eq!(
        fs::read(dl.recreation_path.join("root/a.bin")).unwrap(),
        b"0123456789ABCDEF"
    );
    cleanup(&base);
}

#[test]
fn download_clone_failure_errors() {
    let base = temp_base("dlclonefail");
    let mut m = Manifest::new("root".into());
    m.chunk_size = 10;
    m.chunks_per_repo = 2;
    m.files = vec![entry("root/a", 0, 3, None)];
    m.repos = vec!["/no/such/adv-repo.git".into()];
    let map_path = base.join("root.map");
    m.save(&map_path).unwrap();
    let dest = base.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let err = download(&map_path, &dest, None, false, no_progress())
        .err()
        .unwrap();
    assert!(format!("{err:#}").contains("clone"), "{err:#}");
    assert!(!dest.join("recreation/root/a").exists());
    cleanup(&base);
}

#[test]
fn download_progress_stages_ordered() {
    let (base, map_path) = setup_uploaded("dlprogress");
    let dest = base.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let (collected, progress) = collecting_progress();
    let dl = download(&map_path, &dest, None, false, &progress).unwrap();
    let stages = stages_of(&collected);
    let names: Vec<&str> = stages.iter().map(|p| p.stage.as_str()).collect();
    let pos = |s: &str| names.iter().position(|n| *n == s).unwrap();
    assert_eq!(names.first(), Some(&"map"));
    assert!(pos("map") < pos("clone"));
    assert!(pos("clone") < pos("recreate"));
    assert!(pos("recreate") < pos("done"));
    assert_eq!(names.last(), Some(&"done"));
    let clone = stages.iter().find(|p| p.stage == "clone").unwrap();
    assert_eq!(clone.total, 1);
    let recreate_stage = stages.iter().find(|p| p.stage == "recreate").unwrap();
    assert_eq!(recreate_stage.total, dl.file_count as u64);
    assert!(dl.clones_cleaned);
    cleanup(&base);
}

// ---- git_ops local behaviour ----

fn git_ok(dir: &Path, args: &[&str]) {
    let st = Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(st.success(), "git {args:?} failed in {}", dir.display());
}

fn git_output(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[test]
fn git_commit_all_on_non_repo_dir_errors() {
    let base = temp_base("gitcommitnonrepo");
    let dir = base.join("plain");
    fs::create_dir_all(&dir).unwrap();
    assert!(git_ops::commit_all(&dir, "x").is_err());
    cleanup(&base);
}

#[test]
fn git_commit_all_on_initialized_empty_repo_errors() {
    let base = temp_base("gitcommitempty");
    let dir = base.join("work");
    fs::create_dir_all(&dir).unwrap();
    git_ok(&dir, &["init", "-q"]);
    git_ok(&dir, &["config", "user.name", "adv"]);
    git_ok(&dir, &["config", "user.email", "adv@example.com"]);
    let err = git_ops::commit_all(&dir, "nothing here").unwrap_err();
    assert!(format!("{err:#}").contains("commit"), "{err:#}");
    cleanup(&base);
}

#[test]
fn git_clone_nonexistent_local_path_errors() {
    let base = temp_base("gitclonenone");
    let parent = base.join("clones");
    fs::create_dir_all(&parent).unwrap();
    let err = git_ops::clone_repo("/no/such/adv-repo.git", &parent, None).unwrap_err();
    assert!(format!("{err:#}").contains("clone"), "{err:#}");
    cleanup(&base);
}

#[test]
fn git_clone_missing_parent_errors() {
    let base = temp_base("gitclonemissparent");
    assert!(git_ops::clone_repo("/some/repo.git", &base.join("no-parent"), None).is_err());
    cleanup(&base);
}

#[test]
fn git_clone_local_with_token_argument_succeeds() {
    // Token is only used for http(s) remotes; a local clone with a token
    // supplied must still work (and must not need the network).
    let base = temp_base("gitclonetoken");
    let bare = base.join("r.git");
    let st = Command::new("git")
        .args(["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()])
        .status()
        .unwrap();
    assert!(st.success());
    let parent = base.join("clones");
    fs::create_dir_all(&parent).unwrap();
    git_ops::clone_repo(bare.to_str().unwrap(), &parent, Some("tok-adv")).unwrap();
    assert!(parent.join("r").is_dir());
    cleanup(&base);
}

#[test]
fn git_push_without_remote_errors() {
    let base = temp_base("gitpushnoremote");
    let dir = base.join("work");
    fs::create_dir_all(&dir).unwrap();
    git_ok(&dir, &["init", "-q"]);
    git_ok(&dir, &["config", "user.name", "adv"]);
    git_ok(&dir, &["config", "user.email", "adv@example.com"]);
    fs::write(dir.join("f.txt"), b"data").unwrap();
    git_ops::commit_all(&dir, "x").unwrap();
    let err = git_ops::push(&dir, None).unwrap_err();
    assert!(format!("{err:#}").contains("remote"), "{err:#}");
    cleanup(&base);
}

#[test]
fn git_push_in_non_repo_dir_errors() {
    let base = temp_base("gitpushnonrepo");
    let dir = base.join("plain");
    fs::create_dir_all(&dir).unwrap();
    assert!(git_ops::push(&dir, None).is_err());
    cleanup(&base);
}

#[test]
fn git_init_repo_writes_gitattributes_autocrlf_and_remote() {
    let base = temp_base("gitinitdetails");
    let work = base.join("work dir");
    fs::create_dir_all(&work).unwrap();
    let remote = base.join("remote.git");
    git_ops::init_repo(&work, remote.to_str().unwrap()).unwrap();
    assert_eq!(
        fs::read_to_string(work.join(".gitattributes")).unwrap(),
        "*.baz binary\n"
    );
    assert_eq!(
        git_output(&work, &["config", "--get", "core.autocrlf"]).trim(),
        "false"
    );
    assert_eq!(
        git_output(&work, &["remote", "get-url", "origin"]).trim(),
        remote.to_str().unwrap()
    );
    cleanup(&base);
}

#[test]
fn git_init_repo_twice_second_errors() {
    let base = temp_base("gitinitttwice");
    let work = base.join("work");
    fs::create_dir_all(&work).unwrap();
    git_ops::init_repo(&work, "/tmp/adv-remote-a.git").unwrap();
    let err = git_ops::init_repo(&work, "/tmp/adv-remote-b.git").unwrap_err();
    assert!(
        format!("{err:#}").contains("origin") || format!("{err:#}").contains("remote"),
        "{err:#}"
    );
    cleanup(&base);
}

#[test]
fn git_init_repo_nonexistent_dir_errors() {
    let base = temp_base("gitinitmissing");
    assert!(git_ops::init_repo(&base.join("no-dir"), "/tmp/x.git").is_err());
    cleanup(&base);
}

#[test]
fn git_commit_all_dash_and_space_filenames() {
    let base = temp_base("gitcommitweird");
    let work = base.join("work");
    fs::create_dir_all(&work).unwrap();
    git_ops::init_repo(&work, base.join("r.git").to_str().unwrap()).unwrap();
    fs::write(work.join("-dash.txt"), b"dash").unwrap();
    fs::write(work.join("a b.txt"), b"space").unwrap();
    fs::create_dir_all(work.join("-dashdir")).unwrap();
    fs::write(work.join("-dashdir/f.bin"), b"bin").unwrap();
    git_ops::commit_all(&work, "weird names").unwrap();
    assert_eq!(git_output(&work, &["status", "--porcelain"]).trim(), "");
    cleanup(&base);
}

// ---- space ----

#[test]
fn format_bytes_boundary_table() {
    let cases: Vec<(u64, &str)> = vec![
        (0, "0 B"),
        (1, "1 B"),
        (42, "42 B"),
        (999, "999 B"),
        (1000, "1.0 KB"),
        (1023, "1.0 KB"),
        (1500, "1.5 KB"),
        (999_949, "999.9 KB"),
        (1_000_000, "1.0 MB"),
        (12_500_000, "12.5 MB"),
        (50_000_000, "50.0 MB"),
        (1_000_000_000, "1.0 GB"),
        (2_500_000_000, "2.5 GB"),
        (1_000_000_000_000, "1.0 TB"),
        (1_000_000_000_000_000, "1.0 PB"),
    ];
    for (n, expected) in cases {
        assert_eq!(format_bytes(n), expected, "format_bytes({n})");
    }
}

#[test]
fn format_bytes_huge_values_do_not_panic_and_stay_in_pb() {
    for n in [u64::MAX, u64::MAX / 2, 9_999_999_999_999_999] {
        let s = format_bytes(n);
        assert!(s.ends_with(" PB"), "format_bytes({n}) = {s}");
        assert!(!s.contains("inf"), "{s}");
        assert!(!s.contains("NaN"), "{s}");
    }
}

#[test]
fn require_free_space_nonexistent_nested_path_passes_for_one_byte() {
    let base = temp_base("spaceNested");
    let nested = base.join("no/such/deep/path");
    let free = require_free_space(&nested, 1, "test").unwrap();
    assert!(free >= 1);
    assert!(free_space_at(&nested).unwrap() >= 1);
    cleanup(&base);
}

#[test]
fn require_free_space_file_path_passes_for_one_byte() {
    let base = temp_base("spacefile");
    let f = base.join("afile");
    fs::write(&f, b"x").unwrap();
    assert!(require_free_space(&f, 1, "test").is_ok());
    cleanup(&base);
}

#[test]
fn require_free_space_huge_needed_errors_with_clear_message() {
    let base = temp_base("spacehuge");
    let err = require_free_space(&base, u64::MAX, "Download").unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("Download needs at least"), "{text}");
    assert!(text.contains("free space"), "{text}");
    cleanup(&base);
}

#[test]
fn require_free_space_zero_needed_passes_everywhere() {
    for p in [
        Path::new("/"),
        Path::new("."),
        Path::new(""),
        Path::new("/no/such/adv/path"),
    ] {
        assert!(require_free_space(p, 0, "test").is_ok(), "{p:?}");
    }
}

// ---- github::repo_name sanitisation ----

#[test]
fn repo_name_sanitization_table() {
    let cases: Vec<(&str, u64, &str)> = vec![
        ("", 0, "uploadit_0"),
        ("!!!", 5, "uploadit_5"),
        ("my photos", 0, "my-photos_0"),
        ("a/b:c\\d*e?f", 12, "a-b-c-d-e-f_12"),
        ("-leading-", 4, "leading_4"),
        (".leading.", 4, "leading_4"),
        ("_under_", 4, "_under__4"),
        ("café☃", 1, "caf_1"),
        ("a..b", 1, "a..b_1"),
        ("CON", 1, "CON_1"),
        (
            "name with  double  spaces",
            3,
            "name-with--double--spaces_3",
        ),
        ("a|b<c>d\"e", 2, "a-b-c-d-e_2"),
        ("trailing-dot.", 9, "trailing-dot_9"),
    ];
    for (root, group, expected) in cases {
        assert_eq!(
            repo_name(root, group),
            expected,
            "repo_name({root:?},{group})"
        );
    }
}

#[test]
fn repo_name_emoji_and_dots_only_fall_back() {
    assert_eq!(repo_name("🐱🐶🐭", 2), "uploadit_2");
    assert_eq!(repo_name("...", 3), "uploadit_3");
    assert_eq!(repo_name("-_-", 7), "__7");
    assert_eq!(repo_name("☃☃☃", 0), "uploadit_0");
}

#[test]
fn repo_name_very_long_and_huge_group_capped_at_100() {
    let long = repo_name(&"x".repeat(300), 1);
    assert_eq!(long.chars().count(), 100);
    assert!(long.ends_with("_1"));
    let huge_group = repo_name(&"x".repeat(300), u64::MAX);
    assert_eq!(huge_group.chars().count(), 100);
    assert!(huge_group.ends_with("_18446744073709551615"));
    assert_eq!(
        huge_group,
        format!("{}_18446744073709551615", "x".repeat(79))
    );
    // Exactly-100-char input with group 0 truncates base to 98.
    let exact = repo_name(&"a".repeat(100), 0);
    assert_eq!(exact, format!("{}_0", "a".repeat(98)));
    // Emoji-heavy long input sanitises to ASCII first (no char-boundary panic).
    let emoji = repo_name(&"🐱".repeat(200), 3);
    assert_eq!(emoji, "uploadit_3");
}

#[test]
fn repo_name_output_is_always_legal_for_assorted_inputs() {
    let inputs: Vec<String> = vec![
        "".into(),
        "x".into(),
        "🐱🐶".repeat(40),
        "a/b\\c:d".into(),
        "-._-".repeat(60),
        "Ünïcödé ☃".repeat(20),
        "a".repeat(1000),
        "..".repeat(100),
        "sp ace/\ttab".into(),
    ];
    for root in &inputs {
        for group in [0u64, 9, 10, 99, 123_456] {
            let name = repo_name(root, group);
            assert!(name.chars().count() <= 100, "{name:?}");
            assert!(
                name.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
                "illegal char in {name:?} (root={root:?})"
            );
            assert!(!name.starts_with('.') && !name.starts_with('-'), "{name:?}");
            assert!(name.ends_with(&group.to_string()), "{name:?}");
            assert!(!name.is_empty());
        }
    }
}

// ---- manifest::repo_dir_name / chunk_path ----

#[test]
fn repo_dir_name_trailing_slashes_stripped() {
    for (url, expected) in [
        ("https://github.com/u/root_0.git/", "root_0"),
        ("https://github.com/u/root_0/", "root_0"),
        ("https://github.com/u/root_0///", "root_0"),
        ("/tmp/gh/root_0.git//", "root_0"),
        ("root_0.git/", "root_0"),
        ("https://github.com/u/root_0.git", "root_0"),
        ("https://github.com/u/root_0", "root_0"),
        // git itself keeps an upper-case .GIT suffix when cloning.
        ("https://github.com/u/root_0.GIT/", "root_0.GIT"),
        ("root_0.git.git", "root_0.git"),
    ] {
        assert_eq!(Manifest::repo_dir_name(url), expected, "{url}");
    }
}

#[test]
fn chunk_path_group_boundaries_and_beyond_repos() {
    let mut m = Manifest::new("root".into());
    m.chunk_size = 10;
    m.chunks_per_repo = 2;
    m.repos = vec![
        "https://github.com/u/root_0".into(),
        "https://github.com/u/root_1".into(),
    ];
    let dl = Path::new("/dl");
    assert_eq!(m.chunk_path(dl, 0).unwrap(), Path::new("/dl/root_0/0.baz"));
    assert_eq!(m.chunk_path(dl, 1).unwrap(), Path::new("/dl/root_0/1.baz"));
    assert_eq!(m.chunk_path(dl, 2).unwrap(), Path::new("/dl/root_1/2.baz"));
    assert_eq!(m.chunk_path(dl, 3).unwrap(), Path::new("/dl/root_1/3.baz"));
    let err = m.chunk_path(dl, 4).unwrap_err();
    assert!(
        format!("{err:#}").contains("no repo for chunk 4"),
        "{err:#}"
    );
    let err = m.chunk_path(dl, 10_000).unwrap_err();
    assert!(
        format!("{err:#}").contains("no repo for chunk 10000"),
        "{err:#}"
    );
}

#[test]
fn chunk_path_rejects_empty_dot_and_dotdot_repo_names() {
    // Note: "https://github.com/u/" legitimately yields basename "u"
    // after trailing-slash stripping (git clones it into "u"), so it is
    // not in this reject list.
    for url in [
        "",
        "https://github.com/u/.",
        "https://github.com/u/..",
        ".",
        "..",
        "/",
        "https://github.com/u/.git",
        "https://github.com/u/.git/",
    ] {
        let mut m = Manifest::new("root".into());
        m.chunk_size = 10;
        m.chunks_per_repo = 2;
        m.repos = vec![url.to_string()];
        assert!(
            m.chunk_path(Path::new("/dl"), 0).is_err(),
            "repo {url:?} must not yield a chunk path"
        );
    }
}

#[test]
fn chunk_path_windows_backslash_repo_stays_inside() {
    let mut m = Manifest::new("root".into());
    m.chunk_size = 10;
    m.chunks_per_repo = 2;
    m.repos = vec![r"C:\gh\root_0.git".to_string()];
    assert_eq!(Manifest::repo_dir_name(&m.repos[0]), "root_0");
    assert_eq!(
        m.chunk_path(Path::new("/dl"), 0).unwrap(),
        Path::new("/dl/root_0/0.baz")
    );
    // Mixed separators + trailing slash.
    m.repos = vec!["https://github.com/u\\root_1.git/".to_string()];
    assert_eq!(
        m.chunk_path(Path::new("/dl"), 2)
            .unwrap_or_else(|_| m.chunk_path(Path::new("/dl"), 0).unwrap()),
        Path::new("/dl/root_1/0.baz")
    );
}

#[test]
fn chunk_path_contained_or_errors_for_weird_repos() {
    let weird = [
        "../root_0",
        "../../root_0",
        "/etc/root_0",
        r"C:\root_0",
        "root_0/../../root_1",
        "https://x/../../root_2.git",
        "..",
        ".",
        "",
        "https://github.com/u/root_0/",
    ];
    for url in weird {
        let mut m = Manifest::new("root".into());
        m.chunk_size = 10;
        m.chunks_per_repo = 2;
        m.repos = vec![url.to_string()];
        if let Ok(p) = m.chunk_path(Path::new("/dl"), 0) {
            assert!(
                p.starts_with(Path::new("/dl")),
                "repo {url:?} escaped download dir: {p:?}"
            );
            for comp in p.components() {
                assert!(
                    !matches!(comp, Component::ParentDir),
                    "repo {url:?} produced .. in {p:?}"
                );
            }
        }
    }
}

#[test]
fn upload_download_with_trailing_slash_clone_url_roundtrip() {
    // Provider returns clone URLs with a trailing '/'. git clones them
    // into root_N (slashes stripped, .git stripped), so chunk_path must
    // agree -- this is the regression test for repo_dir_name.
    let base = temp_base("trailslashurl");
    let src = make_source(&base, "root", &b"X".repeat(25));
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let mut provider = FakeProvider::new(base.join("github"));
    fs::create_dir_all(&provider.base).unwrap();
    provider.url_suffix = "/".into();
    let opts = upload_opts(src, None, map_dir);
    let outcome = upload_with(&opts, &provider, no_progress()).unwrap();
    let dest = base.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let dl = download(&outcome.map_path, &dest, None, false, no_progress()).unwrap();
    assert_eq!(
        fs::read(dl.recreation_path.join("root/a.bin")).unwrap(),
        b"X".repeat(25)
    );
    cleanup(&base);
}

#[test]
fn upload_download_repo_url_without_git_suffix_roundtrip() {
    let base = temp_base("nogitsuffix");
    let src = make_source(&base, "root", b"0123456789ABCDEF");
    let map_dir = base.join("maps");
    fs::create_dir_all(&map_dir).unwrap();
    let mut provider = FakeProvider::new(base.join("github"));
    fs::create_dir_all(&provider.base).unwrap();
    provider.bare_suffix = String::new();
    let opts = upload_opts(src, None, map_dir);
    let outcome = upload_with(&opts, &provider, no_progress()).unwrap();
    assert!(outcome.repos.iter().all(|r| !r.ends_with(".git")));
    let dest = base.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let dl = download(&outcome.map_path, &dest, None, false, no_progress()).unwrap();
    assert_eq!(
        fs::read(dl.recreation_path.join("root/a.bin")).unwrap(),
        b"0123456789ABCDEF"
    );
    cleanup(&base);
}

#[test]
fn scan_root_folder_with_reserved_or_bad_name_rejected() {
    for (i, root_name) in ["CON", "root.", "root ", "bad<root", "aux"]
        .iter()
        .enumerate()
    {
        let base = temp_base(&format!("rootbadname{i}"));
        let src = base.join(root_name);
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.txt"), b"a").unwrap();
        assert!(
            scan(&src).is_err(),
            "root folder {root_name:?} should reject"
        );
        cleanup(&base);
    }
}

#[test]
fn legacy_repos_with_trailing_slashes_are_resorted() {
    let legacy = r#"[["ubuntu","ubuntu/sub"],[],[],
        [["ubuntu/a.iso",0,123],["ubuntu/sub/b",123,456]],
        "ubuntu",
        ["https://github.com/u/ubuntu_1.git/","https://github.com/u/ubuntu_0.git/"]]"#;
    let m = load_manifest_str(legacy).unwrap();
    assert_eq!(m.repos[0], "https://github.com/u/ubuntu_0.git/");
    assert_eq!(m.repos[1], "https://github.com/u/ubuntu_1.git/");
    assert_eq!(
        m.chunk_path(Path::new("/dl"), 0).unwrap(),
        Path::new("/dl/ubuntu_0/0.baz")
    );
}

#[test]
fn source_containing_dotgit_dir_roundtrips_as_plain_files() {
    assert_roundtrip(
        "dotgitsource",
        &owned(&[
            (".git/config", b"[core]\nbare = false\n".to_vec()),
            (
                ".git/refs/heads/main",
                b"0123456789abcdef0123456789abcdef01234567\n".to_vec(),
            ),
            ("src/main.rs", b"fn main() {}".to_vec()),
        ]),
        10,
        2,
    );
}

#[test]
fn all_byte_values_roundtrip() {
    let data: Vec<u8> = (0u16..=255).map(|b| b as u8).collect();
    let mut repeated = data.clone();
    repeated.extend_from_slice(&data);
    assert_roundtrip("allbytes", &owned(&[("all.bin", repeated)]), 10, 2);
}

#[test]
fn chunk_size_u64_max_roundtrip() {
    assert_roundtrip(
        "csmax",
        &owned(&[("a", b"small".to_vec()), ("b", Vec::new())]),
        u64::MAX,
        2,
    );
}
