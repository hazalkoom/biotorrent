import assert from "node:assert/strict";
import { download, openUi, test } from "./harness.mjs";

function progress(ui, fields = {}) {
  ui.window.__biotorrentProgress(ui.window.JSON.parse(JSON.stringify({
    counts: { all: 1, active: 1, queued: 0, paused: 0, completed: 0, seeding: 0 },
    total_download_bps: 0, total_upload_bps: 0, total_peers: 0,
    month_downloaded_bytes: 0, quota_warning: null, speed_history: [],
    last_error: null, status_message: null, rate_limit_bps: null, upload_limit_bps: null,
    active_listen_port: null, downloads: [], file_updates: [], ...fields,
  })));
}

const file = { index: 7, relative_path: "sample.bin", length_bytes: 100, done_bytes: 0,
  selected: true, progress_percent: 0, state: "selected" };
const torrent = download({ kind: "Torrent", bytes_total: 100, files: [file] });

test("download names and torrent paths remain literal text in cards, details and previews", async (t) => {
  const ui = await openUi(t);
  const name = 'A & B <img id="security-name" src=x onerror="alert(1)"> \"quoted\"';
  const path = '../<svg id="security-path" onload="alert(1)">/A & B \"file\".bin';
  ui.update({
    selected_id: 1,
    downloads: [download({ ...torrent, name, files: [{ ...file, relative_path: path }] })],
    pending_torrent: { path: "/tmp/synthetic.torrent", name, info_hash: "a".repeat(40),
      total_bytes: 100, files: [{ ...file, relative_path: path }] },
  });

  assert.equal(ui.get(".dl-title").textContent, name);
  assert.equal(ui.get(".insp-title").textContent, name);
  assert.equal(ui.get("#inspector-files .file-row-name").textContent, path);
  assert.equal(ui.get("#torrent-modal-title").textContent, name);
  assert.equal(ui.get("#torrent-modal-files .path").textContent, path);
  assert.equal(ui.document.querySelector("#security-name, #security-path, [onerror], [onload]"), null);
  assert.deepEqual(ui.messages, []);
});

test("artwork result text and quoted image URLs cannot inject DOM attributes", async (t) => {
  const ui = await openUi(t);
  const candidate = {
    title: '<img id="security-title" src=x onerror="alert(1)"> & \"Title\"',
    source: '<svg id="security-source" onload="alert(1)"> & Catalog',
    year: '<b id="security-year">2026</b>',
    image_url: 'https://images.invalid/poster.png\" onerror=\"alert(1)\" data-security-image=\"yes',
  };
  ui.update({ downloads: [torrent], selected_id: 1, artwork_picker: {
    download_id: 1, query: "Sample", category: "auto", loading: false, candidates: [candidate],
  } });
  const option = ui.get("#artwork-grid .artwork-option");
  assert.equal(option.querySelector(".artwork-option-title").textContent, candidate.title);
  assert.equal(option.querySelector(".artwork-option-sub").textContent, candidate.source + " · " + candidate.year);
  assert.equal(option.querySelector("img").getAttribute("src"), candidate.image_url);
  assert.equal(option.dataset.artUrl, candidate.image_url);
  assert.equal(ui.document.querySelector(
    "#security-title, #security-source, #security-year, [onerror], [onload], [data-security-image]",
  ), null);
  option.click();
  assert.deepEqual(ui.messages, [{ cmd: "apply_artwork_url", id: 1, image_url: candidate.image_url }]);
});

test("a compact update before the first snapshot requests state and then recovers", async (t) => {
  const ui = await openUi(t);
  assert.doesNotThrow(() => progress(ui));
  assert.deepEqual(ui.messages.splice(0), [{ cmd: "get_state" }]);
  ui.update({ downloads: [torrent], selected_id: 1 });
  progress(ui, { downloads: [download({ id: 1, progress_percent: 25 })] });
  assert.equal(ui.get(".dl-card .dl-pct").textContent, "25.0%");
  assert.deepEqual(ui.messages, []);
});

for (const [name, invalid] of [
  ["download ID", { downloads: [{ id: 99, progress_percent: 80 }] }],
  ["file index", { file_updates: [{ download_id: 1, index: 99, done_bytes: 80, progress_percent: 80, state: "selected" }] }],
  ["file download ID", { file_updates: [{ download_id: 99, index: 7, done_bytes: 80, progress_percent: 80, state: "selected" }] }],
]) {
  test("an unknown compact " + name + " requests a snapshot and known updates still work", async (t) => {
    const ui = await openUi(t);
    const state = { downloads: [torrent], selected_id: 1 };
    ui.update(state);
    const card = ui.get(".dl-card");
    const button = ui.get('[data-file-idx="7"]');
    assert.doesNotThrow(() => progress(ui, invalid));
    assert.deepEqual(ui.messages.splice(0), [{ cmd: "get_state" }]);
    assert.equal(ui.document.querySelector('[data-select-id="99"], [data-file-idx="99"]'), null);
    ui.update(state);
    progress(ui, {
      downloads: [download({ id: 1, kind: "Torrent", progress_percent: 50 })],
      file_updates: [{ download_id: 1, index: 7, done_bytes: 50, progress_percent: 50, state: "selected" }],
    });
    assert.equal(ui.get(".dl-card"), card);
    assert.equal(ui.get('[data-file-idx="7"]'), button);
    assert.equal(ui.get(".dl-card .dl-pct").textContent, "50.0%");
    assert.match(ui.get("#inspector-files .file-row-meta").textContent, /50 B \/ 100 B \(50%\)/);
    ui.get("#btn-toggle-details").click();
    button.click();
    assert.deepEqual(ui.messages, [{ cmd: "toggle_torrent_file", id: 1, file_index: 7, download: false }]);
  });
}
