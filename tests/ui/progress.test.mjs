import assert from "node:assert/strict";
import { download, openUi, test } from "./harness.mjs";

const file = (index, done = 0) => ({ index, relative_path: 'part-' + index,
  length_bytes: 100, selected: true, done_bytes: done, progress_percent: done, state: "selected" });
function progress(ui, fields = {}) {
  ui.window.__biotorrentProgress(ui.window.JSON.parse(JSON.stringify({
    counts: { all: 2, active: 1, queued: 0, paused: 1, completed: 0, seeding: 0 },
    total_download_bps: 100, total_upload_bps: 0, total_peers: 3,
    month_downloaded_bytes: 30, quota_warning: null, speed_history: [0, 20, 10],
    last_error: null, status_message: null, rate_limit_bps: null, upload_limit_bps: null,
    active_listen_port: null, downloads: [], file_updates: [], ...fields,
  })));
}

test("compact ticks retain card and file metadata, focused buttons and scroll", async (t) => {
  const ui = await openUi(t);
  const dl = download({ kind: "Torrent", files: [file(2), file(7)] });
  ui.update({ selected_id: 1, downloads: [dl, download({ id: 2, status: "Paused" })] });
  ui.get("#btn-toggle-details").click();
  const row = ui.get('[data-file-idx="7"]');
  const card = ui.get('[data-select-id="2"]');
  row.focus();
  ui.get("#inspector-body").scrollTop = 110;
  for (const done of [10, 20, 30]) {
    progress(ui, { downloads: [download({ kind: "Torrent", bytes_done: done, progress_percent: done })],
      file_updates: [{ download_id: 1, index: 7, done_bytes: done, progress_percent: done, state: "selected" }] });
    assert.equal(ui.get('[data-file-idx="7"]'), row);
    assert.equal(ui.get('[data-select-id="2"]'), card);
    assert.equal(ui.document.activeElement, row);
    assert.equal(ui.get("#inspector-body").scrollTop, 110);
    assert.equal(row.closest(".file-row").querySelector(".file-row-name").textContent, "part-7");
    assert.match(row.closest(".file-row").textContent, new RegExp(done + " B / 100 B"));
  }
  row.click();
  assert.deepEqual(ui.messages, [{ cmd: "toggle_torrent_file", id: 1, file_index: 7, download: false }]);
});

for (const [section, selector, value] of [
  ["settings", "#save-dir-input", "/draft/path"], ["quota", "#quota-mb", "123"],
]) {
  test('compact ticks preserve drafts in ' + section + ' and update live usage', async (t) => {
    const ui = await openUi(t);
    ui.update({ active_section: section, downloads: [download()] });
    const input = ui.get(selector);
    input.focus(); input.value = value;
    for (let i = 0; i < 5; i++) progress(ui);
    assert.equal(ui.get(selector), input);
    assert.equal(input.value, value);
    assert.equal(ui.document.activeElement, input);
    assert.equal(ui.get("#sidebar-quota").textContent, "Usage: 30 B");
    if (section === "quota") assert.equal(ui.get("#quota-usage").textContent, "30 B");
  });
}

test("listener can become active and idle while Settings drafts survive", async (t) => {
  const ui = await openUi(t);
  ui.update({ active_section: "settings", downloads: [download()] });
  const input = ui.get("#listen-port-input");
  input.value = "12345"; input.focus();
  progress(ui, { active_listen_port: 54321 });
  assert.match(ui.get("#listen-status").textContent, /54321/);
  progress(ui);
  assert.match(ui.get("#listen-status").textContent, /idle/i);
  assert.equal(input.value, "12345");
});

test("compact ticks update open menu enablement without replacing its focused control", async (t) => {
  const ui = await openUi(t);
  ui.update({ selected_id: 1, downloads: [download()] });
  ui.get(".dl-card").dispatchEvent(new ui.window.MouseEvent("contextmenu", { bubbles: true }));
  ui.messages.length = 0;
  const button = ui.get("#ctx-stop"); button.focus();
  progress(ui, { downloads: [download({ status: "Checking" })] });
  assert.equal(ui.get("#ctx-stop"), button);
  assert.equal(button.disabled, true);
  progress(ui, { downloads: [download({ status: "Paused" })] });
  assert.equal(ui.get("#ctx-resume").disabled, false);
  ui.get("#ctx-resume").click();
  assert.deepEqual(ui.messages, [{ cmd: "start", id: 1 }]);
});

