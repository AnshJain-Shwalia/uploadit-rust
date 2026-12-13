# uploadit

Upload a folder to GitHub as a set of chunked git repositories, then download it back later using a small `.map` file. The app is written in Rust with Tauri. It also reads `.map` files created by the original Python version.

## Get the app

Download the installer for your operating system from the [releases page](https://github.com/AnshJain-Shwalia/uploadit-rust/releases). You also need `git` installed and on your `PATH`, because the app runs `git` commands directly.

Each release also attaches standalone binaries (`uploadit-windows-x64.exe`, `uploadit-linux-x64`, `uploadit-macos-universal`) for users who do not want an installer. The Windows standalone binary needs the WebView2 runtime installed in advance. The Linux standalone binary needs the system WebKitGTK libraries installed, so the `.deb`, `.rpm`, or AppImage download suits most Linux users better.

To build from source instead, see [Building from source](#building-from-source) below.

## Upload a folder

1. Create a GitHub token with the `repo` scope. Paste it into the GitHub token field and click **Validate**. The app does not write the token to any file or repo config.
2. Pick the folder to upload with **Browse**, or drag the folder onto the app window. Folder names may contain spaces.
3. Pick the map directory. The app writes `<folder>.map` into it.
4. Leave the raw work directory empty. The app creates a temp folder for the chunk files and deletes it after a successful upload. You can supply your own folder instead. It must exist and be empty, and the app empties it after a successful upload. Tick **Keep raw chunk files** only when you want to inspect or debug the chunk files.
5. Tick **Create private repos** if downloaders should need a token too. Repos are public by default, which means anyone who has the `.map` file can download the data. Keep the `.map` file somewhere safe.
6. Click **Upload folder**. The app creates repos named `<folder>_0`, `<folder>_1`, and so on, then pushes the chunk files into them.

Notes on upload:

- The app scans the folder and checks free disk space before it starts merging. Git can need close to twice the data size while pushing.
- If a target repo already exists and is not empty, the upload stops and tells you. Delete that repo on GitHub or upload under a different folder name. An existing empty repo with the right name gets reused, so you can rerun a crashed upload.
- Symbolic links inside the folder stop the upload. Replace them with real files or folders first.
- Names that Windows forbids, such as `CON`, `a<b`, or a name ending in a dot or a space, also stop the upload. The error message names the path to rename.

## Download a folder

1. Open the **Download** tab. Pick the `.map` file with **Browse**, or drag the file onto the app window. Both the current map format and legacy Python-era maps work.
2. Pick a destination folder. It must already exist and be empty.
3. Fill in the token field only if the repos are private.
4. Click **Download folder**.

The app clones every repo listed in the `.map` file, then writes the restored files into `<destination>/recreation/<folder>/`. Keep at least twice the data size free in the destination. The app checks this before cloning and stops early if the space is not there.

After every file passes its SHA-256 check, the app deletes the cloned repos it put in `<destination>/download_path/`. Tick **Keep cloned repos** if you want to keep them. Without the `.map` file, the uploaded data cannot be put back together.

## How it works

Upload runs four steps:

1. Scan the source folder in a fixed path order.
2. Concatenate the file contents into 50 MB chunk files named `0.baz`, `1.baz`, and so on.
3. Group 10 chunk files per repo and push each group with git.
4. Write the `.map` file.

Download reverses the process. The app clones each listed repo, streams the chunk bytes back into the original files using the byte ranges stored in the map, and verifies the SHA-256 hash of each file as it writes it. A corrupted or truncated download fails with an error instead of reporting success.

The current `.map` format is JSON. It stores the folder name, the directory list, each file's start and end offset in the chunk stream, each file's SHA-256 hash, the chunk size, the chunks per repo, and the repo URLs. Legacy Python-era maps use a positional array format. The app converts those maps when it reads them.

Merging and recreation stream the data through a 64 KiB buffer. Memory use stays flat no matter how large the files are.

All git calls use argument arrays and never go through a shell. The app checks the exit status of every git command. It sends the token as a per-command `http.extraHeader` value, so the token never lands in a repo's `.git/config` file.

Chunk repos set `core.autocrlf` to `false` and carry a `.gitattributes` file that marks `*.baz` files as binary. Clones pass the same setting on the command line. Git for Windows therefore cannot rewrite line endings inside chunk files and corrupt the data.

If an upload fails, the app deletes its auto-created temp folder unless you ticked **Keep raw chunk files**. A work folder you supplied keeps its chunk files after a failure, so you can see what was written before the failure.

## Project layout

```
crates/uploadit-core/   Core logic. Scan, merge, recreate, git calls, GitHub API.
                         Integration and adversarial tests run offline against
                         local bare repos.
src-tauri/              Thin Tauri shell. Three commands (validate token,
                         upload, download) plus progress events.
ui/                     Plain HTML, CSS, and JavaScript. No build step, no npm.
```

## Building from source

### What you need

- Rust, stable channel.
- `git` on your `PATH`, for running the app and for the tests that call git.
- Linux only, for building the GUI: Tauri's system libraries. On Ubuntu, install `libwebkit2gtk-4.1-dev`, `libgtk-3-dev`, `libayatana-appindicator3-dev`, and `librsvg2-dev`.
- Windows only: the MSVC toolchain, [Git for Windows](https://git-scm.com/download/win), and the Microsoft C++ Build Tools for the MSVC linker. The Windows installer embeds the WebView2 bootstrapper, so end users do not install the WebView2 runtime separately.

### Commands

```sh
# Run the core tests. They need no GUI libraries and no network.
cargo test -p uploadit-core

# Run the app.
cargo run -p uploadit-tauri

# Or use the Tauri CLI (cargo install tauri-cli --locked).
cargo tauri dev

# Build installers into target/release/bundle.
cargo tauri build
```

### Windows notes

- Build Windows installers on Windows. Running `cargo tauri build` on Windows produces the Windows installers in `target/release/bundle`. Tauri does not support cross-building a Windows installer from Linux.
- Text fields accept paths with backslashes or forward slashes. The folder picker and drag and drop insert paths in your operating system's form.
- The scan rejects Windows-forbidden names on every operating system, so a map made on Linux still downloads cleanly on Windows.
