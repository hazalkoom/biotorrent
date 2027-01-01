import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { Script } from "node:vm";
import { JSDOM, VirtualConsole } from "jsdom";
import { test as nodeTest } from "node:test";

const html = readFileSync(new URL("../../assets/ui/index.html", import.meta.url), "utf8");
const scriptNames = ["format.js", "drop.js", "views.js", "modals.js", "app.js"];
// Execute only these fixed repository sources in jsdom's isolated context with resource loading off.
// Test payloads never become script text. Each filename preserves real-source V8 attribution.
const scripts = scriptNames.map((name) => {
  const scriptPath = new URL(`../../assets/ui/${name}`, import.meta.url);
  return new Script(readFileSync(scriptPath, "utf8"), { filename: fileURLToPath(scriptPath) }); // NOSONAR — reviewed S1523 test-only execution of a fixed, trusted source.
});

export function download(fields = {}) {
  return {
    id: 1, name: "Sample", kind: "Http", status: "Downloading", is_seeding: false,
    bytes_done: 0, bytes_total: 1024, full_bytes: null, selected_bytes: null,
    progress_percent: 0, speed_bps: 0, upload_bps: 0, peers: 0, eta_label: "4s",
    size_label: "0 B / 1.0 KB", priority: "Normal", has_source: true,
    artwork_url: "artwork/1?v=0", category: "Generic", files: [], ...fields,
  };
}

function snapshot(fields) {
  const downloads = fields.downloads ?? [];
  const count = (...statuses) => downloads.filter((d) => statuses.includes(d.status)).length;
  return {
    theme: "dark", active_section: "all", search_query: "", selected_id: null, downloads,
    counts: {
      all: downloads.length, active: count("Downloading", "Checking"), queued: count("Queued"),
      paused: count("Paused"), completed: count("Completed"), seeding: downloads.filter((d) => d.is_seeding).length,
    },
    total_download_bps: 0, total_upload_bps: 0, total_peers: 0, month_downloaded_bytes: 0,
    quota_warning: null, speed_history: [], last_error: null, status_message: null,
    revealed_source_url: null, pending_torrent: null, drop_import_pending: false, drop_request_id: null,
    artwork_picker: null, artwork_revisions: {},
    save_dir: "/downloads", auto_fetch_artwork: false, tmdb_configured: false,
    rate_limit_bps: null, upload_limit_bps: null, max_concurrent: 3, monthly_limit_bytes: null,
    auto_pause_on_limit: true, seeding_policy: "stop_on_completion", schedules: [],
    network_policy: { kill_switch_enabled: false, required_interface: null,
      proxy_url_redacted: null, disable_dht_on_proxy: true },
    connection_config: { http_connections: 4, listen_port: 51413, enable_upnp: false,
      enable_utp: true, peer_limit: 100, allow_upload_and_seeding: false, active_listen_port: null },
    detected_interfaces: [], os_paths: { db_path: "/sample.db" }, ...fields,
  };
}

// The discovery loop checks that each imported module registers at least one case.
let registeredTests = 0;
export function registeredTestCount() {
  return registeredTests;
}

// Bound each case independently of dependency loading and suite startup.
export function test(name, body) {
  registeredTests += 1;
  return nodeTest(name, { timeout: 15000 }, body);
}

// Load only the bundled frontend. jsdom does not load external resources by default.
export async function openUi(t) {
  const messages = [];
  const errors = [];
  const virtualConsole = new VirtualConsole();
  virtualConsole.on("jsdomError", (error) => errors.push(error.cause ?? error));
  const dom = new JSDOM(html, { runScripts: "outside-only", virtualConsole });
  const { window } = dom;
  const { document } = window;
  t.after(() => {
    window.close();
    if (errors.length) throw new AggregateError(errors, errors[0].message);
  });
  window.ipc = { postMessage: (json) => messages.push(JSON.parse(json)) };
  const ready = new Promise((resolve) => document.addEventListener("DOMContentLoaded", resolve, { once: true }));
  const context = dom.getInternalVMContext();
  for (const script of scripts) script.runInContext(context);
  await ready;
  assert.deepEqual(messages.splice(0), [{ cmd: "get_state" }]);
  function get(selector) {
    const element = document.querySelector(selector);
    assert.ok(element, 'Missing element ' + selector);
    return element;
  }
  function update(fields = {}) {
    // A real IPC delivery creates new objects even when all field values match.
    window.__biotorrentUpdate(window.JSON.parse(JSON.stringify(snapshot(fields))));
  }
  return { window, document, get, update, messages };
}
