import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { Script, createContext } from "node:vm";
import { test } from "./harness.mjs";

const source = new URL("../../browser-extension/src/background.js", import.meta.url);
const background = new Script(readFileSync(source, "utf8"), { filename: fileURLToPath(source) });

function openExtension({
  useBrowser = false,
  startupSupported = true,
  sendMessage,
  windowsCreate,
  includeDownloads = true,
  includeWindows = true,
} = {}) {
  const listeners = {};
  const menus = [];
  const sent = [];
  const errors = [];
  const paused = [];
  const resumed = [];
  const canceled = [];
  const erased = [];
  const popups = [];
  let removedMenus = 0;
  let nextWindowId = 100;
  const api = {
    runtime: {
      onInstalled: { addListener: (listener) => { listeners.installed = listener; } },
      onMessage: { addListener: (listener) => { listeners.message = listener; } },
      getURL: (path) => `ext://biotorrent/${path}`,
      sendNativeMessage(host, payload, callback) {
        sent.push({ host, payload: JSON.parse(JSON.stringify(payload)) });
        return sendMessage?.(callback, api, payload);
      },
    },
    contextMenus: {
      removeAll(callback) { removedMenus += 1; callback(); },
      create: (menu) => menus.push(JSON.parse(JSON.stringify(menu))),
      onClicked: { addListener: (listener) => { listeners.clicked = listener; } },
    },
  };
  if (includeDownloads) {
    api.downloads = {
      onCreated: { addListener: (listener) => { listeners.downloadCreated = listener; } },
      pause: (id) => { paused.push(id); return Promise.resolve(); },
      resume: (id) => { resumed.push(id); return Promise.resolve(); },
      cancel: (id, cb) => { canceled.push(id); cb?.(); return Promise.resolve(); },
      erase: (query) => { erased.push(JSON.parse(JSON.stringify(query))); return Promise.resolve(); },
    };
  }
  if (includeWindows) {
    api.windows = {
      onRemoved: { addListener: (listener) => { listeners.windowRemoved = listener; } },
      create(opts, cb) {
        popups.push(opts);
        if (windowsCreate) return windowsCreate(opts, cb, api);
        const win = { id: nextWindowId++ };
        cb?.(win);
        return useBrowser ? Promise.resolve(win) : undefined;
      },
    };
  }
  if (startupSupported) {
    api.runtime.onStartup = { addListener: (listener) => { listeners.startup = listener; } };
  }
  background.runInContext(createContext({
    [useBrowser ? "browser" : "chrome"]: api,
    console: { error: (...args) => errors.push(args) },
    URL,
    URLSearchParams,
    Date,
  }));
  return {
    listeners, menus, sent, errors, paused, resumed, canceled, erased, popups,
    removedMenus: () => removedMenus,
    click: (linkUrl, menuItemId = "rustorrent-download-link") => listeners.clicked({ linkUrl, menuItemId }),
  };
}

test("extension installation and startup replace the menu without submitting downloads", () => {
  const extension = openExtension();
  extension.listeners.installed();
  extension.listeners.startup();
  assert.equal(extension.removedMenus(), 2);
  assert.equal(extension.menus.length, 2);
  assert.deepEqual(extension.menus[0], {
    id: "rustorrent-download-link", title: "Download with BioTorrent",
    contexts: ["link"], targetUrlPatterns: ["https://*/*", "magnet:*"],
  });
  assert.deepEqual(extension.sent, []);
});

test("extension supports an API without the optional startup event", () => {
  const extension = openExtension({ startupSupported: false });
  extension.listeners.installed();
  assert.equal(extension.menus.length, 1);
  assert.equal(extension.listeners.startup, undefined);
  assert.deepEqual(extension.sent, []);
});

test("both extension APIs send trimmed HTTPS and magnet links as versioned native requests", () => {
  for (const useBrowser of [false, true]) {
    const extension = openExtension({ useBrowser });
    for (const url of ["https://example.invalid/archive.bin", "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"]) {
      extension.click(`  ${url} \n`);
      assert.deepEqual(extension.sent.at(-1), {
        host: "com.rustorrent.host", payload: { version: 1, action: "add", url },
      });
    }
    assert.equal(extension.sent.length, 2);
    assert.deepEqual(extension.errors, []);
  }
});

test("unsupported links and unrelated menu clicks never contact the native host", () => {
  const extension = openExtension();
  for (const value of [undefined, null, 123, {}, "", "http://example.invalid/file",
    "file:///tmp/private", "javascript:alert(1)", "data:text/plain,payload", "ftp://example.invalid/file"]) {
    extension.click(value);
  }
  extension.click("https://example.invalid/file", "another-menu");
  assert.deepEqual(extension.sent, []);
  assert.deepEqual(extension.errors, []);
});

test("callback native transport errors are reported without escaping the listener", () => {
  const extension = openExtension({ sendMessage(callback, api) {
    api.runtime.lastError = { message: "host unavailable" };
    callback();
    delete api.runtime.lastError;
  } });
  extension.click("https://example.invalid/file");
  assert.deepEqual(extension.errors, [["BioTorrent native messaging error:", "host unavailable"]]);
});

test("callback native rejection and success responses are handled separately", () => {
  for (const ok of [false, true]) {
    const extension = openExtension({ sendMessage(callback) { callback({ ok, message: "rejected" }); } });
    extension.click("https://example.invalid/file");
    assert.deepEqual(extension.errors, ok ? [] : [["BioTorrent rejected link:", "rejected"]]);
    assert.equal(extension.sent.length, 1);
  }
});

