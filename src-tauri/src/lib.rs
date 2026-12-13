//! Tauri shell: thin command wrappers around `uploadit-core`.
//! All real logic (scan/merge/upload/download/recreate) lives in the core
//! crate and is tested there; this file only moves data across the
//! frontend/backend boundary and forwards progress events.

use std::path::PathBuf;
use tauri::{AppHandle, Emitter};
use uploadit_core::download::download;
use uploadit_core::github::{GitHubProvider, RepoProvider};
use uploadit_core::upload::{upload, UploadOptions};
use uploadit_core::Progress;

fn emit_progress(app: &AppHandle, p: Progress) {
    let _ = app.emit("progress", p);
}

#[tauri::command]
async fn validate_token(token: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let provider = GitHubProvider::new().map_err(|e| format!("{e:#}"))?;
        provider
            .validate_token(&token)
            .map_err(|e| format!("{e:#}"))
    })
    .await
    .map_err(|e| format!("internal error: {e}"))?
}

#[derive(serde::Serialize)]
struct UploadResult {
    map_path: String,
    root_name: String,
    repos: Vec<String>,
    file_count: usize,
    total_bytes: u64,
    work_dir: String,
    work_dir_cleaned: bool,
}

#[tauri::command]
async fn start_upload(
    app: AppHandle,
    source_path: String,
    raw_path: Option<String>,
    map_dir: String,
    token: String,
    private_repos: bool,
    keep_work_dir: bool,
) -> Result<UploadResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut opts = UploadOptions::new(
            PathBuf::from(&source_path),
            raw_path.filter(|s| !s.trim().is_empty()).map(PathBuf::from),
            PathBuf::from(&map_dir),
            token,
        );
        opts.private_repos = private_repos;
        opts.keep_work_dir = keep_work_dir;
        let progress = |p: Progress| emit_progress(&app, p);
        upload(&opts, &progress)
            .map(|o| UploadResult {
                map_path: o.map_path.display().to_string(),
                root_name: o.root_name,
                repos: o.repos,
                file_count: o.file_count,
                total_bytes: o.total_bytes,
                work_dir: o.work_dir.display().to_string(),
                work_dir_cleaned: o.work_dir_cleaned,
            })
            .map_err(|e| format!("{e:#}"))
    })
    .await
    .map_err(|e| format!("internal error: {e}"))?
}

#[derive(serde::Serialize)]
struct DownloadResult {
    recreation_path: String,
    root_name: String,
    file_count: usize,
    clones_cleaned: bool,
}

#[tauri::command]
async fn start_download(
    app: AppHandle,
    map_path: String,
    destination_path: String,
    token: Option<String>,
    keep_clone_dir: bool,
) -> Result<DownloadResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let progress = |p: Progress| emit_progress(&app, p);
        let token = token.filter(|t| !t.trim().is_empty());
        download(
            &PathBuf::from(&map_path),
            &PathBuf::from(&destination_path),
            token.as_deref(),
            keep_clone_dir,
            &progress,
        )
        .map(|o| DownloadResult {
            recreation_path: o.recreation_path.display().to_string(),
            root_name: o.root_name,
            file_count: o.file_count,
            clones_cleaned: o.clones_cleaned,
        })
        .map_err(|e| format!("{e:#}"))
    })
    .await
    .map_err(|e| format!("internal error: {e}"))?
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            validate_token,
            start_upload,
            start_download
        ])
        .run(tauri::generate_context!())
        .expect("error while running uploadit");
}
