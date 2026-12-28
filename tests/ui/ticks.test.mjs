import assert from "node:assert/strict";
import { test } from "node:test";
import { download, openUi } from "./harness.mjs";

// Deliver the desktop's 200 ms snapshots synchronously so tests need no clock.
function startTransfer({ update, get }, section = "all", fields = {}) {
  let bytes = 0;
  function tick() {
    bytes += 100;
    update({
      ...fields,
      active_section: section,
      selected_id: 1,
      downloads: [download({ bytes_done: bytes, bytes_total: 1000, progress_percent: bytes / 10 })],
      month_downloaded_bytes: bytes,
    });
    assert.equal(get("#sidebar-quota").textContent, `Usage: ${bytes} B`);
  }
  tick();
  return tick;
}

function edit({ get, window }, selector, value) {
  const input = get(selector);
  input.focus();
  input.value = value;
  input.dispatchEvent(new window.Event("input", { bubbles: true }));
  return input;
}

function checkTextDraft(ui, selector, value, tick) {
  const input = edit(ui, selector, value);
  input.setSelectionRange(1, 4);
  for (let i = 0; i < 5; i++) {
    tick();
    assert.equal(ui.get(selector), input);
    assert.equal(ui.document.activeElement, input);
    assert.equal(input.value, value);
    assert.deepEqual([input.selectionStart, input.selectionEnd], [1, 4]);
  }
}

for (const [selector, draft] of [
  ["#save-dir-input", "/tmp/in progress"],
  ["#tmdb-token-input", "synthetic-draft"],
  ["#ks-iface", "tunnel0"],
  ["#ks-proxy", "http://proxy.invalid:8080"],
]) {
  test(`Settings keeps the text and selection in ${selector} across ticks`, async (t) => {
    const ui = await openUi(t);
    const tick = startTransfer(ui, "settings");
    checkTextDraft(ui, selector, draft, tick);
    assert.deepEqual(ui.messages, []);
  });
}

test("connection pills, port and checkboxes survive ticks and save together", async (t) => {
  const ui = await openUi(t);
  const { document, get, messages } = ui;
  const tick = startTransfer(ui, "settings");
  get('[data-http-conn="8"]').click();
  get('[data-peer-limit="200"]').click();
  tick();
  get("#chk-upnp").click();
  get("#chk-utp").click();
  get("#chk-allow-upload").click();
  const port = edit(ui, "#listen-port-input", "43210");
  for (let i = 0; i < 5; i++) {
    tick();
    assert.equal(document.activeElement, port);
    assert.equal(get("#listen-port-input").value, "43210");
    assert.equal(get("[data-http-conn].active").dataset.httpConn, "8");
    assert.equal(get("[data-peer-limit].active").dataset.peerLimit, "200");
  }
  assert.deepEqual(messages, []);
  get("#btn-save-conn").click();
  assert.deepEqual(messages, [{
    cmd: "save_connection_config",
    http_connections: 8,
    listen_port: 43210,
    enable_upnp: true,
    enable_utp: false,
    peer_limit: 200,
    allow_upload_and_seeding: true,
  }]);
});

test("quota usage advances while the draft limit and auto-pause survive until Apply", async (t) => {
  const ui = await openUi(t);
  const { document, get, messages } = ui;
  const tick = startTransfer(ui, "quota", { auto_pause_on_limit: false });
  get("#quota-autopause").click();
  const limit = edit(ui, "#quota-mb", "128");
  for (let i = 0; i < 5; i++) {
    tick();
    assert.equal(document.activeElement, limit);
    assert.equal(get("#quota-mb").value, "128");
    assert.equal(get("#quota-autopause").checked, true);
  }
  assert.match(get("#view-quota").textContent, /Monthly Usage:\s*600 B/);
  assert.deepEqual(messages, []);
  get("#btn-save-quota").click();
  assert.deepEqual(messages, [{
    cmd: "set_quota_policy", monthly_limit_bytes: 128 * 1024 * 1024, auto_pause_on_limit: true,
  }]);
});

test("focused search keeps its text and selection when snapshots lag behind typing", async (t) => {
  const ui = await openUi(t);
  const tick = startTransfer(ui);
  checkTextDraft(ui, "#search-input", "sample", tick);
  assert.deepEqual(ui.messages, [{ cmd: "set_search", query: "sample" }]);
});

test("Add Download keeps its draft and selection until submission", async (t) => {
  const ui = await openUi(t);
  const tick = startTransfer(ui);
  const input = "https://example.invalid/sample.bin";
  ui.get("#btn-open-add").click();
  checkTextDraft(ui, "#add-input", input, tick);
  assert.equal(ui.get("#modal-add").classList.contains("hidden"), false);
  assert.deepEqual(ui.messages, []);
  ui.get("#btn-submit-add").click();
  assert.deepEqual(ui.messages, [{ cmd: "add_download", input, kind: "http" }]);
});

test("artwork search keeps its selection and unsent category across ticks", async (t) => {
  const ui = await openUi(t);
  const { get, window, messages } = ui;
  const tick = startTransfer(ui, "all", {
    artwork_picker: { download_id: 1, query: "Sample", category: "auto", loading: false, candidates: [] },
  });
  const category = get("#artwork-category");
  category.value = "movie";
  category.dispatchEvent(new window.Event("change", { bubbles: true }));
  checkTextDraft(ui, "#artwork-query", "Sample 2020", tick);
  category.focus();
  tick();
  assert.equal(ui.document.activeElement, category);
  assert.equal(get("#artwork-query").value, "Sample 2020");
  assert.equal(get("#modal-artwork").classList.contains("hidden"), false);
  assert.equal(get("#artwork-category").value, "movie");
  assert.deepEqual(messages, []);
  get("#btn-search-artwork").click();
  assert.deepEqual(messages, [{ cmd: "search_artwork", id: 1, query: "Sample 2020", category: "movie" }]);
});
