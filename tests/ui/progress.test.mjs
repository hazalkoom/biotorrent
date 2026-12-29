import assert from "node:assert/strict";
import { test } from "node:test";
import { download, openUi } from "./harness.mjs";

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
