const api = globalThis.browser ?? globalThis.chrome;
const params = new URLSearchParams(globalThis.location?.search ?? "");
const promptId = params.get("promptId") || "";
const fileName = params.get("name") || "this file";
const fileHost = params.get("host") || "this site";

const nameEl = document.getElementById("file-name");
const hostEl = document.getElementById("file-host");
if (nameEl) nameEl.textContent = fileName;
if (hostEl) hostEl.textContent = fileHost;

function choose(choice) {
  const finish = () => globalThis.close?.();
  try {
    const maybePromise = api.runtime.sendMessage(
      { type: "biotorrent-prompt-choice", promptId, choice },
      finish
    );
    if (maybePromise && typeof maybePromise.then === "function") {
      maybePromise.then(finish, finish);
    }
  } catch {
    // Closing without blocking ensures the background script can resume safely.
    finish();
  }
}

document.getElementById("btn-biotorrent")?.addEventListener("click", () => choose("biotorrent"));
document.getElementById("btn-browser")?.addEventListener("click", () => choose("browser"));