test("compact ticks refresh the inspector graph with unchanged cards and never replay a copied URL", async (t) => {
  const ui = await openUi(t); const copied = [];
  Object.defineProperty(ui.window.navigator, "clipboard", { value: { writeText(value) { copied.push(value); return Promise.resolve(); } } });
  ui.update({ selected_id: 1, downloads: [download()], speed_history: [0, 1, 3],
    revealed_source_url: "https://example.invalid/synthetic" });
  const path = ui.get(".insp-spark path:last-child");
  const before = path.getAttribute("d");
  progress(ui, { speed_history: [0, 100, 10] });
  assert.equal(ui.get(".insp-spark path:last-child"), path);
  assert.notEqual(path.getAttribute("d"), before);
  assert.deepEqual(copied, ["https://example.invalid/synthetic"]);
});

function resolvedMagnet(fields = {}) {
  return download({
    id: 63,
    // The domain has already sanitized the metadata name ../Resolved & <collection>.
    name: "Resolved & collection",
    kind: "Torrent",
    bytes_total: 400,
    full_bytes: 600,
    selected_bytes: 400,
    size_label: "0 B / 400 B selected (600 B total)",
    files: [
      { index: 0, relative_path: "Collection/one.bin", length_bytes: 100, done_bytes: 0,
        selected: true, progress_percent: 0, state: "selected" },
      { index: 1, relative_path: "Collection/notes & extras.txt", length_bytes: 200, done_bytes: 0,
        selected: false, progress_percent: 0, state: "skipped" },
      { index: 2, relative_path: "Collection/three.bin", length_bytes: 300, done_bytes: 0,
        selected: true, progress_percent: 0, state: "selected" },
    ],
    ...fields,
  });
}

function unresolvedMagnet() {
  return download({ id: 63, name: "Magnet download", kind: "Torrent", bytes_total: null,
    full_bytes: null, selected_bytes: null, size_label: "0 B / unknown", files: [] });
}

test("resolved magnet metadata fills the existing card and empty inspector with saved file choices", async (t) => {
  const ui = await openUi(t);
  ui.update({ selected_id: 63, downloads: [unresolvedMagnet()] });
  ui.get("#btn-toggle-details").click();
  const card = ui.get('[data-select-id="63"]');
  const title = ui.get(".insp-title");
  assert.equal(card.querySelector(".dl-title").textContent, "Magnet download");
  assert.equal(card.querySelector(".size-hl").textContent, "0 B / unknown");
  assert.equal(ui.get("#inspector-files").childElementCount, 0);
  assert.equal(ui.get(".file-summary-box").classList.contains("hidden"), true);

  const resolved = resolvedMagnet();
  ui.update({ selected_id: 63, downloads: [resolved] });
  assert.equal(ui.get('[data-select-id="63"]'), card);
  assert.equal(ui.get(".insp-title"), title);
  assert.equal(card.querySelector(".dl-title").textContent, resolved.name);
  assert.equal(title.textContent, resolved.name);
  assert.equal(card.querySelector(".size-hl").textContent, resolved.size_label);
  assert.equal(ui.get(".file-summary-box").classList.contains("hidden"), false);
  assert.equal(ui.get("#file-total").textContent, "Full Torrent: 600 B (3 files)");
  assert.equal(ui.get("#file-selected").textContent, "Selected to Download: 400 B (2 files)");
  assert.deepEqual(Array.from(ui.get("#inspector-files").querySelectorAll(".file-row-name"),
    (node) => node.textContent), resolved.files.map((entry) => entry.relative_path));
  assert.deepEqual(Array.from(ui.get("#inspector-files").querySelectorAll("button"),
    (button) => button.textContent), ["Skip", "Download", "Skip"]);
  assert.deepEqual(ui.messages, []);

  ui.get('[data-file-idx="1"]').click();
  assert.deepEqual(ui.messages, [{ cmd: "toggle_torrent_file", id: 63, file_index: 1, download: true }]);
  assert.equal(ui.get('[data-file-idx="1"]').textContent, "Download");
  ui.update({ selected_id: 63, downloads: [resolvedMagnet({ selected_bytes: 600, bytes_total: 600,
    size_label: "0 B / 600 B", files: resolved.files.map((entry) => ({ ...entry, selected: true, state: "selected" })) })] });
  assert.equal(ui.get('[data-file-idx="1"]').textContent, "Skip");
  assert.equal(ui.get("#file-selected").textContent, "Selected to Download: 600 B (3 files)");
});

