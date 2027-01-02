const api = globalThis.browser ?? globalThis.chrome;
const HOST_NAME = "com.rustorrent.host";
const MENU_ID = "rustorrent-download-link";
const MAX_PENDING_PROMPTS = 32;

const pendingPrompts = new Map();
let promptCounter = 0;

function isSupportedLink(url) {
  if (typeof url !== "string") return false;
  const lower = url.trim().toLowerCase();
  return lower.startsWith("https://") || lower.startsWith("magnet:?");
}

function isHttpDownloadUrl(url) {
  if (typeof url !== "string") return false;
  const lower = url.trim().toLowerCase();
  return lower.startsWith("https://") || lower.startsWith("http://");
}

function sendNative(payload, onResponse) {
  let done = false;
  const finish = (value) => {
    if (done) return;
    done = true;
    onResponse?.(value);
  };
  try {
    const maybePromise = api.runtime.sendNativeMessage(HOST_NAME, payload, (response) => {
      const err = api.runtime.lastError;
      if (err) {
        console.error("BioTorrent native messaging error:", err.message);
        finish(null);
        return;
      }
      if (response && !response.ok) {
        console.error("BioTorrent rejected link:", response.message);
      }
      finish(response ?? null);
    });
    if (maybePromise && typeof maybePromise.then === "function") {
      maybePromise.then(
        (response) => {
          if (response && !response.ok) {
            console.error("BioTorrent rejected link:", response.message);
          }
          finish(response ?? null);
        },
        (err) => {
          console.error("BioTorrent native messaging error:", err);
          finish(null);
        }
      );
    }
  } catch (err) {
    console.error("Failed to contact BioTorrent native host:", err);
    finish(null);
  }
}

function safeDisplayInfo(item, rawUrl) {
  let host = "unknown site";
  let fallbackName = "download";
  try {
    const parsed = new URL(rawUrl);
    if (parsed.hostname) host = parsed.hostname;
    const base = parsed.pathname.split("/").findLast(Boolean);
    if (base) fallbackName = decodeURIComponent(base);
  } catch {
    // Keep generic labels when URL parsing or percent-decoding fails.
  }
  const rawName = typeof item?.filename === "string" && item.filename.trim()
    ? item.filename.trim().split(/[/\\]/).pop()
    : fallbackName;
  return { name: rawName || "download", host };
}

function resumeDownload(downloadId) {
  try {
    const maybePromise = api.downloads?.resume?.(downloadId);
    if (maybePromise && typeof maybePromise.catch === "function") {
      maybePromise.catch(() => {
        // Download may already be complete or removed by the browser.
      });
    }
  } catch {
    // Download may already be complete or removed by the browser.
  }
}

function handOffDownloadToBioTorrent(entry) {
  let erased = false;
  const eraseOnce = () => {
    if (erased) return;
    erased = true;
    api.downloads?.erase?.({ id: entry.downloadId });
  };
  try {
    const cancelResult = api.downloads?.cancel?.(entry.downloadId, eraseOnce);
    if (cancelResult && typeof cancelResult.then === "function") {
      cancelResult.then(eraseOnce, eraseOnce);
    }
  } catch {
    // Still forward the link even if the browser already stopped the item.
  }
  const payload = { version: 1, action: "add", url: entry.url };
  if (entry.filename) payload.filename = entry.filename;
  sendNative(payload);
}

function settlePrompt(promptId, choice) {
  const entry = pendingPrompts.get(promptId);
  if (!entry) return;
  pendingPrompts.delete(promptId);
  if (choice === "biotorrent") {
    handOffDownloadToBioTorrent(entry);
  } else {
    resumeDownload(entry.downloadId);
  }
}

