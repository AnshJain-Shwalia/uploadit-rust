// uploadit frontend: plain JS over Tauri's global API (withGlobalTauri).
// No build step, no npm dependencies.

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);
const logEl = $("log");

function log(message, cls) {
  const line = document.createTextNode(message + "\n");
  if (cls) {
    const span = document.createElement("span");
    span.className = cls;
    span.appendChild(line);
    logEl.appendChild(span);
  } else {
    logEl.appendChild(line);
  }
  logEl.scrollTop = logEl.scrollHeight;
}

function esc(s) {
  return String(s ?? "");
}

function formatBytes(n) {
  if (!n && n !== 0) return "";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let v = Number(n);
  let i = 0;
  while (v >= 1000 && i < units.length - 1) { v /= 1000; i++; }
  return `${v.toFixed(i ? 1 : 0)} ${units[i]}`;
}

// ---- tabs --------------------------------------------------------------
function showPanel(name) {
  $("panel-upload").hidden = name !== "upload";
  $("panel-download").hidden = name !== "download";
  $("tab-upload").classList.toggle("active", name === "upload");
  $("tab-download").classList.toggle("active", name === "download");
  $("tab-upload").setAttribute("aria-selected", String(name === "upload"));
  $("tab-download").setAttribute("aria-selected", String(name === "download"));
}
$("tab-upload").addEventListener("click", () => showPanel("upload"));
$("tab-download").addEventListener("click", () => showPanel("download"));

// ---- progress events from the Rust backend ------------------------------
function showProgress(label, current = 0, total = 0) {
  $("progress-section").hidden = false;
  $("progress-label").textContent = label;
  $("progress-label").title = label;
  const bar = $("progress-bar");
  if (total > 0) {
    bar.classList.remove("indeterminate");
    bar.style.width = `${Math.min(100, Math.round((current / total) * 100))}%`;
    $("progress-count").textContent = `${current}/${total}`;
  } else {
    bar.classList.add("indeterminate");
    bar.style.width = "";
    $("progress-count").textContent = "";
  }
}

listen("progress", (event) => {
  const p = event.payload;
  const counter =
    p.total > 0 ? ` (${p.current}/${p.total})` : "";
  log(`[${esc(p.stage)}] ${esc(p.message)}${counter}`);
  // "done" stage arrives with current == total: bar pins at 100% and stays.
  showProgress(`${p.stage}: ${p.message}`, p.current, p.total);
}).catch((e) => log(`warning: could not subscribe to progress events: ${e}`, "err"));

$("log-clear").addEventListener("click", () => {
  logEl.textContent = "";
});

// ---- folder / file pickers (tauri-plugin-dialog) ------------------------
async function pickInto(inputId, directory) {
  const input = $(inputId);
  try {
    const options = { directory, multiple: false };
    if (!directory) {
      options.filters = [{ name: "Map file", extensions: ["map", "json"] }];
    }
    const selected = await invoke("plugin:dialog|open", { options });
    if (typeof selected === "string" && selected) {
      input.value = selected;
    }
  } catch (e) {
    log(`file picker unavailable (${e}); type the path manually instead`, "err");
    input.focus();
  }
}
document.querySelectorAll(".pick-dir").forEach((btn) => {
  btn.addEventListener("click", () => pickInto(btn.dataset.target, true));
});
$("down-pick-map").addEventListener("click", () => pickInto("down-map", false));

// ---- busy state ----------------------------------------------------------
// Tabs and the log clear button stay usable while work runs, so the user can
// switch panels or clear the log mid-transfer. Form controls lock instead.
function setBusy(busy) {
  document
    .querySelectorAll("button:not(.tab):not(#log-clear), input")
    .forEach((el) => (el.disabled = busy));
}

// ---- upload ---------------------------------------------------------------
$("up-validate").addEventListener("click", async () => {
  const token = $("up-token").value.trim();
  const status = $("up-token-status");
  status.textContent = "validating…";
  status.className = "hint";
  try {
    const username = await invoke("validate_token", { token });
    status.textContent = `✓ valid token for @${username}`;
    status.className = "hint ok";
  } catch (e) {
    status.textContent = `✗ ${e}`;
    status.className = "hint err";
  }
});

$("up-start").addEventListener("click", async () => {
  const args = {
    sourcePath: $("up-source").value.trim(),
    // Empty raw path = auto temp folder managed by the backend.
    rawPath: $("up-raw").value.trim() || null,
    mapDir: $("up-mapdir").value.trim(),
    token: $("up-token").value.trim(),
    privateRepos: $("up-private").checked,
    keepWorkDir: $("up-keep").checked,
  };
  if (!args.sourcePath || !args.mapDir || !args.token) {
    log("please fill in token, source folder, and map directory (raw work directory is optional)", "err");
    return;
  }
  setBusy(true);
  showProgress(`Uploading ${args.sourcePath} …`);
  log(`uploading ${args.sourcePath} … (this can take a while)`);
  try {
    const r = await invoke("start_upload", args);
    log(
      `done: ${r.fileCount} files (${formatBytes(r.total_bytes)}) -> ${r.repos.length} repo(s)\n` +
        `map file: ${r.map_path}\n` +
        (r.work_dir_cleaned
          ? `work directory ${r.work_dir} cleaned up automatically`
          : `work directory kept at ${r.work_dir} (delete it when done)`),
      "ok",
    );
  } catch (e) {
    log(`upload failed: ${e}`, "err");
  } finally {
    setBusy(false);
  }
});

// ---- download ---------------------------------------------------------------
$("down-start").addEventListener("click", async () => {
  const args = {
    mapPath: $("down-map").value.trim(),
    destinationPath: $("down-dest").value.trim(),
    token: $("down-token").value.trim() || null,
    keepCloneDir: $("down-keep-clones").checked,
  };
  if (!args.mapPath || !args.destinationPath) {
    log("please fill in the .map file and the destination directory", "err");
    return;
  }
  setBusy(true);
  showProgress(`Downloading from ${args.mapPath} …`);
  log(`downloading from ${args.mapPath} …`);
  try {
    const r = await invoke("start_download", args);
    log(
      `done: ${r.fileCount} files recreated at ${r.recreation_path}\n` +
        (r.clones_cleaned
          ? "cloned repos cleaned up automatically"
          : "cloned repos kept in download_path inside the destination"),
      "ok",
    );
  } catch (e) {
    log(`download failed: ${e}`, "err");
  } finally {
    setBusy(false);
  }
});

// ---- drag & drop a folder/map onto the window ---------------------------
(async () => {
  try {
    const wv = window.__TAURI__.webview.getCurrentWebview();
    await wv.onDragDropEvent((event) => {
      const type = event.payload.type;
      if (type === "enter" || type === "over") {
        document.body.classList.add("drag-over");
        return;
      }
      document.body.classList.remove("drag-over");
      if (type !== "drop" || !event.payload.paths?.length) return;
      const p = event.payload.paths[0];
      if (/\.(map|json)$/i.test(p)) {
        $("down-map").value = p;
        showPanel("download");
        log(`map file set from drop: ${p}`);
      } else if (!$("panel-upload").hidden) {
        $("up-source").value = p;
        log(`source folder set from drop: ${p}`);
      } else {
        $("down-dest").value = p;
        log(`destination set from drop: ${p}`);
      }
    });
  } catch (e) {
    // Drag-drop is a nicety; manual paths always work.
    log(`drag & drop unavailable: ${e}`, "err");
  }
})();

log("ready. tip: destination (and a supplied raw dir) must exist and be empty; you can also drag a folder onto the window.");