test("promise native responses handle both acceptance and application rejection", async () => {
  for (const ok of [false, true]) {
    const extension = openExtension({ useBrowser: true,
      sendMessage: () => Promise.resolve({ ok, message: "rejected" }) });
    extension.click("https://example.invalid/file");
    await Promise.resolve();
    assert.deepEqual(extension.errors, ok ? [] : [["BioTorrent rejected link:", "rejected"]]);
    assert.equal(extension.sent.length, 1);
  }
});

test("promise rejection is observed without an unhandled rejection", async () => {
  const failure = new Error("host disconnected");
  const extension = openExtension({ useBrowser: true, sendMessage: () => Promise.reject(failure) });
  extension.click("https://example.invalid/file");
  await Promise.resolve();
  assert.deepEqual(extension.errors, [["BioTorrent native messaging error:", failure]]);
});

test("synchronous native transport failure is contained", () => {
  const failure = new Error("no native host registration");
  const extension = openExtension({ sendMessage() { throw failure; } });
  extension.click("https://example.invalid/file");
  assert.deepEqual(extension.errors, [["Failed to contact BioTorrent native host:", failure]]);
});

test("download prompt hands off to BioTorrent or resumes browser download when desktop runs", async () => {
  const extension = openExtension({
    sendMessage(callback, _api, payload) {
      if (payload.action === "ping") callback({ ok: true, desktop_running: true, message: "ok" });
      else callback({ ok: true, id: 7, message: "queued" });
    },
  });

  extension.listeners.downloadCreated({
    id: 10,
    url: "https://cdn.example.invalid/archive.tar.gz?token=secret",
    filename: "/tmp/archive.tar.gz",
  });
  assert.deepEqual(extension.sent[0], { host: "com.rustorrent.host", payload: { version: 1, action: "ping" } });
  assert.deepEqual(extension.paused, [10]);
  assert.equal(extension.popups.length, 1);
  assert.ok(!extension.popups[0].url.includes("token=secret"));
  const promptId1 = new URL(extension.popups[0].url).searchParams.get("promptId");
  extension.listeners.message({ type: "biotorrent-prompt-choice", promptId: promptId1, choice: "biotorrent" });
  await Promise.resolve();
  assert.deepEqual(extension.canceled, [10]);
  assert.deepEqual(extension.erased, [{ id: 10 }]);
  assert.deepEqual(extension.sent[1], {
    host: "com.rustorrent.host",
    payload: {
      version: 1,
      action: "add",
      url: "https://cdn.example.invalid/archive.tar.gz?token=secret",
      filename: "archive.tar.gz",
    },
  });

  extension.listeners.downloadCreated({ id: 11, url: "http://example.invalid/file.zip" });
  const promptId2 = new URL(extension.popups[1].url).searchParams.get("promptId");
  extension.listeners.message({ type: "biotorrent-prompt-choice", promptId: promptId2, choice: "browser" });
  assert.deepEqual(extension.resumed, [11]);
  assert.equal(extension.sent.length, 3);
});

test("download interception stays out of the way when desktop is closed or scheme is unsupported", () => {
  const closed = openExtension({
    sendMessage(callback) { callback({ ok: true, desktop_running: false, message: "not running" }); },
  });
  closed.listeners.downloadCreated({ id: 1, url: "https://example.invalid/a.bin" });
  closed.listeners.downloadCreated({ id: 2, url: "blob:https://example.invalid/123" });
  closed.listeners.downloadCreated({ id: 3, url: "data:text/plain,abc" });
  closed.listeners.downloadCreated({ id: null, url: "https://example.invalid/b.bin" });
  assert.deepEqual(closed.paused, []);
  assert.deepEqual(closed.popups, []);
  assert.equal(closed.sent.length, 1);
});

test("closing prompt window or failing to create popup resumes the browser download", () => {
  const closedWindow = openExtension({
    sendMessage(callback) { callback({ ok: true, desktop_running: true, message: "ok" }); },
  });
  closedWindow.listeners.downloadCreated({ id: 21, url: "https://example.invalid/c.bin" });
  closedWindow.listeners.windowRemoved(100);
  assert.deepEqual(closedWindow.resumed, [21]);

  const noPopup = openExtension({
    sendMessage(callback) { callback({ ok: true, desktop_running: true, message: "ok" }); },
    windowsCreate() { throw new Error("blocked"); },
  });
  noPopup.listeners.downloadCreated({ id: 22, url: "https://example.invalid/d.bin" });
  assert.deepEqual(noPopup.resumed, [22]);

  const noWindowsApi = openExtension({
    includeWindows: false,
    sendMessage(callback) { callback({ ok: true, desktop_running: true, message: "ok" }); },
  });
  noWindowsApi.listeners.downloadCreated({ id: 23, url: "https://example.invalid/e.bin" });
  assert.deepEqual(noWindowsApi.resumed, [23]);
});

test("pending prompt map is bounded and resumes oldest entry on overflow", () => {
  const extension = openExtension({
    sendMessage(callback) { callback({ ok: true, desktop_running: true, message: "ok" }); },
  });
  for (let i = 1; i <= 33; i += 1) {
    extension.listeners.downloadCreated({ id: i, url: `https://example.invalid/file-${i}.bin` });
  }
  assert.deepEqual(extension.resumed, [1]);
});