function openChoicePopup(entry) {
  if (!api.windows?.create || !api.runtime?.getURL) {
    settlePrompt(entry.promptId, "browser");
    return;
  }
  const query = new URLSearchParams({
    promptId: entry.promptId,
    name: entry.displayName,
    host: entry.host,
  });
  const url = api.runtime.getURL(`src/prompt.html?${query.toString()}`);
  let handled = false;
  const onCreated = (win) => {
    if (handled) return;
    handled = true;
    const err = api.runtime.lastError;
    if (err || !win) {
      settlePrompt(entry.promptId, "browser");
      return;
    }
    entry.windowId = win.id;
  };
  try {
    const maybePromise = api.windows.create(
      { url, type: "popup", width: 420, height: 220 },
      onCreated
    );
    if (maybePromise && typeof maybePromise.then === "function") {
      maybePromise.then(
        (win) => {
          if (handled) return;
          handled = true;
          if (!win) {
            settlePrompt(entry.promptId, "browser");
            return;
          }
          entry.windowId = win.id;
        },
        () => {
          if (handled) return;
          handled = true;
          settlePrompt(entry.promptId, "browser");
        }
      );
    }
  } catch {
    settlePrompt(entry.promptId, "browser");
  }
}

function downloadUrlOf(item) {
  if (typeof item?.finalUrl === "string" && item.finalUrl.trim()) {
    return item.finalUrl.trim();
  }
  if (typeof item?.url === "string") {
    return item.url.trim();
  }
  return "";
}

function handleCreatedDownload(item) {
  const rawUrl = downloadUrlOf(item);
  if (item?.id == null || !isHttpDownloadUrl(rawUrl)) {
    return;
  }
  sendNative({ version: 1, action: "ping" }, (response) => {
    if (!response?.ok || response.desktop_running !== true) {
      return;
    }
    if (pendingPrompts.size >= MAX_PENDING_PROMPTS) {
      const oldestKey = pendingPrompts.keys().next().value;
      if (oldestKey !== undefined) {
        settlePrompt(oldestKey, "browser");
      }
    }
    promptCounter += 1;
    const promptId = `${Date.now().toString(36)}-${promptCounter.toString(36)}`;
    const info = safeDisplayInfo(item, rawUrl);
    const entry = {
      promptId,
      downloadId: item.id,
      url: rawUrl,
      filename: typeof item.filename === "string" && item.filename.trim()
        ? item.filename.trim().split(/[/\\]/).pop()
        : undefined,
      displayName: info.name,
      host: info.host,
      windowId: null,
    };
    pendingPrompts.set(promptId, entry);
    try {
      const paused = api.downloads?.pause?.(item.id);
      if (paused && typeof paused.catch === "function") {
        paused.catch(() => {
          // If the download already finished before pausing, keep user safe by dropping prompt.
          pendingPrompts.delete(promptId);
        });
      }
    } catch {
      pendingPrompts.delete(promptId);
      return;
    }
    openChoicePopup(entry);
  });
}

function registerContextMenu() {
  if (!api?.contextMenus) return;
  api.contextMenus.removeAll(() => {
    api.contextMenus.create({
      id: MENU_ID,
      title: "Download with BioTorrent",
      contexts: ["link"],
      targetUrlPatterns: ["https://*/*", "magnet:*"]
    });
  });
}

api.runtime.onInstalled.addListener(registerContextMenu);
if (api.runtime.onStartup) {
  api.runtime.onStartup.addListener(registerContextMenu);
}

api.contextMenus.onClicked.addListener((info) => {
  if (info.menuItemId !== MENU_ID || !isSupportedLink(info.linkUrl)) {
    return;
  }
  sendNative({
    version: 1,
    action: "add",
    url: info.linkUrl.trim()
  });
});

if (api.downloads?.onCreated) {
  api.downloads.onCreated.addListener(handleCreatedDownload);
}

if (api.runtime.onMessage) {
  api.runtime.onMessage.addListener((message) => {
    if (message?.type === "biotorrent-prompt-choice" && typeof message.promptId === "string") {
      settlePrompt(message.promptId, message.choice);
    }
  });
}

if (api.windows?.onRemoved) {
  api.windows.onRemoved.addListener((windowId) => {
    for (const [promptId, entry] of pendingPrompts) {
      if (entry.windowId === windowId) {
        settlePrompt(promptId, "browser");
        break;
      }
    }
  });
}
