import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { download, openUi as openBaseUi, test } from "./harness.mjs";

const maxTorrentBytes = 8 * 1024 * 1024;
const magnet = "magnet:?xt=urn:btih:" + "ab".repeat(20);

async function openUi(t) {
  const ui = await openBaseUi(t);
  let requestCount = 0;
  Object.defineProperty(ui.window.crypto, "randomUUID", {
    configurable: true, writable: true, value: () => "drop-request-" + ++requestCount,
  });
  return ui;
}

function drag(ui, type, { files = [], uriList = "", text = "", types } = {}, target = ui.document) {
  const event = new ui.window.Event(type, { bubbles: true, cancelable: true });
  const dataTransfer = {
    files, types: types || (files.length ? ["Files"] : ["text/plain"]), dropEffect: "none",
    getData: (format) => format === "text/uri-list" ? uriList : format === "text/plain" ? text : "",
  };
  Object.defineProperty(event, "dataTransfer", { value: dataTransfer });
  target.dispatchEvent(event);
  return event;
}

function escape(ui) {
  ui.document.dispatchEvent(new ui.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
}

function stubReader(ui, throws = false) {
  const readers = [];
  ui.window.FileReader = class {
    readyState = 0;
    result = null;
    aborted = false;
    constructor() { readers.push(this); }
    readAsArrayBuffer(file) {
      if (throws) throw new Error("synthetic read failure");
      this.file = file;
      this.readyState = 1;
    }
    abort() { this.aborted = true; this.readyState = 2; this.onabort?.(); }
    complete(bytes) {
      this.result = new ui.window.Uint8Array(bytes).buffer;
      this.readyState = 2;
      this.onload?.();
    }
    fail() { this.readyState = 2; this.onerror?.(); }
  };
  return readers;
}

function assertOverlay(ui, visible) {
  const zone = ui.get("#drop-zone");
  assert.equal(zone.classList.contains("hidden"), !visible);
  assert.equal(zone.getAttribute("aria-hidden"), String(!visible));
}

test("drop feedback appears for file and text drags and survives nested targets", async (t) => {
  const ui = await openUi(t);
  assertOverlay(ui, false);
  const css = readFileSync(new URL("../../assets/ui/styles.css", import.meta.url), "utf8");
  assert.match(css, /\.drop-zone\s*\{[^}]*pointer-events:\s*none/s);
  const payload = { files: [{ name: "sample.torrent", size: 3 }] };
  assert.equal(drag(ui, "dragenter", payload).defaultPrevented, true);
  assertOverlay(ui, true);
  drag(ui, "dragenter", payload, ui.get("#add-input"));
  drag(ui, "dragleave", payload, ui.get("#add-input"));
  assertOverlay(ui, true);
  assert.equal(drag(ui, "dragover", payload).defaultPrevented, true);
  drag(ui, "dragleave", payload);
  assertOverlay(ui, false);
  drag(ui, "dragenter", { text: magnet });
  assertOverlay(ui, true);
  assert.deepEqual(ui.messages, []);
});

test("drop overlay resets on Escape, window blur and a completed drop", async (t) => {
  const ui = await openUi(t);
  for (const reset of [() => escape(ui), () => ui.window.dispatchEvent(new ui.window.Event("blur")),
    () => drag(ui, "drop", { text: "unsupported" })]) {
    drag(ui, "dragenter", { text: magnet });
    assertOverlay(ui, true);
    reset();
    assertOverlay(ui, false);
  }
  assert.deepEqual(ui.messages, [{ cmd: "drop_error", reason: "unsupported" }]);
});

test("leaving the window resets nested drag feedback even after unmatched enters", async (t) => {
  const ui = await openUi(t);
  drag(ui, "dragenter", { text: magnet });
  drag(ui, "dragenter", { text: magnet }, ui.get("#add-input"));
  drag(ui, "dragleave", { text: magnet }, ui.document.documentElement);
  assertOverlay(ui, false);
  drag(ui, "dragenter", { text: magnet });
  ui.document.dispatchEvent(new ui.window.Event("dragend"));
  assertOverlay(ui, false);
  assert.deepEqual(ui.messages, []);
});

for (const input of [magnet, "http://example.invalid/data.bin", "https://example.invalid/file.torrent"]) {
  test("dropping a supported plain text URI sends one drop_input for " + input.split(":")[0], async (t) => {
    const ui = await openUi(t);
    const event = drag(ui, "drop", { text: "  " + input + "\r\n" }, ui.get("#add-input"));
    assert.equal(event.defaultPrevented, true);
    assert.deepEqual(ui.messages, [{ cmd: "drop_input", input }]);
    assertOverlay(ui, false);
  });
}

test("URI list comments are ignored and the richer source is handled once", async (t) => {
  const ui = await openUi(t);
  drag(ui, "drop", { uriList: "# a browser comment\r\n\r\n" + magnet + "\r\n", text: magnet });
  assert.deepEqual(ui.messages, [{ cmd: "drop_input", input: magnet }]);
});

test("a URI-only file drop forwards its percent-encoded path unchanged", async (t) => {
  const ui = await openUi(t);
  const input = "file:///tmp/A%20%26%20B%2520%23%3F.torrent";
  drag(ui, "drop", { uriList: "# file manager\r\n" + input + "\r\n", text: input });
  assert.deepEqual(ui.messages, [{ cmd: "drop_input", input, request_id: "drop-request-1" }]);
});

test("dropped text is bounded before parsing including UTF-8 byte lengths", async (t) => {
  const ui = await openUi(t);
  ui.window.TextEncoder = TextEncoder;
  const prefix = "https://example.invalid/";
  const boundary = prefix + "a".repeat(16 * 1024 - prefix.length);
  drag(ui, "drop", { text: boundary });
  assert.deepEqual(ui.messages.splice(0), [{ cmd: "drop_input", input: boundary }]);
  for (const text of [boundary + "a", prefix + "é".repeat(8192)]) {
    drag(ui, "drop", { text });
    assert.deepEqual(ui.messages.splice(0), [{ cmd: "drop_error", reason: "too_large" }]);
  }
  ui.window.TextEncoder = undefined;
  drag(ui, "drop", { text: boundary + "a" });
  assert.deepEqual(ui.messages, [{ cmd: "drop_error", reason: "too_large" }]);
});

test("unsupported files and text prevent navigation and use fixed error reasons", async (t) => {
  const ui = await openUi(t);
  for (const payload of [{ files: [{ name: "private-name.txt", size: 3 }] },
    { text: "javascript:alert(1)" }, { text: "ftp://example.invalid/a" }, { text: "data:text/plain,synthetic" }, { text: "" }]) {
    assert.equal(drag(ui, "dragover", payload).defaultPrevented, true);
    assert.equal(drag(ui, "drop", payload).defaultPrevented, true);
    assert.deepEqual(ui.messages.splice(0), [{ cmd: "drop_error", reason: "unsupported" }]);
  }
  const error = "Drop a .torrent file, magnet URI, or HTTP/HTTPS URL.";
  for (let i = 0; i < 5; i++) {
    ui.update({ last_error: error, downloads: [download({ bytes_done: i * 100 })] });
    assert.equal(ui.get("#banner-toast").textContent, error);
    assert.equal(ui.get("#banner-toast").classList.contains("error"), true);
  }
});

test("multiple files and distinct URI list entries reject the whole drop", async (t) => {
  const ui = await openUi(t);
  const readers = stubReader(ui);
  for (const payload of [{ files: [{ name: "a.torrent", size: 1 }, { name: "b.torrent", size: 1 }] },
    { uriList: "https://example.invalid/a\nhttps://example.invalid/b" }]) {
    drag(ui, "drop", payload);
    assert.deepEqual(ui.messages.splice(0), [{ cmd: "drop_error", reason: "too_many" }]);
  }
  assert.equal(readers.length, 0);
});

test("one torrent file sends its original name and byte values once despite text metadata", async (t) => {
  const ui = await openUi(t);
  const readers = stubReader(ui);
  const file = new ui.window.File([new ui.window.Uint8Array([0, 128, 255])], "A & B.TORRENT");
  drag(ui, "drop", { files: [file], uriList: "file:///tmp/A%20%26%20B.TORRENT", text: "file:///tmp/A%20%26%20B.TORRENT" }, ui.get("#add-input"));
  assert.equal(readers.length, 1);
  assert.equal(readers[0].file, file);
  assert.deepEqual(ui.messages, []);
  readers[0].complete([0, 128, 255]);
  assert.deepEqual(ui.messages, [{ cmd: "drop_torrent", name: file.name, bytes: [0, 128, 255], request_id: "drop-request-1" }]);
});

test("the bundled FileReader reads a real File into the torrent byte command", async (t) => {
  const ui = await openUi(t);
  const OriginalReader = ui.window.FileReader;
  const completed = new Promise((resolve) => {
    ui.window.FileReader = class extends OriginalReader {
      constructor() { super(); this.addEventListener("loadend", resolve, { once: true }); }
    };
  });
  const file = new ui.window.File([new ui.window.Uint8Array([100, 0, 255, 101])], "synthetic.torrent");
  drag(ui, "drop", { files: [file] });
  await completed;
  assert.deepEqual(ui.messages, [{ cmd: "drop_torrent", name: file.name, bytes: [100, 0, 255, 101], request_id: "drop-request-1" }]);
});

test("torrent byte limits reject empty and oversized files before allocating a reader", async (t) => {
  const ui = await openUi(t);
  const readers = stubReader(ui);
  for (const [size, reason] of [[0, "unsupported"], [maxTorrentBytes + 1, "too_large"]]) {
    drag(ui, "drop", { files: [{ name: "sample.torrent", size }] });
    assert.deepEqual(ui.messages.splice(0), [{ cmd: "drop_error", reason }]);
  }
  assert.equal(readers.length, 0);
  for (const size of [1, maxTorrentBytes]) {
    drag(ui, "drop", { files: [{ name: "sample.torrent", size }] });
    assert.equal(readers.at(-1).readyState, 1);
    escape(ui);
    assert.equal(readers.at(-1).aborted, true);
  }
  assert.deepEqual(ui.messages, []);
});

test("file reader failures report read_failed and allow a later attempt", async (t) => {
  const ui = await openUi(t);
  const readers = stubReader(ui);
  const payload = { files: [{ name: "sample.torrent", size: 3 }] };
  drag(ui, "drop", payload);
  readers[0].fail();
  assert.deepEqual(ui.messages.splice(0), [{ cmd: "drop_error", reason: "read_failed" }]);
  drag(ui, "drop", payload);
  readers[1].complete([1, 2, 3]);
  assert.deepEqual(ui.messages, [{ cmd: "drop_torrent", name: "sample.torrent", bytes: [1, 2, 3], request_id: "drop-request-1" }]);
});

test("completed reads still validate their binary result and byte bound", async (t) => {
  const ui = await openUi(t);
  const readers = stubReader(ui);
  for (const [size, reason] of [[null, "read_failed"], [0, "read_failed"], [maxTorrentBytes + 1, "too_large"]]) {
    drag(ui, "drop", { files: [{ name: "sample.torrent", size: 1 }] });
    readers.at(-1).result = size === null ? null : new ui.window.ArrayBuffer(size);
    readers.at(-1).onload();
    assert.deepEqual(ui.messages.splice(0), [{ cmd: "drop_error", reason }]);
  }
});

test("a synchronous FileReader exception reports read_failed", async (t) => {
  const ui = await openUi(t);
  stubReader(ui, true);
  drag(ui, "drop", { files: [{ name: "sample.torrent", size: 1 }] });
  assert.deepEqual(ui.messages, [{ cmd: "drop_error", reason: "read_failed" }]);
});

test("only one asynchronous file read runs and Escape ignores its stale completion", async (t) => {
  const ui = await openUi(t);
  const readers = stubReader(ui);
  const payload = { files: [{ name: "sample.torrent", size: 3 }] };
  drag(ui, "drop", payload);
  const staleLoad = readers[0].onload;
  drag(ui, "drop", payload);
  assert.equal(readers.length, 1);
  assert.deepEqual(ui.messages.splice(0), [{ cmd: "drop_error", reason: "too_many" }]);
  escape(ui);
  assert.equal(readers[0].aborted, true);
  readers[0].result = new ui.window.Uint8Array([9, 9, 9]).buffer;
  staleLoad();
  assert.deepEqual(ui.messages, []);
  drag(ui, "drop", payload);
  readers[1].complete([1, 2, 3]);
  assert.deepEqual(ui.messages, [{ cmd: "drop_torrent", name: "sample.torrent", bytes: [1, 2, 3], request_id: "drop-request-1" }]);
});

test("Escape cancels a sent torrent before the pending snapshot arrives", async (t) => {
  const ui = await openUi(t);
  const readers = stubReader(ui);
  ui.update();
  drag(ui, "drop", { files: [{ name: "sample.torrent", size: 1 }] });
  readers[0].complete([1]);
  for (let i = 0; i < 3; i++) ui.update();
  escape(ui);
  escape(ui);
  assert.deepEqual(ui.messages, [{ cmd: "drop_torrent", name: "sample.torrent", bytes: [1], request_id: "drop-request-1" },
    { cmd: "cancel_pending_torrent" }]);
});

test("Escape cancels a URI-only torrent file before the pending snapshot arrives", async (t) => {
  const ui = await openUi(t);
  const input = "file:///tmp/A%20B.torrent";
  drag(ui, "drop", { uriList: input });
  for (let i = 0; i < 3; i++) ui.update();
  escape(ui);
  escape(ui);
  assert.deepEqual(ui.messages, [{ cmd: "drop_input", input, request_id: "drop-request-1" }, { cmd: "cancel_pending_torrent" }]);
});

for (const failure of ["Could not inspect dropped torrent metadata.", "Could not read the dropped torrent file."]) {
  test("a valid drop can retry after the backend reports " + failure, async (t) => {
    const ui = await openUi(t);
    const readers = stubReader(ui);
    drag(ui, "drop", { files: [{ name: "invalid.torrent", size: 1 }] });
    readers[0].complete([0]);
    ui.update({ drop_import_pending: true, drop_request_id: "drop-request-1" });
    ui.update({ drop_import_pending: false, drop_request_id: "drop-request-1", last_error: failure });
    drag(ui, "drop", { files: [{ name: "valid.torrent", size: 1 }] });
    assert.equal(readers.length, 2);
    readers[1].complete([1]);
    assert.deepEqual(ui.messages, [{ cmd: "drop_torrent", name: "invalid.torrent", bytes: [0], request_id: "drop-request-1" },
      { cmd: "drop_torrent", name: "valid.torrent", bytes: [1], request_id: "drop-request-2" }]);
  });
}

test("an immediate backend rejection releases the local awaiting guard", async (t) => {
  const ui = await openUi(t);
  const rejected = "file://remote.invalid/sample.torrent";
  drag(ui, "drop", { uriList: rejected });
  ui.update({ drop_import_pending: false, drop_request_id: "drop-request-1", last_error: "The dropped file URI is unsupported." });
  const input = "file:///tmp/valid.torrent";
  drag(ui, "drop", { uriList: input });
  assert.deepEqual(ui.messages, [{ cmd: "drop_input", input: rejected, request_id: "drop-request-1" },
    { cmd: "drop_input", input, request_id: "drop-request-2" }]);
});

test("an older error cannot acknowledge a new file drop or allow duplicate imports", async (t) => {
  const ui = await openUi(t);
  const readers = stubReader(ui);
  const input = "file:///tmp/current.torrent";
  drag(ui, "drop", { uriList: input });
  ui.messages.splice(0);
  for (let i = 0; i < 3; i++) {
    ui.update({ drop_request_id: "earlier-request", drop_import_pending: false, last_error: "An older unrelated error." });
  }
  drag(ui, "drop", { files: [{ name: "duplicate.torrent", size: 1 }] });
  drag(ui, "drop", { uriList: input });
  assert.equal(readers.length, 0);
  escape(ui);
  assert.deepEqual(ui.messages, [{ cmd: "drop_error", reason: "too_many" },
    { cmd: "drop_error", reason: "too_many" }, { cmd: "cancel_pending_torrent" }]);
});

test("only the matching request acknowledgement releases a retried file drop", async (t) => {
  const ui = await openUi(t);
  const first = "file:///tmp/first.torrent";
  const second = "file:///tmp/second.torrent";
  drag(ui, "drop", { uriList: first });
  ui.update({ drop_request_id: "drop-request-1", last_error: "Could not inspect the first file." });
  drag(ui, "drop", { uriList: second });
  ui.update({ drop_request_id: "drop-request-1", last_error: "Could not inspect the first file." });
  escape(ui);
  assert.deepEqual(ui.messages, [{ cmd: "drop_input", input: first, request_id: "drop-request-1" },
    { cmd: "drop_input", input: second, request_id: "drop-request-2" }, { cmd: "cancel_pending_torrent" }]);
});

test("file byte and URI commands receive distinct bounded request IDs", async (t) => {
  const ui = await openUi(t);
  const readers = stubReader(ui);
  drag(ui, "drop", { uriList: "file:///tmp/first.torrent" });
  const first = ui.messages[0].request_id;
  assert.equal(first, "drop-request-1");
  ui.update({ drop_request_id: first, last_error: "Synthetic validation error." });
  drag(ui, "drop", { files: [{ name: "second.torrent", size: 1 }] });
  readers[0].complete([1]);
  const second = ui.messages[1].request_id;
  assert.equal(second, "drop-request-2");
  assert.ok(first.length <= 64 && second.length <= 64);
});

for (const [availability, randomUUID] of Object.entries({
  missing: undefined,
  throwing: () => { throw new Error("Unavailable UUID"); },
  oversized: () => "x".repeat(65),
  empty: () => "",
})) {
  test("request IDs fall back to a timestamp and counter when UUID is " + availability, async (t) => {
    const ui = await openUi(t);
    ui.window.crypto.randomUUID = randomUUID;
    ui.window.Date.now = () => 1700000000000;
    const input = "file:///tmp/fallback.torrent";
    drag(ui, "drop", { uriList: input });
    const first = ui.messages[0].request_id;
    assert.match(first, /^[a-z0-9]+-1$/);
    ui.update({ drop_request_id: first, last_error: "Synthetic validation error." });
    drag(ui, "drop", { uriList: input });
    const second = ui.messages[1].request_id;
    assert.match(second, /^[a-z0-9]+-2$/);
    assert.notEqual(second, first);
    assert.ok(first.length <= 64 && second.length <= 64);
  });
}

test("idle snapshots keep the awaiting guard until the server acknowledges the import", async (t) => {
  const ui = await openUi(t);
  const input = "file:///tmp/sample.torrent";
  drag(ui, "drop", { uriList: input });
  for (let i = 0; i < 3; i++) ui.update({ drop_import_pending: false });
  drag(ui, "drop", { uriList: input });
  assert.deepEqual(ui.messages.splice(0), [{ cmd: "drop_input", input, request_id: "drop-request-1" }, { cmd: "drop_error", reason: "too_many" }]);
  ui.update({ drop_import_pending: true, drop_request_id: "drop-request-1" });
  ui.update({ drop_import_pending: false, drop_request_id: "drop-request-1" });
  drag(ui, "drop", { uriList: input });
  assert.deepEqual(ui.messages, [{ cmd: "drop_input", input, request_id: "drop-request-2" }]);
});

test("the server pending flag blocks new files and Escape cancels its import", async (t) => {
  const ui = await openUi(t);
  const readers = stubReader(ui);
  ui.update({ drop_import_pending: true });
  drag(ui, "drop", { files: [{ name: "other.torrent", size: 1 }] });
  drag(ui, "drop", { uriList: "file:///tmp/other.torrent" });
  escape(ui);
  assert.equal(readers.length, 0);
  assert.deepEqual(ui.messages, [{ cmd: "drop_error", reason: "too_many" },
    { cmd: "drop_error", reason: "too_many" }, { cmd: "cancel_pending_torrent" }]);
});

test("canceled server imports keep the guard until cleanup finishes", async (t) => {
  const ui = await openUi(t);
  const input = "file:///tmp/sample.torrent";
  drag(ui, "drop", { uriList: input });
  ui.update({ drop_import_pending: true, drop_request_id: "drop-request-1" });
  escape(ui);
  ui.update({ drop_import_pending: true });
  drag(ui, "drop", { uriList: input });
  ui.update({ drop_import_pending: false });
  drag(ui, "drop", { uriList: input });
  assert.deepEqual(ui.messages, [{ cmd: "drop_input", input, request_id: "drop-request-1" }, { cmd: "cancel_pending_torrent" },
    { cmd: "drop_error", reason: "too_many" }, { cmd: "drop_input", input, request_id: "drop-request-2" }]);
});

for (const initial of ["bytes", "URI"]) {
  test("a pending " + initial + " drop rejects repeated files before the preview arrives", async (t) => {
    const ui = await openUi(t);
    const readers = stubReader(ui);
    const input = "file:///tmp/sample.torrent";
    const payload = { files: [{ name: "sample.torrent", size: 1 }] };
    if (initial === "bytes") {
      drag(ui, "drop", payload);
      readers[0].complete([1]);
    } else {
      drag(ui, "drop", { uriList: input });
    }
    const started = ui.messages.splice(0);
    for (let i = 0; i < 3; i++) ui.update();
    drag(ui, "drop", payload);
    drag(ui, "drop", { uriList: input });
    assert.equal(readers.length, initial === "bytes" ? 1 : 0);
    assert.deepEqual(ui.messages, [{ cmd: "drop_error", reason: "too_many" }, { cmd: "drop_error", reason: "too_many" }]);
    assert.deepEqual(started, initial === "bytes"
      ? [{ cmd: "drop_torrent", name: "sample.torrent", bytes: [1], request_id: "drop-request-1" }]
      : [{ cmd: "drop_input", input, request_id: "drop-request-1" }]);
  });
}

test("an open preview rejects new file drops while preserving its unsent choices", async (t) => {
  const ui = await openUi(t);
  const readers = stubReader(ui);
  const pending_torrent = { path: "/tmp/current.torrent", name: "Current", info_hash: "c".repeat(40), total_bytes: 30,
    files: [{ index: 2, relative_path: "a.bin", length_bytes: 10, selected: true },
      { index: 7, relative_path: "b.bin", length_bytes: 20, selected: true }] };
  ui.update({ pending_torrent });
  ui.get('[data-tfile="2"]').click();
  const checkbox = ui.get('[data-tfile="7"]');
  checkbox.focus();
  ui.get("#torrent-modal-files").scrollTop = 90;
  drag(ui, "drop", { files: [{ name: "other.torrent", size: 1 }] });
  drag(ui, "drop", { uriList: "file:///tmp/other.torrent" });
  ui.update({ pending_torrent });
  assert.equal(readers.length, 0);
  assert.equal(ui.get('[data-tfile="7"]'), checkbox);
  assert.equal(ui.document.activeElement, checkbox);
  assert.equal(ui.get('[data-tfile="2"]').checked, false);
  assert.equal(ui.get("#torrent-modal-files").scrollTop, 90);
  assert.deepEqual(ui.messages, [{ cmd: "drop_error", reason: "too_many" }, { cmd: "drop_error", reason: "too_many" }]);
});

test("drag feedback preserves drafts, focus, selections, scroll and status controls across ticks", async (t) => {
  const ui = await openUi(t);
  const preview = { path: "/tmp/sample.torrent", name: "Sample", info_hash: "b".repeat(40), total_bytes: 30,
    files: [{ index: 2, relative_path: "a.bin", length_bytes: 10, selected: true },
      { index: 7, relative_path: "b.bin", length_bytes: 20, selected: true }] };
  const state = { pending_torrent: preview, selected_id: 1 };
  ui.update({ ...state, downloads: [download()] });
  ui.get('[data-tfile="2"]').click();
  ui.get("#torrent-modal-files").scrollTop = 90;
  ui.get("#view-downloads").scrollTop = 70;
  ui.get("#btn-open-add").click();
  const input = ui.get("#add-input");
  input.value = "https://example.invalid/unfinished";
  input.setSelectionRange(3, 9);
  const statuses = ["Downloading", "Checking", "Queued", "Paused", "Stopped", "Failed", "Completed"];
  for (const status of statuses) {
    drag(ui, "dragenter", { text: magnet });
    ui.update({ ...state, downloads: [download({ status })] });
    ui.window.__biotorrentProgress(ui.window.JSON.parse(JSON.stringify({
      downloads: [], file_updates: [], active_listen_port: null, total_download_bps: 200,
    })));
    assert.equal(ui.get("#add-input"), input);
    assert.equal(ui.document.activeElement, input);
    assert.equal(input.value, "https://example.invalid/unfinished");
    assert.deepEqual([input.selectionStart, input.selectionEnd], [3, 9]);
    assert.equal(ui.get('[data-tfile="2"]').checked, false);
    assert.equal(ui.get("#torrent-modal-files").scrollTop, 90);
    assert.equal(ui.get("#view-downloads").scrollTop, 70);
    assert.equal(ui.get("#btn-pause-all").disabled, !["Downloading", "Checking", "Queued"].includes(status));
    assert.equal(ui.get("#btn-resume-all").disabled, !["Paused", "Queued"].includes(status));
    drag(ui, "dragleave", { text: magnet });
  }
  assert.deepEqual(ui.messages, []);
});
