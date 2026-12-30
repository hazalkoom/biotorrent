import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { Script, createContext } from "node:vm";
import { test } from "./harness.mjs";

const source = new URL("../../browser-extension/src/background.js", import.meta.url);
const background = new Script(readFileSync(source, "utf8"), { filename: fileURLToPath(source) });

function openExtension({ useBrowser = false, startupSupported = true, sendMessage } = {}) {
  const listeners = {};
  const menus = [];
  const sent = [];
  const errors = [];
  let removedMenus = 0;
  const api = {
    runtime: {
      onInstalled: { addListener: (listener) => { listeners.installed = listener; } },
      sendNativeMessage(host, payload, callback) {
        sent.push({ host, payload: JSON.parse(JSON.stringify(payload)) });
        return sendMessage?.(callback, api);
      },
    },
    contextMenus: {
      removeAll(callback) { removedMenus += 1; callback(); },
      create: (menu) => menus.push(JSON.parse(JSON.stringify(menu))),
      onClicked: { addListener: (listener) => { listeners.clicked = listener; } },
    },
  };
  if (startupSupported) {
    api.runtime.onStartup = { addListener: (listener) => { listeners.startup = listener; } };
  }
  background.runInContext(createContext({
    [useBrowser ? "browser" : "chrome"]: api,
    console: { error: (...args) => errors.push(args) },
  }));
  return {
    listeners, menus, sent, errors,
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
