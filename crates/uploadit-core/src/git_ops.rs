//! Git operations via `std::process::Command` with argument arrays —
//! never through a shell, so paths with spaces or metacharacters are safe
//! and failures come back as errors instead of being silently ignored.
//! The token is passed as an `http.extraHeader` config on the command line
//! for the duration of one push/clone only; it is never written into
//! `.git/config` (unlike embedding it in the remote URL).

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::path::Path;
use std::process::Command;

/// `CreateProcess` needs the explicit `.exe` name on Windows (unlike a
/// shell, Rust's `Command` won't run `.cmd`/`.bat` shims either).
fn git_exe() -> &'static str {
    if cfg!(windows) {
        "git.exe"
    } else {
        "git"
    }
}

fn run_git(dir: Option<&Path>, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new(git_exe());
    cmd.args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    let output = cmd
        .output()
        .with_context(|| format!("failed to run git {}", args.first().unwrap_or(&"")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = stderr.trim().to_string();
        let detail = if detail.is_empty() {
            stdout.trim().to_string()
        } else {
            detail
        };
        bail!(
            "git {} failed (exit {:?}): {}",
            args.join(" "),
            output.status.code(),
            detail
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn auth_config(token: Option<&str>) -> Option<String> {
    let token = token.filter(|t| !t.is_empty())?;
    let encoded = STANDARD.encode(format!("x-access-token:{token}"));
    Some(format!("http.extraHeader=Authorization: Basic {encoded}"))
}

/// `git init` + identity + `remote add origin` in a fresh chunk-group dir.
pub fn init_repo(dir: &Path, remote_url: &str) -> Result<()> {
    run_git(Some(dir), &["init", "-q"])?;
    run_git(Some(dir), &["config", "user.name", "uploadit"])?;
    run_git(
        Some(dir),
        &["config", "user.email", "noreply@uploadit.local"],
    )?;
    // Chunk files are binary data. Git for Windows defaults to
    // core.autocrlf=true, which would rewrite line endings inside chunks
    // that happen to look like text and silently corrupt the archive.
    // Disable it locally in this repo (clone does the same, see below).
    run_git(Some(dir), &["config", "core.autocrlf", "false"])?;
    std::fs::write(dir.join(".gitattributes"), "*.baz binary\n")
        .context("failed to write .gitattributes")?;
    run_git(Some(dir), &["remote", "add", "origin", remote_url])?;
    Ok(())
}

pub fn commit_all(dir: &Path, message: &str) -> Result<()> {
    run_git(Some(dir), &["add", "-A"])?;
    run_git(Some(dir), &["commit", "-q", "-m", message])?;
    Ok(())
}

/// Rename the initial branch to `main` and push. One attempt, clear error —
/// no infinite retry loop.
pub fn push(dir: &Path, token: Option<&str>) -> Result<()> {
    run_git(Some(dir), &["branch", "-M", "main"])?;
    // Local paths (used by tests / local remotes) need no auth header.
    let remote = run_git(Some(dir), &["remote", "get-url", "origin"])?;
    let auth = if remote.trim_start().starts_with("http") {
        auth_config(token)
    } else {
        None
    };
    let mut args: Vec<String> = Vec::new();
    if let Some(cfg) = &auth {
        args.push("-c".into());
        args.push(cfg.clone());
    }
    args.extend(["push", "-u", "origin", "main"].map(str::to_string));
    let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    run_git(Some(dir), &refs)?;
    Ok(())
}

/// Clone `url` into `parent` (the repo dir name is derived by git).
/// `token` is only needed for private repos.
pub fn clone_repo(url: &str, parent: &Path, token: Option<&str>) -> Result<()> {
    let auth = if url.starts_with("http") {
        auth_config(token)
    } else {
        None
    };
    let mut args: Vec<String> = Vec::new();
    // Never let autocrlf rewrite chunk bytes on checkout (Windows default).
    args.push("-c".into());
    args.push("core.autocrlf=false".into());
    if let Some(cfg) = &auth {
        args.push("-c".into());
        args.push(cfg.clone());
    }
    args.push("clone".into());
    args.push(url.to_string());
    let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    run_git(Some(parent), &refs).with_context(|| format!("failed to clone {url}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn unique_temp(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("uploadit-git-test-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn init_commit_push_clone_local_roundtrip() {
        // Real git, local bare remote: no network, no token.
        let base = unique_temp("rt");
        let bare = base.join("remote.git");
        let work = base.join("work dir with spaces");
        fs::create_dir_all(&work).unwrap();
        run_git(
            Some(&base),
            &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()],
        )
        .unwrap();

        fs::write(work.join("0.baz"), b"chunk-bytes").unwrap();
        init_repo(&work, bare.to_str().unwrap()).unwrap();
        // autocrlf must be off locally so Windows can't corrupt chunks.
        let crlf = run_git(Some(&work), &["config", "--get", "core.autocrlf"]).unwrap();
        assert_eq!(crlf.trim(), "false");
        commit_all(&work, "upload").unwrap();
        push(&work, None).unwrap();

        let clone_parent = base.join("clones");
        fs::create_dir_all(&clone_parent).unwrap();
        clone_repo(bare.to_str().unwrap(), &clone_parent, None).unwrap();
        let cloned = fs::read(clone_parent.join("remote/0.baz")).unwrap();
        assert_eq!(cloned, b"chunk-bytes");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn missing_dir_is_an_error_not_silent() {
        let nowhere = Path::new("/no/such/uploadit/dir");
        assert!(commit_all(nowhere, "x").is_err());
    }
}
