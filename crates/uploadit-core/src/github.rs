//! GitHub REST API access (token validation + repo creation), behind a
//! trait so the upload pipeline can be tested end-to-end offline against
//! local bare repos instead of the real GitHub.

use anyhow::{bail, Context, Result};
use serde::Deserialize;

pub trait RepoProvider: Send + Sync {
    /// Returns the username for `token`, or an error if it is invalid.
    fn validate_token(&self, token: &str) -> Result<String>;
    /// Create repo `name` (or reuse the existing empty repo of that name).
    /// Returns the clone URL to store in the manifest and push to.
    fn create_repo(&self, token: &str, name: &str, private: bool) -> Result<String>;
}

/// Real GitHub API implementation. Holds one HTTP client (connection
/// pool) reused across all calls — building a client per repo creation
/// would mean a fresh TLS handshake for every repo in an upload.
pub struct GitHubProvider {
    client: reqwest::blocking::Client,
}

impl GitHubProvider {
    pub fn new() -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .user_agent("uploadit-tauri")
            .build()
            .context("failed to build HTTP client (is networking available?)")?;
        Ok(Self { client })
    }
}

#[derive(Deserialize)]
struct User {
    login: String,
}

#[derive(Deserialize)]
struct Repo {
    html_url: String,
    #[serde(default)]
    size: i64,
}

impl GitHubProvider {
    fn get_user(&self, token: &str) -> Result<User> {
        let resp = self
            .client
            .get("https://api.github.com/user")
            .bearer_auth(token)
            .send()
            .context("GitHub API unreachable while validating token")?;
        let status = resp.status();
        if !status.is_success() {
            bail!("token validation failed (HTTP {status}); check the token and try again");
        }
        resp.json().context("unexpected response validating token")
    }
}

impl RepoProvider for GitHubProvider {
    fn validate_token(&self, token: &str) -> Result<String> {
        if token.trim().is_empty() {
            bail!("token is empty");
        }
        Ok(self.get_user(token)?.login)
    }

    fn create_repo(&self, token: &str, name: &str, private: bool) -> Result<String> {
        let resp = self
            .client
            .post("https://api.github.com/user/repos")
            .bearer_auth(token)
            .json(&serde_json::json!({ "name": name, "private": private }))
            .send()
            .context("GitHub API unreachable while creating repo")?;
        let status = resp.status();
        if status.is_success() {
            let repo: Repo = resp.json().context("unexpected create-repo response")?;
            return Ok(repo.html_url);
        }
        if status.as_u16() == 422 {
            // Name already taken (e.g. a previous upload crashed after
            // creating the repo but before pushing). Reuse it only when it
            // is still empty; otherwise fail fast rather than pushing into
            // a repo that already has history.
            let user = self.get_user(token)?;
            let url = format!("https://api.github.com/repos/{}/{name}", user.login);
            let existing = self
                .client
                .get(&url)
                .bearer_auth(token)
                .send()
                .context("GitHub API unreachable while checking existing repo")?;
            if existing.status().is_success() {
                let repo: Repo = existing.json().context("unexpected repo response")?;
                if repo.size == 0 {
                    return Ok(repo.html_url);
                }
                bail!(
                    "repo {name} already exists and is not empty ({}); \
                     delete it on GitHub, or upload under a different folder name",
                    repo.html_url
                );
            }
        }
        bail!("failed to create repo {name} (HTTP {status})");
    }
}

/// Map a folder name + group index to a legal GitHub repo name:
/// `<sanitised_root>_<group>`. Disallowed characters become `-`.
pub fn repo_name(root_name: &str, group: u64) -> String {
    let mut clean: String = root_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    clean = clean.trim_matches(|c| c == '.' || c == '-').to_string();
    if clean.is_empty() {
        clean = "uploadit".to_string();
    }
    let suffix = format!("_{group}");
    let max_base = 100usize.saturating_sub(suffix.len());
    clean.truncate(max_base);
    format!("{clean}{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_names_are_sanitised() {
        assert_eq!(repo_name("my photos", 0), "my-photos_0");
        assert_eq!(repo_name("a/b:c", 12), "a-b-c_12");
        assert_eq!(repo_name("...", 3), "uploadit_3");
        assert!(repo_name(&"x".repeat(300), 1).chars().count() <= 100);
    }

    #[test]
    fn empty_token_is_rejected_without_network() {
        assert!(GitHubProvider::new().unwrap().validate_token("  ").is_err());
    }
}
