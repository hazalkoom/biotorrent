import assert from "node:assert/strict";
import { test } from "node:test";
import { download, openUi } from "./harness.mjs";

const torrent = {
  path: "/tmp/samples.torrent",
  name: "Samples",
  info_hash: "a".repeat(40),
  total_bytes: 3072,
  files: [
    { index: 2, relative_path: "A & B.txt", length_bytes: 512, selected: true },
    { index: 7, relative_path: "notes.txt", length_bytes: 1024, selected: false },
    { index: 12, relative_path: "data.bin", length_bytes: 1536, selected: true },
  ],
};

function assertSelection(get, indices, summary) {
  const checked = get("#torrent-modal-files").querySelectorAll("input:checked");
  assert.deepEqual(Array.from(checked, (input) => Number(input.dataset.tfile)), indices);
  assert.equal(get("#torrent-modal-selected").textContent, summary);
}

test("torrent preview totals selected bytes and confirms file indices across ticks", async (t) => {
  const { get, update, messages } = await openUi(t);
  const state = { downloads: [download()], selected_id: 1, pending_torrent: torrent };
  update(state);
  assert.equal(get("#modal-torrent").classList.contains("hidden"), false);
  assert.equal(get("#torrent-modal-title").textContent, torrent.name);
  assert.equal(get("#torrent-modal-meta").textContent, `Info Hash: ${torrent.info_hash} · Full size: 3.0 KB`);
  assert.equal(get("#torrent-modal-files .path").textContent, "A & B.txt");
  assertSelection(get, [2, 12], "Selected: 2 / 3 files (2.0 KB / 3.0 KB)");

  get('[data-tfile="12"]').click();
  assertSelection(get, [2], "Selected: 1 / 3 files (512 B / 3.0 KB)");
  get('[data-tfile="7"]').click();
  update({ ...state, downloads: [download({ bytes_done: 256 })] });
  assertSelection(get, [2, 7], "Selected: 2 / 3 files (1.5 KB / 3.0 KB)");
  get("#btn-confirm-torrent").click();
  assert.deepEqual(messages, [{ cmd: "confirm_pending_torrent", selected_indices: [2, 7] }]);
});

test("torrent Select None survives a validation error and Select All restores every file", async (t) => {
  const { get, update, messages } = await openUi(t);
  update({ pending_torrent: torrent });
  get("#btn-torrent-none").click();
  assertSelection(get, [], "Selected: 0 / 3 files (0 B / 3.0 KB)");
  get("#btn-confirm-torrent").click();
  assert.deepEqual(messages, [{ cmd: "confirm_pending_torrent", selected_indices: [] }]);

  // DesktopApp keeps the preview open when the selection is empty.
  const error = "Select at least one file to download.";
  update({ pending_torrent: torrent, last_error: error });
  assert.equal(get("#banner-toast").textContent, error);
  assert.equal(get("#modal-torrent").classList.contains("hidden"), false);
  assertSelection(get, [], "Selected: 0 / 3 files (0 B / 3.0 KB)");
  get("#btn-torrent-all").click();
  assertSelection(get, [2, 7, 12], "Selected: 3 / 3 files (3.0 KB / 3.0 KB)");
  get("#btn-confirm-torrent").click();
  assert.deepEqual(messages.slice(1), [{ cmd: "confirm_pending_torrent", selected_indices: [2, 7, 12] }]);
});

test("switching hashes and reopening a canceled torrent discard local edits", async (t) => {
  const { get, update, messages } = await openUi(t);
  update({ pending_torrent: torrent });
  get("#btn-torrent-none").click();
  const other = {
    path: "/tmp/other.torrent",
    name: "Other",
    info_hash: "b".repeat(40),
    total_bytes: 32,
    files: [{ index: 7, relative_path: "other.txt", length_bytes: 32, selected: true }],
  };
  update({ pending_torrent: other });
  assertSelection(get, [7], "Selected: 1 / 1 files (32 B / 32 B)");
  get('[data-tfile="7"]').click();
  get("#btn-cancel-torrent").click();
  assert.deepEqual(messages, [{ cmd: "cancel_pending_torrent" }]);
  update({ pending_torrent: null });
  assert.equal(get("#modal-torrent").classList.contains("hidden"), true);
  update({ pending_torrent: other });
  assertSelection(get, [7], "Selected: 1 / 1 files (32 B / 32 B)");
});