for (const status of ["Downloading", "Checking", "Queued", "Paused", "Stopped", "Failed", "Completed"]) {
  test("restored magnet choices render and target their file controls while " + status, async (t) => {
    const ui = await openUi(t);
    const fileDone = status === "Completed" ? 200 : 0;
    const restored = resolvedMagnet({ status, bytes_total: 200, selected_bytes: 200,
      bytes_done: status === "Checking" ? 300 : fileDone,
      progress_percent: status === "Checking" ? 50 : fileDone / 2,
      size_label: status === "Checking" ? "Checked 300 B / 600 B" : `${fileDone} B / 200 B selected (600 B total)` });
    restored.files = restored.files.map((entry) => ({ ...entry, selected: entry.index === 1,
      done_bytes: entry.index === 1 ? fileDone : 0, progress_percent: entry.index === 1 ? fileDone / 2 : 0,
      state: entry.index === 1 ? (status === "Completed" ? "completed" : "selected") : "skipped" }));
    ui.update({ selected_id: 63, downloads: [restored] });
    ui.get("#btn-toggle-details").click();
    assert.equal(ui.get(".dl-title").textContent, restored.name);
    assert.equal(ui.get(".insp-title").textContent, restored.name);
    const label = status === "Completed" ? "Finished" : status;
    assert.equal(ui.get("#inspector-body .status-label").textContent, label);
    if (status === "Downloading") assert.equal(ui.get(".dl-card .speed-hl").textContent, "↓ 0 B/s");
    else assert.equal(ui.get(".dl-card .status-tag").textContent, label);
    assert.equal(ui.get("#file-selected").textContent, "Selected to Download: 200 B (1 files)");
    assert.equal(ui.get("#btn-insp-stop").disabled, ["Checking", "Stopped", "Failed", "Completed"].includes(status));
    assert.deepEqual(ui.messages, []);
    for (const [index, selected] of [[0, false], [1, true], [2, false]]) {
      const button = ui.get('[data-file-idx="' + index + '"]');
      assert.equal(button.disabled, false);
      assert.equal(button.textContent, selected ? "Skip" : "Download");
      const entry = restored.files[index];
      assert.equal(button.closest(".file-row").querySelector(".file-row-meta").textContent,
        `${entry.done_bytes} B / ${entry.length_bytes} B (${entry.progress_percent}%) · ${entry.state}`);
      button.click();
    }
    for (const selector of ["#btn-files-all", "#btn-files-none"]) {
      assert.equal(ui.get(selector).disabled, false);
      ui.get(selector).click();
    }
    assert.deepEqual(ui.messages, [
      { cmd: "toggle_torrent_file", id: 63, file_index: 0, download: true },
      { cmd: "toggle_torrent_file", id: 63, file_index: 1, download: false },
      { cmd: "toggle_torrent_file", id: 63, file_index: 2, download: true },
      { cmd: "set_all_torrent_files", id: 63, download: true },
      { cmd: "set_all_torrent_files", id: 63, download: false },
    ]);
  });
}

test("verification rejection preserves resolved magnet choices during Checking and a paused check", async (t) => {
  const ui = await openUi(t);
  const error = "Wait for file verification to finish before changing the selection. Resume the torrent if paused.";
  const checking = resolvedMagnet({ status: "Checking", bytes_done: 300, progress_percent: 50,
    size_label: "Checked 300 B / 600 B" });
  ui.update({ selected_id: 63, downloads: [checking] });
  ui.get("#btn-toggle-details").click();
  const skipped = ui.get('[data-file-idx="1"]');
  skipped.focus();
  ui.get("#inspector-body").scrollTop = 115;
  skipped.click();
  ui.update({ selected_id: 63, downloads: [checking], last_error: error });
  assert.equal(ui.get("#banner-toast").textContent, error);
  assert.equal(ui.get('[data-file-idx="1"]'), skipped);
  assert.equal(skipped.textContent, "Download");
  assert.equal(ui.document.activeElement, skipped);
  assert.equal(ui.get("#inspector-body").scrollTop, 115);

  const paused = { ...checking, status: "Paused", size_label: "0 B / 400 B selected (600 B total)" };
  ui.update({ selected_id: 63, downloads: [paused], last_error: error });
  ui.get("#btn-files-none").click();
  ui.update({ selected_id: 63, downloads: [paused], last_error: error });
  assert.equal(ui.get("#banner-toast").textContent, error);
  assert.equal(ui.get("#file-selected").textContent, "Selected to Download: 400 B (2 files)");
  assert.deepEqual(Array.from(ui.get("#inspector-files").querySelectorAll("button"),
    (button) => button.textContent), ["Skip", "Download", "Skip"]);
  assert.deepEqual(ui.messages, [
    { cmd: "toggle_torrent_file", id: 63, file_index: 1, download: true },
    { cmd: "set_all_torrent_files", id: 63, download: false },
  ]);
});

