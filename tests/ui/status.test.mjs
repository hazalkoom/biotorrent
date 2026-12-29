import assert from "node:assert/strict";
import { test } from "node:test";
import { download, openUi } from "./harness.mjs";

function inspectorMetrics(get) {
  const items = get("#inspector-body .insp-grid").querySelectorAll(".metric-item");
  return Object.fromEntries(Array.from(items, (item) => [
    item.querySelector(".metric-lbl").textContent.trim(),
    item.querySelector(".metric-val").textContent.trim(),
  ]));
}

function assertIdle(get, label, downloaded) {
  assert.equal(get(".dl-card .status-tag").textContent, label);
  assert.doesNotMatch(get(".dl-card .dl-metrics").textContent, /\/s|left/);
  assert.equal(get("#inspector-body .status-pill").textContent, label);
  assert.deepEqual(inspectorMetrics(get), { Status: label, Downloaded: downloaded });
}

// Deliberately keep the previous tick's rates and ETA when changing status.
const telemetry = { speed_bps: 128, upload_bps: 64, eta_label: "4s" };

for (const status of ["Queued", "Paused", "Stopped", "Failed"]) {
  test(`${status} hides stale transfer metrics on the card and in the inspector`, async (t) => {
    const { get, update } = await openUi(t);
    const task = download({ ...telemetry, bytes_done: 512 });
    update({ downloads: [task], selected_id: 1 });
    update({ downloads: [{ ...task, status }], selected_id: 1 });

    assertIdle(get, status, "512 B");
    assert.equal(get(".dl-card [data-toggle-id]").title, "Resume");
    assert.equal(get("#btn-insp-toggle").textContent, "Resume");
    assert.equal(get("#btn-insp-stop").disabled, status === "Stopped" || status === "Failed");
  });
}

test("Checking uses the full checksum size and blocks Stop until downloading", async (t) => {
  const { get, update, messages } = await openUi(t);
  const task = download({
    ...telemetry,
    kind: "Torrent",
    full_bytes: 4096,
    selected_bytes: 1024,
    bytes_total: 1024,
    progress_percent: 50,
  });
  const checking = {
    ...task,
    status: "Checking",
    bytes_done: 2048,
    size_label: "Checked 2.0 KB / 4.0 KB",
  };
  update({ selected_id: 1, downloads: [checking] });

  assert.equal(get(".dl-card .status-tag").textContent, "Checking");
  assert.equal(get(".dl-card .dl-pct").textContent, "Checking 50.0%");
  assert.equal(get(".dl-card .size-hl").textContent, "Checked 2.0 KB / 4.0 KB");
  assert.doesNotMatch(get(".dl-card .dl-metrics").textContent, /\/s|left/);
  assert.equal(get("#inspector-body .status-pill").textContent, "Checking");
  assert.deepEqual(inspectorMetrics(get), { Status: "Checking", Checksum: "2.0 KB / 4.0 KB" });
  get("#btn-toggle-details").click();
  assert.equal(get("#btn-insp-stop").disabled, true);
  get("#btn-insp-stop").click();
  assert.deepEqual(messages, []);

  const size = "512 B / 1.0 KB selected (4.0 KB total)";
  update({ selected_id: 1, downloads: [{ ...task, bytes_done: 512, size_label: size }] });
  assert.equal(get(".dl-card .dl-pct").textContent, "50.0%");
  assert.equal(get(".dl-card .size-hl").textContent, size);
  assert.equal(get(".dl-card .speed-hl").textContent, "↓ 128 B/s");
  assert.equal(get(".dl-card .up-hl").textContent, "↑ 64 B/s");
  assert.match(get(".dl-card .dl-metrics").textContent, /4s left/);
  assert.equal(get("#inspector-body .status-pill").textContent, "Downloading");
  assert.deepEqual(inspectorMetrics(get), {
    Download: "128 B/s", Upload: "64 B/s", Left: "4s", Downloaded: "512 B",
  });
  assert.equal(get("#btn-insp-stop").disabled, false);
});

test("Seeding shows upload only and Finished clears both rates and seeding controls", async (t) => {
  const { get, update, document, messages } = await openUi(t);
  const task = download({
    ...telemetry,
    kind: "Torrent",
    status: "Completed",
    bytes_done: 4096,
    bytes_total: 4096,
    progress_percent: 100,
    size_label: "4.0 KB / 4.0 KB",
  });
  update({ selected_id: 1, downloads: [{ ...task, is_seeding: true }] });
  assert.equal(get(".dl-card .status-tag").textContent, "Seeding");
  assert.equal(get(".dl-card .up-hl").textContent, "↑ 64 B/s");
  assert.equal(document.querySelector(".dl-card .speed-hl"), null);
  assert.doesNotMatch(get(".dl-card .dl-metrics").textContent, /↓|left/);
  assert.equal(get("#inspector-body .status-pill").textContent, "Seeding");
  assert.deepEqual(inspectorMetrics(get), { Status: "Seeding", Upload: "64 B/s", Downloaded: "4.0 KB" });
  assert.equal(get("#btn-insp-stop").disabled, false);
  get(".dl-card [data-stop-id]").click();
  assert.deepEqual(messages, [{ cmd: "stop", id: 1 }]);

  for (const rates of [telemetry, { speed_bps: 0, upload_bps: 0 }]) {
    update({ selected_id: 1, downloads: [{ ...task, ...rates, is_seeding: false }] });
    assertIdle(get, "Finished", "4.0 KB");
  }
  assert.equal(document.querySelector(".dl-card [data-stop-id], .dl-card [data-toggle-id]"), null);
  assert.equal(document.querySelector("#btn-insp-toggle"), null);
  assert.equal(get("#btn-insp-stop").disabled, true);
});