const picker = { download_id: 17, query: "Sample Film", category: "auto", loading: false, candidates: [] };
const film = download({ id: picker.download_id, name: picker.query });

test("Change Cover opens an artwork search with loading and empty states", async (t) => {
  const { get, update, messages } = await openUi(t);
  const state = { downloads: [film], selected_id: film.id };
  update(state);
  assert.equal(get("#modal-artwork").classList.contains("hidden"), true);
  get("#btn-toggle-details").click();
  get("#btn-insp-pick-art").click();
  assert.deepEqual(messages, [{ cmd: "search_artwork", id: 17, query: film.name, category: "auto" }]);

  update({ ...state, artwork_picker: { ...picker, loading: true } });
  assert.equal(get("#modal-artwork").classList.contains("hidden"), false);
  assert.equal(get("#artwork-query").value, film.name);
  assert.equal(get("#artwork-category").value, "auto");
  assert.match(get("#artwork-grid").textContent, /Searching/);
  update({ ...state, artwork_picker: picker });
  assert.match(get("#artwork-grid").textContent, /No matches found/);
  assert.equal(get("#artwork-grid").querySelectorAll("button").length, 0);

  get("#artwork-query").value = "  Sample 2025  ";
  get("#artwork-category").value = "movie";
  get("#btn-search-artwork").click();
  assert.deepEqual(messages.slice(1), [
    { cmd: "search_artwork", id: 17, query: "Sample 2025", category: "movie" },
  ]);
});

test("artwork search and choosing a result target the picker download after selection changes", async (t) => {
  const { get, update, messages, window } = await openUi(t);
  const state = { downloads: [download(), film], selected_id: 1 };
  const showPicker = { ...picker, category: "show" };
  update({ ...state, selected_id: film.id, artwork_picker: showPicker });
  update({ ...state, artwork_picker: showPicker });
  assert.equal(get("#artwork-category").value, "show");
  const input = get("#artwork-query");
  input.focus();
  input.value = "Sample Series";
  input.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
  assert.deepEqual(messages, [{ cmd: "search_artwork", id: 17, query: "Sample Series", category: "show" }]);

  const candidates = [
    { title: "First", source: "Catalog", year: null, image_url: "https://art.invalid/1.png" },
    { title: "A & B <Series>", source: "Catalog", year: "2025", image_url: "https://art.invalid/2.png?a=1&b=2" },
  ];
  update({ ...state, artwork_picker: { ...showPicker, query: input.value, candidates } });
  const options = get("#artwork-grid").querySelectorAll("button.artwork-option");
  assert.equal(options.length, 2);
  assert.equal(options[0].querySelector(".artwork-option-sub").textContent, "Catalog");
  assert.equal(options[1].querySelector(".artwork-option-title").textContent, candidates[1].title);
  assert.equal(options[1].querySelector(".artwork-option-sub").textContent, "Catalog · 2025");
  assert.equal(options[1].querySelector("img").getAttribute("src"), candidates[1].image_url);
  options[1].click();
  assert.deepEqual(messages.slice(1), [
    { cmd: "apply_artwork_url", id: 17, image_url: candidates[1].image_url },
  ]);
  update({ ...state, artwork_picker: null });
  assert.equal(get("#modal-artwork").classList.contains("hidden"), true);
});

test("local artwork and cancel send only the requested commands", async (t) => {
  const { get, update, messages } = await openUi(t);
  const state = { downloads: [download(), film], selected_id: 1 };
  update({ ...state, artwork_picker: picker });
  get("#btn-local-artwork").click();
  get("#btn-cancel-artwork").click();
  assert.deepEqual(messages, [{ cmd: "pick_local_artwork", id: 17 }, { cmd: "close_artwork_picker" }]);
  update({ ...state, artwork_picker: null });
  assert.equal(get("#modal-artwork").classList.contains("hidden"), true);
});
