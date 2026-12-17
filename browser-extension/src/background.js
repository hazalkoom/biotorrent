const api = globalThis.browser ?? globalThis.chrome;
const HOST_NAME = "com.rustorrent.host";
const MENU_ID = "rustorrent-download-link";

function isSupportedLink(url) {
  if (typeof url !== "string") return false;
  const lower = url.trim().toLowerCase();
  return (
    lower.startsWith("http://") ||
    lower.startsWith("https://") ||
    lower.startsWith("magnet:?")
  );
}

function registerContextMenu() {
  if (!api?.contextMenus) return;
  api.contextMenus.removeAll(() => {
    api.contextMenus.create({
      id: MENU_ID,
      title: "Download with Rustorrent",
      contexts: ["link"],
      targetUrlPatterns: ["http://*/*", "https://*/*", "magnet:*"]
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
  const payload = {
    version: 1,
    action: "add",
    url: info.linkUrl.trim()
  };

  try {
    const maybePromise = api.runtime.sendNativeMessage(HOST_NAME, payload, (response) => {
      const err = api.runtime.lastError;
      if (err) {
        console.error("Rustorrent native messaging error:", err.message);
        return;
      }
      if (response && !response.ok) {
        console.error("Rustorrent rejected link:", response.message);
      }
    });
    if (maybePromise && typeof maybePromise.then === "function") {
      maybePromise.then(
        (response) => {
          if (response && !response.ok) {
            console.error("Rustorrent rejected link:", response.message);
          }
        },
        (err) => {
          console.error("Rustorrent native messaging error:", err);
        }
      );
    }
  } catch (err) {
    console.error("Failed to contact Rustorrent native host:", err);
  }
});
