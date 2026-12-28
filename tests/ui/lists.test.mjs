import assert from "node:assert/strict";
import { test } from "node:test";
import { download, openUi } from "./harness.mjs";

function file(index, done = 0) {
  return {
    index,
    relative_path: `part-${index}.bin`,
    length_bytes: 100,
    done_bytes: done,
    progress_percent: done,
    selected: true,
    state: "selected",
  };
}

function torrent(id, done, files = [file(2), file(7, done)]) {
  return download({
    id,
    name: `Transfer ${id}`,
    kind: "Torrent",
    bytes_done: done,
    bytes_total: files.length * 100,
    full_bytes: files.length * 100,
    selected_bytes: files.length * 100,
    progress_percent: done / files.length,
    files,
  });
}

test("live card progress preserves the focused pause button and artwork", async (t) => {
  const { get, update, document, messages } = await openUi(t);
  const tick = (done) => update({ downloads: [download(), torrent(42, done)], selected_id: 1 });
  tick(0);
  const card = get('[data-select-id="42"]');
  const image = get('[data-select-id="42"] .dl-thumb');
  const pause = get('[data-toggle-id="42"]');
  pause.focus();
  get("#view-downloads").scrollTop = 76;

  for (let done = 10; done <= 50; done += 10) {
    tick(done);
    assert.equal(get('[data-select-id="42"]'), card);
    assert.equal(get('[data-select-id="42"] .dl-thumb'), image);
    assert.equal(get('[data-toggle-id="42"]'), pause);
    assert.equal(document.activeElement, pause);
    assert.equal(get("#view-downloads").scrollTop, 76);
    assert.equal(card.querySelector(".dl-pct").textContent, `${done / 2}.0%`);
  }
  pause.click();
  assert.deepEqual(messages, [{ cmd: "pause", id: 42 }]);
});

test("live inspector progress keeps file rows, focus and scroll position", async (t) => {
  const { get, update, document, messages } = await openUi(t);
  const tick = (done) => update({ downloads: [torrent(42, done)], selected_id: 42 });
  tick(0);
  get("#btn-toggle-details").click();
  const skip = get('[data-file-idx="7"]');
  const row = skip.closest(".file-row");
  skip.focus();
  get("#inspector-body").scrollTop = 195;

  for (let done = 10; done <= 50; done += 10) {
    tick(done);
    assert.equal(get('[data-file-idx="7"]'), skip);
    assert.equal(skip.closest(".file-row"), row);
    assert.equal(document.activeElement, skip);
    assert.equal(get("#inspector-body").scrollTop, 195);
    assert.equal(get("#inspector-body .dl-pct").textContent, `${done / 2}.0%`);
    assert.equal(row.querySelector(".file-row-meta").textContent, `${done} B / 100 B (${done}%) · selected`);
  }
  skip.click();
  assert.deepEqual(messages, [{ cmd: "toggle_torrent_file", id: 42, file_index: 7, download: false }]);
});

test("torrent preview keeps its draft, focus and scroll while another transfer advances", async (t) => {
  const { get, update, document, messages } = await openUi(t);
  const tick = (done) => update({
    downloads: [torrent(42, done)],
    selected_id: 42,
    pending_torrent: {
      path: "/tmp/sample.torrent",
      name: "Sample",
      info_hash: "b".repeat(40),
      total_bytes: 300,
      files: [file(2), file(7), file(11)],
    },
  });
  tick(0);
  get('[data-tfile="2"]').click();
  const checkbox = get('[data-tfile="7"]');
  checkbox.focus();
  get("#torrent-modal-files").scrollTop = 90;

  for (let done = 10; done <= 50; done += 10) {
    tick(done);
    assert.equal(get('[data-tfile="7"]'), checkbox);
    assert.equal(document.activeElement, checkbox);
    assert.equal(get("#torrent-modal-files").scrollTop, 90);
    assert.equal(get('[data-tfile="2"]').checked, false);
  }
  checkbox.click();
  assert.equal(get("#torrent-modal-selected").textContent, "Selected: 1 / 3 files (100 B / 300 B)");
  get("#btn-confirm-torrent").click();
  assert.deepEqual(messages, [{ cmd: "confirm_pending_torrent", selected_indices: [11] }]);
});

test("reordering and removing rows keeps the right controls and follows a new selection", async (t) => {
  const { get, update, document, messages } = await openUi(t);
  const other = torrent(9, 20);
  update({ downloads: [torrent(42, 0), other], selected_id: 42 });
  get("#btn-toggle-details").click();
  const card = get('[data-select-id="42"]');
  const skip = get('[data-file-idx="7"]');

  update({ downloads: [other, torrent(42, 10, [file(7, 10), file(2)])], selected_id: 42 });
  assert.equal(get(".dl-card").dataset.selectId, "9");
  assert.equal(get(".dl-card.selected"), card);
  assert.equal(get("#inspector-body [data-file-idx]"), skip);

  const reduced = torrent(42, 20, [file(7, 20)]);
  update({ downloads: [other, reduced], selected_id: 42 });
  assert.equal(document.querySelector('[data-file-idx="2"]'), null);
  assert.equal(get('[data-file-idx="7"]'), skip);
  skip.click();

  update({ downloads: [other, reduced], selected_id: 9 });
  assert.equal(card.classList.contains("selected"), false);
  assert.equal(get(".dl-card.selected").dataset.selectId, "9");
  assert.equal(get(".insp-title").textContent, other.name);
  get('[data-file-idx="7"]').click();
  update({ downloads: [other], selected_id: 9 });
  assert.equal(document.querySelector('[data-select-id="42"]'), null);
  assert.deepEqual(messages, [
    { cmd: "toggle_torrent_file", id: 42, file_index: 7, download: false },
    { cmd: "toggle_torrent_file", id: 9, file_index: 7, download: false },
  ]);
});