test("magnet resolution and 200 ms file updates preserve the add draft, preview choices and scroll", async (t) => {
  const ui = await openUi(t);
  const pending = { path: "/tmp/next-synthetic.torrent", name: "Next synthetic collection",
    info_hash: "c".repeat(40), total_bytes: 200, files: [file(0), file(1)] };
  const state = { selected_id: 63, pending_torrent: pending };
  ui.update({ ...state, downloads: [unresolvedMagnet()] });
  ui.get("#btn-toggle-details").click();
  ui.get('[data-tfile="0"]').click();
  const previewChoice = ui.get('[data-tfile="1"]');
  const inspector = ui.get("#inspector-body");
  const card = ui.get('[data-select-id="63"]');
  ui.get("#torrent-modal-files").scrollTop = 90;
  ui.get("#view-downloads").scrollTop = 70;
  inspector.scrollTop = 130;
  ui.get("#btn-open-add").click();
  ui.get('[data-kind="torrent"]').click();
  const input = ui.get("#add-input");
  const draft = "magnet:?xt=urn:btih:" + "d".repeat(40) + "&dn=Unfinished";
  input.value = draft;
  input.focus();
  input.setSelectionRange(7, 18);

  const assertDrafts = () => {
    assert.equal(ui.get("#add-input"), input);
    assert.equal(ui.document.activeElement, input);
    assert.equal(input.value, draft);
    assert.deepEqual([input.selectionStart, input.selectionEnd], [7, 18]);
    assert.equal(ui.get('[data-kind="torrent"]').classList.contains("active"), true);
    assert.equal(ui.get('[data-tfile="1"]'), previewChoice);
    assert.equal(ui.get('[data-tfile="0"]').checked, false);
    assert.equal(previewChoice.checked, true);
    assert.equal(ui.get("#torrent-modal-selected").textContent, "Selected: 1 / 2 files (100 B / 200 B)");
    assert.equal(ui.get("#torrent-modal-files").scrollTop, 90);
    assert.equal(ui.get("#view-downloads").scrollTop, 70);
    assert.equal(ui.get("#inspector-body"), inspector);
    assert.equal(inspector.scrollTop, 130);
    assert.equal(ui.get('[data-select-id="63"]'), card);
  };
  ui.update({ ...state, downloads: [resolvedMagnet()] });
  assertDrafts();
  const fileButton = ui.get('[data-file-idx="0"]');
  const skipped = ui.get('[data-file-idx="1"]');
  const row = fileButton.closest(".file-row");
  // Full snapshots and compact patches model alternating deliveries on the 200 ms cadence.
  for (let tick = 1; tick <= 5; tick += 1) {
    const done = tick * 20;
    const resolved = resolvedMagnet({ bytes_done: done, progress_percent: done / 4,
      size_label: `${done} B / 400 B selected (600 B total)` });
    resolved.files[0] = { ...resolved.files[0], done_bytes: done, progress_percent: done,
      state: done === 100 ? "completed" : "selected" };
    if (tick % 2 === 0) {
      ui.update({ ...state, downloads: [resolved] });
    } else {
      const { files, name, artwork_url, category, ...summary } = resolved;
      progress(ui, { counts: { all: 1, active: 1, queued: 0, paused: 0, completed: 0, seeding: 0 },
        downloads: [summary], file_updates: [{ download_id: 63, index: 0,
        done_bytes: done, progress_percent: done, state: resolved.files[0].state }] });
    }
    assertDrafts();
    assert.equal(ui.get('[data-file-idx="0"]'), fileButton);
    assert.equal(fileButton.closest(".file-row"), row);
    assert.equal(row.querySelector(".file-row-name").textContent, "Collection/one.bin");
    assert.equal(row.querySelector(".file-row-meta").textContent,
      `${done} B / 100 B (${done}%) · ${resolved.files[0].state}`);
    assert.equal(row.querySelector(".mini-bar-fill").style.width, done + "%");
    assert.equal(skipped.textContent, "Download");
    assert.equal(skipped.closest(".file-row").querySelector(".file-row-name").textContent, "Collection/notes & extras.txt");
    assert.equal(ui.get("#file-selected").textContent, "Selected to Download: 400 B (2 files)");
    assert.equal(ui.get(".dl-title").textContent, resolved.name);
    assert.equal(card.querySelector(".dl-pct").textContent, (done / 4).toFixed(1) + "%");
  }
  assert.deepEqual(ui.messages, []);
  ui.get("#btn-submit-add").click();
  ui.get("#btn-confirm-torrent").click();
  assert.deepEqual(ui.messages, [
    { cmd: "add_download", input: draft, kind: "torrent" },
    { cmd: "confirm_pending_torrent", selected_indices: [1] },
  ]);
});
