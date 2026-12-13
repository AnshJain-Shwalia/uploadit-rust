# uploadit — Tauri/Rust edition

Share large folders using GitHub repos as chunk storage plus a tiny `.map`
manifest file. This is the Rust/Tauri rewrite of the original Python tool
(one directory up); there is no Python anywhere in this app.

## How it works

```
UPLOAD                          DOWNLOAD
------                          --------
scan folder        ──►  .map + git clone each repo
merge files        ──►  recreate dirs           ──►  original folder
  into 50 MB chunks
create repo per    ──►  push chunks (git)
  10 chunks
write .map (v2 JSON: dirs, file byte-ranges + SHA-256, repo URLs)
```

- Files are concatenated (in deterministic path order) into 50 MB chunk
  files (`<n>.baz`), grouped 10 per repo directory → one GitHub repo each
  (`<folder>_0`, `<folder>_1`, …). Streaming merge/recreate: memory use is
  a constant 64 KiB buffer regardless of file sizes.
- All git operations run via `Command` argument arrays (no shell), with
  checked exit statuses. The GitHub token is sent as a per-command
  `http.extraHeader`, never stored in `.git/config`.
- The v2 `.map` is self-describing JSON (chunk size, hashes, version) and
  **legacy Python-era maps still load** (`stuff/ubuntu.map` works) — the
  old positional array format is converted on read.
- SHA-256 per file is verified while recreating, so a corrupted/truncated
  download fails loudly instead of producing bad files.

## Layout

```
crates/uploadit-core/   pure Rust logic: scan, merge, recreate, git, GitHub API
                        (+ offline integration tests using local bare repos)
src-tauri/              thin Tauri shell: 3 commands + progress events
ui/                     plain HTML/CSS/JS frontend (no build step, no npm)
```

## Prerequisites

- Rust (stable) and `git` on PATH.
- **Linux:** Tauri's system libraries (only needed to build/run the GUI), e.g.
  on Ubuntu: `libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev`
- **Windows:** Rust with the MSVC toolchain, [Git for Windows](https://git-scm.com/download/win)
  (`git.exe` on PATH), and the Microsoft C++ Build Tools (for the MSVC linker).
  The WebView2 runtime is embedded in the installer bootstrapper, so end users
  don't need to install anything extra first.

## Run / test

```sh
# core logic tests (no GUI deps, no network):
cargo test -p uploadit-core

# run the app:
cargo run -p uploadit-tauri
# or, with the Tauri CLI installed (`cargo install tauri-cli --locked`):
cargo tauri dev
cargo tauri build     # installers/bundles under target/release/bundle
```

### Windows notes

- Build Windows installers **on Windows** (`cargo tauri build` produces
  `.exe`/`.msi` there; the bundler fetches WiX/NSIS tooling automatically).
  Cross-building a Windows installer from Linux isn't supported by Tauri.
- Chunk files are forced through git with `core.autocrlf=false` and
  `*.baz binary` in `.gitattributes`, so Git for Windows can't rewrite line
  endings inside chunks and corrupt data.
- Source folders containing Windows-forbidden names (`CON`, `a<b`, trailing
  dots/spaces, …) are rejected at scan time with a rename hint — even on
  Linux/macOS, so maps stay portable.
- Paths may use either `\` or `/` in the text fields; the native folder
  picker/drag-and-drop insert the platform form automatically.

## Usage notes

- **Upload:** pick a GitHub token (repo scope), the source folder, and
  where to write the `.map`. The raw work directory is **optional**:
  leave it empty and chunks go to a temp folder that is deleted for you
  after a successful upload (tick "keep raw chunk files" to retain them
  for debugging). If you supply one it must exist and be empty; it's
  emptied for you after success. A free-space check runs before merging
  (git needs up to ~2× the data size transiently). Repos are public by
  default; tick "private repos" if downloaders should also need a token.
- **Download:** pick the `.map` and an existing *empty* destination.
  Repos clone into `<dest>/download_path/` and files are recreated in
  `<dest>/recreation/<folder>/`. Keep ≥2× the data size free (checked
  up front); the cloned repos are deleted for you after every file's
  hash verifies (tick "keep cloned repos" to retain them). You can also
  drag a folder or `.map` file onto the window.
- The folder name may contain spaces; symlinks are rejected (they'd be
  ambiguous to restore).
- If a repo you target already exists and is non-empty, upload fails fast
  and tells you — delete that repo on GitHub or use another folder name.
  An existing *empty* repo of the right name is reused, so a crashed
  upload can simply be re-run.
- Without the `.map` file the uploaded data can't be reassembled — keep
  it safe (and note: with public repos, anyone who gets the map can
  download the data).
