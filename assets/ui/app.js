(function () {
  "use strict";

  let state = null;
  let addKind = "http";
  let detailsExpanded = false;
  let heroHidden = false;
  let removeTargetId = null;
  let pendingSelected = new Set();
  let lastPendingHash = null;
  const maxDroppedTorrentBytes = 8 * 1024 * 1024;
  const maxDroppedInputBytes = 16 * 1024;
  let dragDepth = 0;
  let dropReader = null;
  let awaitingDropRequestId = null;
  let dropRequestCounter = 0;

  function send(cmd) {
    if (window.ipc && typeof window.ipc.postMessage === "function") {
      window.ipc.postMessage(JSON.stringify(cmd));
    }
  }

  function setDropZone(visible) {
    const zone = document.getElementById("drop-zone");
    zone.classList.toggle("hidden", !visible);
    zone.setAttribute("aria-hidden", String(!visible));
  }

  function resetDropZone() {
    dragDepth = 0;
    setDropZone(false);
  }

  function dropError(reason) {
    send({ cmd: "drop_error", reason });
  }

  function createDropRequestId() {
    dropRequestCounter += 1;
    const fallback = Date.now().toString(36) + "-" + dropRequestCounter.toString(36);
    if (typeof window.crypto?.randomUUID !== "function") return fallback;
    try {
      const id = window.crypto.randomUUID();
      return typeof id === "string" && id.length > 0 && id.length <= 64 ? id : fallback;
    } catch (_err) {
      return fallback;
    }
  }

  function sendTorrentDrop(command) {
    awaitingDropRequestId = createDropRequestId();
    send({ ...command, request_id: awaitingDropRequestId });
  }

  function hasPendingTorrentDrop() {
    return dropReader !== null || awaitingDropRequestId !== null || Boolean(state?.drop_import_pending || state?.pending_torrent);
  }

  function readDroppedTorrent(file) {
    if (!file.name.toLowerCase().endsWith(".torrent") || file.size < 1) {
      dropError("unsupported");
      return;
    }
    if (file.size > maxDroppedTorrentBytes) {
      dropError("too_large");
      return;
    }
    if (hasPendingTorrentDrop()) {
      dropError("too_many");
      return;
    }
    const reader = new FileReader();
    dropReader = reader;
    const failed = () => {
      if (dropReader !== reader) return;
      dropReader = null;
      dropError("read_failed");
    };
    reader.onerror = failed;
    reader.onabort = failed;
    reader.onload = () => {
      // Escape detaches the reader before aborting. A late event cannot reopen a preview.
      if (dropReader !== reader) return;
      if (!(reader.result instanceof ArrayBuffer)) return failed();
      dropReader = null;
      const bytes = new Uint8Array(reader.result);
      if (!bytes.length) return dropError("read_failed");
      if (bytes.length > maxDroppedTorrentBytes) return dropError("too_large");
      sendTorrentDrop({ cmd: "drop_torrent", name: file.name, bytes: Array.from(bytes) });
    };
    try {
      reader.readAsArrayBuffer(file);
    } catch (_err) {
      failed();
    }
  }

  function handleDrop(event) {
    event.preventDefault();
    resetDropZone();
    const transfer = event.dataTransfer;
    if (!transfer) return dropError("unsupported");
    // Desktop file managers can include a URI list for the same File object.
    if (transfer.files.length > 1) return dropError("too_many");
    if (transfer.files.length === 1) return readDroppedTorrent(transfer.files[0]);
    const raw = transfer.getData("text/uri-list") || transfer.getData("text/plain");
    if (raw.length > maxDroppedInputBytes || (typeof TextEncoder !== "undefined"
      && new TextEncoder().encode(raw).length > maxDroppedInputBytes)) return dropError("too_large");
    const inputs = raw.split(/\r?\n/).map((line) => line.trim()).filter((line) => line && !line.startsWith("#"));
    if (inputs.length > 1) return dropError("too_many");
    if (inputs.length !== 1 || !/^(magnet:\?|https?:\/\/|file:)/i.test(inputs[0])) return dropError("unsupported");
    if (/^file:/i.test(inputs[0])) {
      if (hasPendingTorrentDrop()) return dropError("too_many");
      return sendTorrentDrop({ cmd: "drop_input", input: inputs[0] });
    }
    send({ cmd: "drop_input", input: inputs[0] });
  }

  function wireDropControls() {
    document.addEventListener("dragenter", (event) => {
      event.preventDefault();
      if (!event.dataTransfer) return;
      dragDepth += 1;
      setDropZone(true);
    });
    document.addEventListener("dragover", (event) => {
      event.preventDefault();
      if (event.dataTransfer) event.dataTransfer.dropEffect = "copy";
    });
    document.addEventListener("dragleave", (event) => {
      event.preventDefault();
      if (event.target === document.documentElement && !event.relatedTarget) return resetDropZone();
      dragDepth = Math.max(0, dragDepth - 1);
      if (!dragDepth) resetDropZone();
    });
    document.addEventListener("drop", handleDrop);
    document.addEventListener("dragend", resetDropZone);
    window.addEventListener("blur", resetDropZone);
  }

  function esc(value) {
    return String(value ?? "")
      .replaceAll("&", "&amp;")
      .replaceAll("<", "&lt;")
      .replaceAll(">", "&gt;")
      .replaceAll('"', "&quot;")
      .replaceAll("'", "&#39;");
  }

  function formatBytes(bytes) {
    const n = Number(bytes) || 0;
    if (n < 1024) return n + " B";
    const units = ["KB", "MB", "GB", "TB"];
    let val = n / 1024;
    let i = 0;
    while (val >= 1024 && i < units.length - 1) {
      val /= 1024;
      i += 1;
    }
    return val.toFixed(1) + " " + units[i];
  }

  function renderSparkline(el, samples, gradId) {
    const w = 240;
    const h = 58;
    const data = Array.isArray(samples) && samples.length >= 2 ? samples : [0, 0, 0, 0];
    const max = Math.max(1, ...data);
    const pts = data.map((v, idx) => {
      const x = (idx / (data.length - 1)) * w;
      const y = h - 6 - (Math.max(0, v) / max) * (h - 14);
      return [x, y];
    });
    let lineD = `M ${pts[0][0].toFixed(1)} ${pts[0][1].toFixed(1)}`;
    for (let i = 1; i < pts.length; i += 1) {
      const prev = pts[i - 1];
      const cur = pts[i];
      const mx = ((prev[0] + cur[0]) / 2).toFixed(1);
      lineD += ` C ${mx} ${prev[1].toFixed(1)}, ${mx} ${cur[1].toFixed(1)}, ${cur[0].toFixed(1)} ${cur[1].toFixed(1)}`;
    }
    const areaD = `${lineD} L ${w} ${h} L 0 ${h} Z`;
    const paths = el.querySelectorAll("path");
    if (paths.length === 2) {
      if (paths[1].getAttribute("d") !== lineD) {
        paths[0].setAttribute("d", areaD);
        paths[1].setAttribute("d", lineD);
      }
      return;
    }
    el.innerHTML = `<svg viewBox="0 0 ${w} ${h}" preserveAspectRatio="none">
      <defs>
        <linearGradient id="${gradId}" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="#f97316" stop-opacity="0.45"/>
          <stop offset="100%" stop-color="#f97316" stop-opacity="0"/>
        </linearGradient>
      </defs>
      <path d="${areaD}" fill="url(#${gradId})"/>
      <path d="${lineD}" fill="none" stroke="#f97316" stroke-width="2" stroke-linecap="round"/>
    </svg>`;
  }

  function isActiveStatus(status) {
    return status === "Downloading" || status === "Checking";
  }

  function displayStatusLabel(dl) {
    if (dl.status === "Completed") {
      return dl.is_seeding === true ? "Seeding" : "Finished";
    }
    return dl.status || "Unknown";
  }

  function displayStatusClass(dl) {
    if (dl.status === "Completed" && dl.is_seeding === true) {
      return "seeding";
    }
    return statusClass(dl.status);
  }

  function setText(node, value) {
    const text = String(value ?? "");
    if (node.textContent !== text) node.textContent = text;
  }

  function cardMetrics(dl) {
    const parts = [["size-hl", dl.size_label]];
    if (dl.status === "Downloading") {
      parts.push(["speed-hl", `↓ ${formatBytes(dl.speed_bps)}/s`]);
      if (dl.kind === "Torrent" || dl.upload_bps > 0) {
        parts.push(["up-hl", `↑ ${formatBytes(dl.upload_bps)}/s`]);
      }
      parts.push(["", `${dl.eta_label} left`]);
    } else {
      const label = displayStatusLabel(dl);
      const cls = label === "Finished" ? "finished" : label.toLowerCase();
      parts.push([`status-tag ${cls}`, label]);
      if (label === "Seeding") parts.push(["up-hl", `↑ ${formatBytes(dl.upload_bps)}/s`]);
      if (label === "Checking") parts.push(["", "Verifying pieces..."]);
    }
    return parts;
  }

  function renderCardMetrics(el, dl) {
    const parts = cardMetrics(dl);
    if (el.childElementCount !== parts.length * 2 - 1) {
      el.replaceChildren();
      for (let i = 0; i < parts.length; i++) {
        if (i) {
          el.append(document.createElement("span"));
          el.lastChild.textContent = "·";
        }
        el.append(document.createElement("span"));
      }
    }
    parts.forEach(([cls, value], i) => {
      const span = el.children[i * 2];
      if (span.className !== cls) span.className = cls;
      setText(span, value);
    });
  }

  function canStopDownload(dl) {
    if (dl.status === "Checking" || dl.status === "Stopped" || dl.status === "Failed") {
      return false;
    }
    return dl.status !== "Completed" || dl.is_seeding === true;
  }

  function inspectorMetrics(dl) {
    const done = formatBytes(dl.bytes_done);
    const downloaded = ["▤", "Downloaded", done];
    const status = ["●", "Status", displayStatusLabel(dl)];
    const upload = ["↑", "Upload", formatBytes(dl.upload_bps) + "/s"];
    if (dl.status === "Checking") {
      const total = dl.full_bytes || dl.bytes_total;
      return [status, ["▤", "Checksum", total ? `${done} / ${formatBytes(total)}` : done]];
    }
    if (dl.status === "Downloading") {
      return [["↓", "Download", formatBytes(dl.speed_bps) + "/s"], upload, ["◷", "Left", dl.eta_label], downloaded];
    }
    return dl.is_seeding ? [status, upload, downloaded] : [status, downloaded];
  }

  function renderInspectorMetrics(body, dl) {
    const grid = body.querySelector(".insp-grid");
    const parts = inspectorMetrics(dl);
    while (grid.childElementCount > parts.length) grid.lastChild.remove();
    parts.forEach(([icon, label, value], i) => {
      let item = grid.children[i];
      if (!item) {
        item = document.createElement("div");
        item.className = "metric-item";
        item.innerHTML = '<span class="metric-icon"></span><div><div class="metric-val"></div><div class="metric-lbl"></div></div>';
        grid.append(item);
      }
      setText(item.querySelector(".metric-icon"), icon);
      setText(item.querySelector(".metric-lbl"), label);
      setText(item.querySelector(".metric-val"), value);
    });
    const spark = body.querySelector(".insp-spark");
    spark.classList.toggle("hidden", dl.status !== "Downloading");
    if (dl.status === "Downloading") renderSparkline(spark, state.speed_history, "inspSparkGrad");
  }

  function updateBulkActionButtons() {
    const counts = state?.counts || {};
    const canPauseAll = (counts.active || 0) + (counts.queued || 0) + (counts.seeding || 0) > 0;
    const canResumeAll = (counts.paused || 0) + (counts.queued || 0) > 0;
    const pauseBtn = document.getElementById("btn-pause-all");
    const resumeBtn = document.getElementById("btn-resume-all");
    const removeBtn = document.getElementById("btn-remove-selected");
    if (pauseBtn) pauseBtn.disabled = !canPauseAll;
    if (resumeBtn) resumeBtn.disabled = !canResumeAll;
    if (removeBtn) removeBtn.disabled = !state?.selected_id;
  }

  function statusClass(status) {
    const s = String(status || "").toLowerCase();
    if (s === "completed") return "completed";
    if (s === "paused") return "paused";
    if (s === "queued") return "queued";
    if (s === "failed") return "failed";
    if (s === "stopped") return "stopped";
    return "downloading";
  }

  function setBadge(id, value, active) {
    const el = document.getElementById(id);
    if (!el) return;
    el.textContent = String(value ?? 0);
    el.classList.toggle("muted", !active && (value ?? 0) === 0);
  }

  function renderSidebar() {
    const sec = state.active_section || "all";
    document.querySelectorAll("[data-section]").forEach((btn) => {
      btn.classList.toggle("active", btn.dataset.section === sec);
    });
    setBadge("badge-all", state.counts.all, sec === "all");
    setBadge("badge-active", state.counts.active, sec === "active");
    setBadge("badge-seeding", state.counts.seeding, sec === "seeding");
    setBadge("badge-completed", state.counts.completed, sec === "completed");

    renderSparkline(document.getElementById("sidebar-sparkline"),
      state.speed_history,
      "sideSparkGrad"
    );
    document.getElementById("sidebar-up").textContent = "↑ " + formatBytes(state.total_upload_bps) + "/s";
    document.getElementById("sidebar-down").textContent = "↓ " + formatBytes(state.total_download_bps) + "/s";
    document.getElementById("sidebar-quota").textContent = state.quota_warning
      ? "Quota: " + state.quota_warning
      : "Usage: " + formatBytes(state.month_downloaded_bytes);
  }

  function renderViews(previous) {
    const sec = state.active_section || "all";
    const isDownloads = ["all", "active", "queued", "paused", "completed", "seeding"].includes(sec);
    document.getElementById("view-downloads").classList.toggle("hidden", !isDownloads);
    document.getElementById("view-quota").classList.toggle("hidden", sec !== "quota");
    document.getElementById("view-settings").classList.toggle("hidden", sec !== "settings");
    document.getElementById("view-about").classList.toggle("hidden", sec !== "about");

    const hero = document.getElementById("hero-card");
    if (hero) hero.classList.toggle("hidden", heroHidden || sec !== "all");

    if (isDownloads) renderDownloadsList(sec);
    if (sec === "quota") renderQuotaView(previous);
    if (sec === "settings") renderSettingsView(previous);
  }

  // These maps contain only mounted nodes. Reordering is reserved for full snapshots.
  const cards = new Map();
  const fileRows = new Map();
  const downloadsById = new Map();
  const filesByDownload = new Map();
  let inspected = null;

  function reconcile(parent, nodes, items, key, create, patch) {
    const keep = new Set(items.map((item) => item[key]));
    for (const [id, node] of nodes) {
      if (!keep.has(id)) {
        node.remove();
        nodes.delete(id);
      }
    }
    let next = parent.firstElementChild;
    for (const item of items) {
      const id = item[key];
      let node = nodes.get(id);
      if (!node) {
        node = create(item);
        nodes.set(id, node);
        parent.insertBefore(node, next);
      } else if (node !== next) {
        if (parent.moveBefore) parent.moveBefore(node, next);
        else parent.insertBefore(node, next);
      }
      patch(node, item);
      next = node.nextElementSibling;
    }
  }

  function patchProgress(root, dl, checking) {
    const pct = Math.min(100, Math.max(0, Number(dl.progress_percent) || 0)).toFixed(1);
    setText(root.querySelector(".dl-pct"), `${checking ? "Checking " : ""}${pct}%`);
    root.querySelector(".progress-fill").style.width = pct + "%";
    const image = root.querySelector("img");
    if (image.getAttribute("src") !== dl.artwork_url) image.setAttribute("src", dl.artwork_url);
  }

  function createCard({ id }) {
    const card = document.createElement("div");
    card.className = "dl-card";
    card.dataset.selectId = id;
    card.innerHTML = `
      <img class="dl-thumb" alt="" />
      <div class="dl-main">
        <div class="dl-title"></div>
        <div class="dl-progress-row">
          <div class="progress-track"><div class="progress-fill"></div></div>
          <div class="dl-pct"></div>
        </div>
        <div class="dl-metrics"></div>
      </div>
      <div class="dl-controls">
        <button class="chevron-btn" title="Toggle details">⌄</button>
      </div>`;
    card.querySelector(".chevron-btn").dataset.expandId = id;
    card.onclick = (ev) => {
      if (ev.target.closest("[data-stop-id]")) return send({ cmd: "stop", id });
      const toggle = ev.target.closest("[data-toggle-id]");
      if (toggle) return send({ cmd: toggle.dataset.active === "true" ? "pause" : "start", id });
      if (ev.target.closest("[data-expand-id]")) detailsExpanded = true;
      send({ cmd: "select", id });
    };
    card.oncontextmenu = (ev) => {
      ev.preventDefault();
      send({ cmd: "select", id });
      const dl = state.downloads.find((item) => item.id === id);
      if (dl) openContextMenu(dl, ev.clientX, ev.clientY);
    };
    return card;
  }

  function patchCard(card, dl) {
    card.classList.toggle("selected", state.selected_id === dl.id);
    setText(card.querySelector(".dl-title"), dl.name);
    patchProgress(card, dl, dl.status === "Checking");
    renderCardMetrics(card.querySelector(".dl-metrics"), dl);
    const controls = card.querySelector(".dl-controls");
    let action = controls.querySelector(".circle-btn");
    if (dl.status === "Completed" && !dl.is_seeding) {
      action?.remove();
      return;
    }
    if (!action) {
      action = document.createElement("button");
      action.className = "circle-btn";
      controls.prepend(action);
    }
    if (dl.is_seeding) {
      delete action.dataset.toggleId;
      action.dataset.stopId = dl.id;
      action.title = "Stop seeding";
      setText(action, "⏹");
    } else {
      const active = isActiveStatus(dl.status);
      delete action.dataset.stopId;
      action.dataset.toggleId = dl.id;
      action.dataset.active = active;
      action.title = active ? "Pause" : "Resume";
      setText(action, active ? "⏸" : "▶");
    }
  }

  function renderDownloadsList(sec) {
    const titles = {
      all: "Active Downloads", active: "Active Downloads", queued: "Queued Downloads",
      paused: "Paused Downloads", completed: "Completed", seeding: "Seeding",
    };
    setText(document.getElementById("section-heading"), `${titles[sec]} (${state.downloads.length})`);
    updateBulkActionButtons();
    const list = document.getElementById("downloads-list");
    const empty = list.querySelector(".empty-state");
    if (!state.downloads.length) {
      if (empty) return;
      cards.clear();
      list.innerHTML = `<div class="empty-state">
        <p>No downloads here yet. Paste an HTTP/HTTPS URL, magnet link, or drop a <strong>.torrent</strong> file anywhere in this window.</p>
        <button class="accent-pill" id="btn-empty-add">Add Download</button>
      </div>`;
      document.getElementById("btn-empty-add").onclick = openAddModal;
      return;
    }
    empty?.remove();
    reconcile(list, cards, state.downloads, "id", createCard, patchCard);
  }

  function createFileRow({ index }) {
    const row = document.createElement("div");
    row.className = "file-row";
    row.innerHTML = `<div class="file-row-info">
      <div class="file-row-name"></div><div class="file-row-meta"></div>
      <div class="mini-bar"><div class="mini-bar-fill"></div></div>
    </div><button class="file-action"></button>`;
    const button = row.querySelector("button");
    button.dataset.fileIdx = index;
    button.onclick = () => send({
      cmd: "toggle_torrent_file", id: inspected.id, file_index: index, download: button.dataset.dlNext === "true",
    });
    return row;
  }

  function patchFileRow(row, file) {
    const pct = Math.min(100, Math.max(0, Number(file.progress_percent) || 0)).toFixed(0);
    setText(row.querySelector(".file-row-name"), file.relative_path);
    setText(row.querySelector(".file-row-meta"),
      `${formatBytes(file.done_bytes)} / ${formatBytes(file.length_bytes)} (${pct}%) · ${file.state}`);
    row.querySelector(".mini-bar-fill").style.width = pct + "%";
    const button = row.querySelector("button");
    button.dataset.dlNext = !file.selected;
    button.classList.toggle("dl", !file.selected);
    setText(button, file.selected ? "Skip" : "Download");
  }

  function mountInspector(body) {
    fileRows.clear();
    body.scrollTop = 0;
    body.innerHTML = `
      <div class="insp-hero">
        <img alt="" />
        <div class="insp-hero-fade"></div>
        <div class="status-pill"><span class="dot"></span><span class="status-label"></span></div>
      </div>
      <div class="insp-content">
        <div class="insp-title"></div>
        <div class="insp-progress-row">
          <div class="progress-track"><div class="progress-fill"></div></div>
          <div class="dl-pct"></div>
        </div>
        <div class="insp-grid"></div><div class="insp-spark"></div>
        <div class="insp-stats">
          <div class="insp-stat-row"><span>Peers</span><strong id="insp-peers"></strong></div>
          <div class="insp-stat-row"><span>Priority</span><strong id="insp-priority"></strong></div>
        </div>
        <button class="insp-details-btn" id="btn-toggle-details"></button>
        <div class="insp-expanded">
          <div class="ctrl-row">
            ${["Low", "Normal", "High"].map((p) => `<button class="glass-pill" data-prio="${p}">${p}</button>`).join("")}
          </div>
          <div class="ctrl-row">
            <button class="glass-pill" id="btn-insp-stop">Stop</button>
            <button class="glass-pill" id="btn-insp-pick-art">Change Cover...</button>
            <button class="glass-pill" id="btn-insp-art">Refresh Cover</button>
            <button class="danger-pill" id="btn-insp-remove">Remove</button>
          </div>
          <div class="file-summary-box">
            <div id="file-total"></div>
            <div class="accent-text" id="file-selected"></div>
            <div class="ctrl-row" style="margin-top:8px">
              <button class="accent-pill" id="btn-files-all">Download All</button>
              <button class="glass-pill" id="btn-files-none">Skip All</button>
            </div>
          </div>
          <div id="inspector-files"></div>
        </div>
      </div>`;
    document.getElementById("btn-toggle-details").onclick = () => {
      detailsExpanded = !detailsExpanded;
      updateDetails(body);
    };
    document.getElementById("btn-insp-stop").onclick = () => send({ cmd: "stop", id: inspected.id });
    document.getElementById("btn-insp-pick-art").onclick = () =>
      send({ cmd: "search_artwork", id: inspected.id, query: inspected.name, category: "auto" });
    document.getElementById("btn-insp-art").onclick = () => send({ cmd: "refresh_artwork", id: inspected.id });
    document.getElementById("btn-insp-remove").onclick = () => openRemoveModal(inspected.id, inspected.name);
    body.querySelectorAll("[data-prio]").forEach((btn) => {
      btn.onclick = () => send({ cmd: "set_priority", id: inspected.id, priority: btn.dataset.prio });
    });
    document.getElementById("btn-files-all").onclick = () => send({ cmd: "set_all_torrent_files", id: inspected.id, download: true });
    document.getElementById("btn-files-none").onclick = () => send({ cmd: "set_all_torrent_files", id: inspected.id, download: false });
  }

  function updateDetails(body) {
    setText(document.getElementById("btn-toggle-details"), detailsExpanded ? "Hide Details ⌃" : "Show Details ⌄");
    body.querySelector(".insp-expanded").classList.toggle("hidden", !detailsExpanded);
  }

  function patchInspector(body, dl) {
    patchProgress(body, dl, false);
    setText(body.querySelector(".insp-title"), dl.name);
    body.querySelector(".status-pill").className = `status-pill ${displayStatusClass(dl)}`;
    setText(body.querySelector(".status-label"), displayStatusLabel(dl));
    renderInspectorMetrics(body, dl);
    setText(document.getElementById("insp-peers"), dl.peers);
    setText(document.getElementById("insp-priority"), dl.priority);
    body.querySelectorAll("[data-prio]").forEach((button) => {
      button.classList.toggle("active", button.dataset.prio === dl.priority);
    });
    const stop = document.getElementById("btn-insp-stop");
    stop.disabled = !canStopDownload(dl);
    let toggle = document.getElementById("btn-insp-toggle");
    if (dl.status === "Completed") {
      toggle?.remove();
    } else {
      if (!toggle) {
        toggle = document.createElement("button");
        toggle.id = "btn-insp-toggle";
        toggle.className = "accent-pill";
        toggle.onclick = () => send({ cmd: isActiveStatus(inspected.status) ? "pause" : "start", id: inspected.id });
        stop.before(toggle);
      }
      setText(toggle, isActiveStatus(dl.status) ? "Pause" : "Resume");
    }
  }

  function renderInspector() {
    const empty = document.getElementById("inspector-empty");
    const body = document.getElementById("inspector-body");
    const dl = state.downloads.find((d) => d.id === state.selected_id) || state.downloads[0];
    empty.classList.toggle("hidden", !!dl);
    body.classList.toggle("hidden", !dl);
    if (!dl) {
      inspected = null;
      fileRows.clear();
      body.replaceChildren();
      return;
    }
    if (inspected?.id !== dl.id) mountInspector(body);
    inspected = dl;
    patchInspector(body, dl);
    updateDetails(body);
    const files = dl.files || [];
    body.querySelector(".file-summary-box").classList.toggle("hidden", !files.length);
    setText(document.getElementById("file-total"), `Full Torrent: ${formatBytes(dl.full_bytes)} (${files.length} files)`);
    setText(document.getElementById("file-selected"),
      `Selected to Download: ${formatBytes(dl.selected_bytes)} (${files.filter((f) => f.selected).length} files)`);
    reconcile(document.getElementById("inspector-files"), fileRows, files, "index", createFileRow, patchFileRow);
  }

  function renderQuotaView(previous) {
    const prev = previous?.active_section === "quota" ? previous : null;
    if (!prev) mountQuotaView(document.getElementById("view-quota"));
    if (prev?.month_downloaded_bytes !== state.month_downloaded_bytes) {
      document.getElementById("quota-usage").textContent = formatBytes(state.month_downloaded_bytes);
    }
    const limitMb = (bytes) => (bytes ? Math.round(bytes / (1024 * 1024)) : "");
    syncField("quota-mb", prev && limitMb(prev.monthly_limit_bytes), limitMb(state.monthly_limit_bytes));
    syncField("quota-autopause", prev?.auto_pause_on_limit, state.auto_pause_on_limit);
    syncPills("data-rate", prev?.rate_limit_bps, state.rate_limit_bps);
    syncPills("data-uprate", prev?.upload_limit_bps, state.upload_limit_bps);
    syncPills("data-conc", prev?.max_concurrent, state.max_concurrent);
    if (prev?.seeding_policy !== state.seeding_policy) {
      document.getElementById("btn-seed-always").classList.toggle("active", state.seeding_policy === "seed_until_stopped");
      document.getElementById("btn-seed-stop").classList.toggle("active", state.seeding_policy === "stop_on_completion");
    }
    if (!sameRows(prev?.schedules, state.schedules, ["id", "name", "enabled", "start", "end", "action"])) {
      renderSchedules();
    }
  }

  // A control that diverged from its last saved value holds a local draft.
  // Once the desktop echoes that draft, later changes can sync normally.
  function syncField(id, previous, next) {
    if (previous === next) return;
    const input = document.getElementById(id);
    if (input.type === "checkbox") {
      if (previous == null || input.checked === previous) input.checked = next;
    } else if (previous == null || input.value === String(previous)) {
      input.value = next;
    }
  }

  function syncPills(attribute, previous, next) {
    if (previous === next) return;
    const selected = document.querySelector(`[${attribute}].active`);
    if (previous !== undefined && selected && selected.getAttribute(attribute) !== String(previous ?? "")) return;
    document.querySelectorAll(`[${attribute}]`).forEach((button) => {
      button.classList.toggle("active", button.getAttribute(attribute) === String(next ?? ""));
    });
  }

  function sameRows(previous, next, fields) {
    if (previous === next) return true;
    if (previous?.length !== next.length) return false;
    return next.every((row, i) => fields.every((field) => row[field] === previous[i][field]));
  }

  function mountQuotaView(el) {
    el.innerHTML = `
      <div class="panel-card">
        <h3>Bandwidth &amp; Monthly Quota</h3>
        <div class="muted small">Monthly Usage: <strong id="quota-usage"></strong></div>
        <label class="field-label">Global Download Speed Limit</label>
        <div class="ctrl-row">
          ${[
            ["Unlimited", null],
            ["500 KB/s", 500 * 1024],
            ["1 MB/s", 1024 * 1024],
            ["3.5 MB/s", 3584 * 1024],
          ]
            .map(
              ([lbl, val]) =>
                `<button class="glass-pill" data-rate="${val ?? ""}">${lbl}</button>`
            )
            .join("")}
        </div>
        <label class="field-label">Global Upload Speed Limit</label>
        <div class="ctrl-row">
          ${[
            ["Unlimited", null],
            ["100 KB/s", 100 * 1024],
            ["500 KB/s", 500 * 1024],
            ["1 MB/s", 1024 * 1024],
          ]
            .map(
              ([lbl, val]) =>
                `<button class="glass-pill" data-uprate="${val ?? ""}">${lbl}</button>`
            )
            .join("")}
        </div>
        <label class="field-label">Max Concurrent Downloads</label>
        <div class="ctrl-row">
          ${[1, 2, 3, 5, 8]
            .map(
              (n) =>
                `<button class="glass-pill" data-conc="${n}">${n}</button>`
            )
            .join("")}
        </div>
        <label class="field-label" for="quota-mb">Monthly Limit (MB, empty = unlimited)</label>
        <input id="quota-mb" class="text-input" type="number" min="0" />
        <label class="checkbox-row"><input type="checkbox" id="quota-autopause" /> Auto-pause active transfers when quota is exceeded</label>
        <div class="ctrl-row">
          <button class="accent-pill" id="btn-save-quota">Apply Quota</button>
          <button class="glass-pill" id="btn-reset-quota">Reset Counters</button>
        </div>
      </div>
      <div class="panel-card">
        <h3>Schedules &amp; Seeding Policy</h3>
        <div class="ctrl-row" style="margin-bottom:10px">
          <button class="glass-pill" id="btn-seed-always">Seed Until Stopped</button>
          <button class="glass-pill" id="btn-seed-stop">Stop On Completion</button>
        </div>
        <div class="ctrl-row" style="margin-bottom:10px">
          <button class="glass-pill" data-preset="night_owl">+ Night Owl (23:00–06:00)</button>
          <button class="glass-pill" data-preset="work_hours">+ Work Hours (500 KB/s)</button>
          <button class="glass-pill" data-preset="evening_peak">+ Evening Peak (Pause)</button>
        </div>
        <div id="quota-schedules"></div>
      </div>`;

    el.querySelectorAll("[data-rate]").forEach((b) => {
      b.onclick = () => {
        const raw = b.dataset.rate;
        send({ cmd: "set_rate_limit", bytes_per_sec: raw ? Number(raw) : null });
      };
    });
    el.querySelectorAll("[data-uprate]").forEach((b) => {
      b.onclick = () => {
        const raw = b.dataset.uprate;
        send({ cmd: "set_upload_limit", bytes_per_sec: raw ? Number(raw) : null });
      };
    });
    el.querySelectorAll("[data-conc]").forEach((b) => {
      b.onclick = () => send({ cmd: "set_max_concurrent", max: Number(b.dataset.conc) });
    });
    document.getElementById("btn-save-quota").onclick = () => {
      const raw = document.getElementById("quota-mb").value.trim();
      const mb = raw ? Number(raw) * 1024 * 1024 : null;
      const auto = document.getElementById("quota-autopause").checked;
      send({ cmd: "set_quota_policy", monthly_limit_bytes: mb, auto_pause_on_limit: auto });
    };
    document.getElementById("btn-reset-quota").onclick = () => send({ cmd: "reset_quota" });
    document.getElementById("btn-seed-always").onclick = () =>
      send({ cmd: "set_seeding_policy", policy: "seed_until_stopped" });
    document.getElementById("btn-seed-stop").onclick = () =>
      send({ cmd: "set_seeding_policy", policy: "stop_on_completion" });
    el.querySelectorAll("[data-preset]").forEach((b) => {
      b.onclick = () => send({ cmd: "add_schedule_preset", preset: b.dataset.preset });
    });
  }

  function renderSchedules() {
    const el = document.getElementById("quota-schedules");
    el.innerHTML = state.schedules.length
      ? state.schedules
          .map(
            (r) => `<div class="file-row">
              <div class="file-row-info"><div class="file-row-name">${esc(r.name)} [${esc(r.start)}–${esc(r.end)}]</div><div class="file-row-meta">${r.enabled ? "Enabled" : "Disabled"} · ${esc(r.action)}</div></div>
              <button class="file-action" data-sched-toggle="${esc(r.id)}">Toggle</button>
              <button class="file-action" data-sched-rm="${esc(r.id)}">Remove</button>
            </div>`
          )
          .join("")
      : `<div class="muted small">No schedules configured.</div>`;
    el.querySelectorAll("[data-sched-toggle]").forEach((b) => {
      b.onclick = () => send({ cmd: "toggle_schedule", id: Number(b.dataset.schedToggle) });
    });
    el.querySelectorAll("[data-sched-rm]").forEach((b) => {
      b.onclick = () => send({ cmd: "remove_schedule", id: Number(b.dataset.schedRm) });
    });
  }

  function connectionConfig(snapshot) {
    return snapshot.connection_config || {
      http_connections: 4,
      listen_port: 51413,
      enable_upnp: false,
      enable_utp: true,
      peer_limit: 100,
      allow_upload_and_seeding: false,
      active_listen_port: null,
    };
  }

  function renderSettingsView(previous) {
    const prev = previous?.active_section === "settings" ? previous : null;
    if (!prev) mountSettingsView(document.getElementById("view-settings"));
    const cc = connectionConfig(state);
    const old = prev && connectionConfig(prev);
    syncPills("data-http-conn", old?.http_connections, cc.http_connections);
    syncPills("data-peer-limit", old?.peer_limit, cc.peer_limit);
    syncField("listen-port-input", old?.listen_port, cc.listen_port);
    syncField("chk-upnp", old?.enable_upnp, cc.enable_upnp);
    syncField("chk-utp", old?.enable_utp, cc.enable_utp);
    syncField("chk-allow-upload", old?.allow_upload_and_seeding, cc.allow_upload_and_seeding);
    if (old?.active_listen_port !== cc.active_listen_port) {
      const listener = document.getElementById("listen-status");
      listener.className = cc.active_listen_port ? "configured-pill" : "muted small";
      listener.textContent = cc.active_listen_port ? `● Listening on ${cc.active_listen_port}` : "(Listener idle)";
    }
    syncField("save-dir-input", prev?.save_dir, state.save_dir);
    syncField("chk-autofetch", prev?.auto_fetch_artwork, state.auto_fetch_artwork);
    if (prev?.tmdb_configured !== state.tmdb_configured) {
      document.getElementById("tmdb-status").classList.toggle("hidden", !state.tmdb_configured);
      document.getElementById("btn-clear-tmdb").classList.toggle("hidden", !state.tmdb_configured);
      document.getElementById("tmdb-token-input").placeholder = state.tmdb_configured
        ? "Saved locally — paste to replace" : "Paste TMDB Read Access Token or v3 API Key...";
    }
    if (prev?.os_paths.db_path !== state.os_paths.db_path) {
      document.getElementById("db-path").textContent = state.os_paths.db_path;
    }
    const np = state.network_policy;
    const prior = prev?.network_policy;
    syncField("chk-ks", prior?.kill_switch_enabled, np.kill_switch_enabled);
    syncField("ks-iface", prior && (prior.required_interface ?? ""), np.required_interface ?? "");
    syncField("chk-dht", prior?.disable_dht_on_proxy, np.disable_dht_on_proxy);
    if (!sameRows(prev?.detected_interfaces, state.detected_interfaces, ["name", "is_up", "is_vpn_like"])) {
      renderInterfaces();
    }
    syncProxy(prior?.proxy_url_redacted, np.proxy_url_redacted);
  }

  function renderInterfaces() {
    const row = document.getElementById("interface-row");
    row.innerHTML = state.detected_interfaces
      .map(
        (i) =>
          `<button class="glass-pill" data-iface="${esc(i.name)}">${esc(i.name)} (${i.is_up ? "UP" : "DOWN"}${i.is_vpn_like ? " VPN" : ""})</button>`
      )
      .join("");
    row.querySelectorAll("[data-iface]").forEach((button) => {
      button.onclick = () => {
        document.getElementById("ks-iface").value = button.dataset.iface;
      };
    });
  }

  function proxyUrl(value) {
    try {
      const url = new URL(value);
      if (!["http:", "https:", "socks5:", "socks5h:"].includes(url.protocol)) return null;
      return url.hostname && !url.username && !url.password ? url.href : null;
    } catch {
      return null;
    }
  }

  function syncProxy(previous, saved) {
    const proxy = document.getElementById("ks-proxy");
    if (previous !== saved) proxy.placeholder = saved || "http://127.0.0.1:8080";
    if (!proxy.dataset.submitted) return;
    const clear = document.getElementById("ks-clear-proxy");
    // A snapshot can arrive before Save is applied. Compare normalized URLs
    // because the desktop may add a trailing slash to the displayed address.
    if (clear.checked) {
      if (saved) return;
    } else {
      const submitted = proxyUrl(proxy.value.trim());
      if (!submitted || submitted !== proxyUrl(saved)) return;
    }
    delete proxy.dataset.submitted;
    clear.checked = false;
    proxy.disabled = false;
    proxy.value = "";
  }

  function mountSettingsView(el) {
    el.innerHTML = `
      <div class="panel-card">
        <h3>Speed &amp; Connection</h3>
        <label class="field-label">Parallel HTTP Connections (for large normal downloads)</label>
        <div class="ctrl-row" id="http-conn-row">
          ${[1, 2, 4, 6, 8]
            .map(
              (n) =>
                `<button class="glass-pill" data-http-conn="${n}">${n}</button>`
            )
            .join("")}
        </div>
        <label class="checkbox-row" style="margin-top:10px"><input type="checkbox" id="chk-allow-upload" /> Allow torrent uploading &amp; seeding</label>
        <div class="muted small" style="margin-bottom:10px">Off by default to save metered internet quota. Turn on if you have unlimited internet.</div>
        <label class="field-label" for="listen-port-input">Torrent Listening Port <span id="listen-status"></span></label>
        <div class="ctrl-row" style="flex-wrap:nowrap">
          <input id="listen-port-input" class="text-input" type="number" min="0" max="65535" />
        </div>
        <label class="checkbox-row"><input type="checkbox" id="chk-upnp" /> Enable UPnP port forwarding (opt-in — helps find more peers)</label>
        <label class="checkbox-row"><input type="checkbox" id="chk-utp" /> Enable uTP congestion control (TCP + uTP)</label>
        <label class="field-label">Max Peers per Torrent</label>
        <div class="ctrl-row" id="peer-limit-row">
          ${[50, 100, 200]
            .map(
              (n) =>
                `<button class="glass-pill" data-peer-limit="${n}">${n}</button>`
            )
            .join("")}
        </div>
        <div class="ctrl-row" style="margin-top:10px">
          <button class="accent-pill" id="btn-save-conn">Save Connection Settings</button>
        </div>
        <div class="muted small" style="margin-top:6px">Torrent listener, uTP, UPnP, and upload changes take effect after restarting BioTorrent.</div>
      </div>
      <div class="panel-card">
        <h3>Storage &amp; Cover Art</h3>
        <label class="field-label" for="save-dir-input">Default Downloads Folder</label>
        <div class="ctrl-row" style="flex-wrap:nowrap">
          <input id="save-dir-input" class="text-input" type="text" />
          <button class="accent-pill" id="btn-save-dir">Save</button>
        </div>
        <label class="checkbox-row"><input type="checkbox" id="chk-autofetch" /> Auto-fetch cover artwork for games, shows, anime &amp; movies</label>
        <label class="field-label" for="tmdb-token-input">TMDB API Key or Read Access Token <span id="tmdb-status" class="configured-pill hidden">● Configured</span></label>
        <div class="ctrl-row" style="flex-wrap:nowrap">
          <input id="tmdb-token-input" class="text-input" type="password" autocomplete="off" />
          <button class="accent-pill" id="btn-save-tmdb">Save</button>
          <button class="glass-pill hidden" id="btn-clear-tmdb">Clear</button>
        </div>
        <div class="muted small" style="margin-top:6px">Stored locally in SQLite only — never logged or uploaded anywhere except api.themoviedb.org.</div>
        <div class="muted small" style="margin-top:6px">Database: <span id="db-path"></span></div>
      </div>
      <div class="panel-card">
        <h3>VPN Kill-Switch &amp; Proxy Privacy</h3>
        <label class="checkbox-row"><input type="checkbox" id="chk-ks" /> Enable VPN Kill-Switch (pause/block transfers if VPN drops)</label>
        <label class="field-label" for="ks-iface">Required Interface (empty = any VPN)</label>
        <div class="ctrl-row" style="flex-wrap:nowrap">
          <input id="ks-iface" class="text-input" type="text" />
          <button class="glass-pill" id="btn-refresh-ifaces">Refresh</button>
        </div>
        <div id="interface-row" class="ctrl-row" style="margin-top:8px"></div>
        <label class="field-label" for="ks-proxy">Proxy URL (leave blank to keep the saved proxy)</label>
        <input id="ks-proxy" class="text-input" type="text" autocomplete="off" />
        <label class="checkbox-row"><input type="checkbox" id="ks-clear-proxy" /> Clear saved proxy</label>
        <label class="checkbox-row"><input type="checkbox" id="chk-dht" /> Disable BitTorrent DHT when proxy is configured</label>
        <button class="accent-pill" id="btn-save-net">Save Network Policy</button>
      </div>
      <div class="panel-card">
        <h3>OS Integration (Opt-in)</h3>
        <div class="ctrl-row">
          <button class="glass-pill" id="btn-xdg-install">Install .torrent &amp; magnet Handler</button>
          <button class="glass-pill" id="btn-autostart-on">Enable Start with OS</button>
          <button class="glass-pill" id="btn-autostart-off">Disable Start with OS</button>
        </div>
      </div>`;

    for (const attribute of ["data-http-conn", "data-peer-limit"]) {
      el.querySelectorAll(`[${attribute}]`).forEach((button) => {
        button.onclick = () => syncPills(attribute, undefined, button.getAttribute(attribute));
      });
    }
    document.getElementById("btn-save-conn").onclick = () => {
      // Keep saved values outside the presets unless the user picked a pill.
      const cc = connectionConfig(state);
      send({
        cmd: "save_connection_config",
        http_connections: Number(el.querySelector("[data-http-conn].active")?.dataset.httpConn ?? cc.http_connections),
        listen_port: Math.max(0, Math.min(65535, Number(document.getElementById("listen-port-input").value) || 0)),
        enable_upnp: document.getElementById("chk-upnp").checked,
        enable_utp: document.getElementById("chk-utp").checked,
        peer_limit: Number(el.querySelector("[data-peer-limit].active")?.dataset.peerLimit ?? cc.peer_limit),
        allow_upload_and_seeding: document.getElementById("chk-allow-upload").checked,
      });
    };
    document.getElementById("btn-save-dir").onclick = () =>
      send({ cmd: "set_save_dir", path: document.getElementById("save-dir-input").value });
    document.getElementById("chk-autofetch").onchange = (e) =>
      send({ cmd: "set_auto_fetch_artwork", enabled: e.target.checked });
    document.getElementById("btn-save-tmdb").onclick = () => {
      const val = document.getElementById("tmdb-token-input").value.trim();
      if (!val) return;
      send({ cmd: "save_tmdb_token", token: val });
      document.getElementById("tmdb-token-input").value = "";
    };
    document.getElementById("btn-clear-tmdb").onclick = () => send({ cmd: "save_tmdb_token", token: "" });
    document.getElementById("btn-refresh-ifaces").onclick = () => send({ cmd: "refresh_interfaces" });
    const proxy = document.getElementById("ks-proxy");
    const clear = document.getElementById("ks-clear-proxy");
    const editProxy = () => {
      delete proxy.dataset.submitted;
      proxy.setCustomValidity("");
      proxy.disabled = clear.checked;
    };
    proxy.oninput = editProxy;
    clear.onchange = editProxy;
    document.getElementById("btn-save-net").onclick = () => {
      const replacement = clear.checked ? "" : proxy.value.trim();
      proxy.setCustomValidity("");
      if (replacement && !proxyUrl(replacement)) {
        proxy.setCustomValidity("Enter an HTTP, HTTPS, SOCKS5 or SOCKS5H proxy URL without credentials.");
        proxy.reportValidity();
        return;
      }
      const updateProxy = clear.checked || replacement !== "";
      if (updateProxy) proxy.dataset.submitted = "true";
      send({
        cmd: "save_network_policy",
        kill_switch_enabled: document.getElementById("chk-ks").checked,
        required_interface: document.getElementById("ks-iface").value,
        ...(updateProxy && { proxy_url: replacement }),
        disable_dht_on_proxy: document.getElementById("chk-dht").checked,
      });
    };
    document.getElementById("btn-xdg-install").onclick = () => send({ cmd: "install_desktop_entry" });
    document.getElementById("btn-autostart-on").onclick = () => send({ cmd: "set_autostart", enabled: true });
    document.getElementById("btn-autostart-off").onclick = () => send({ cmd: "set_autostart", enabled: false });
  }

  function renderTorrentModal(previous) {
    const modal = document.getElementById("modal-torrent");
    const filesEl = document.getElementById("torrent-modal-files");
    const p = state.pending_torrent;
    if (!p) {
      modal.classList.add("hidden");
      if (lastPendingHash !== null) {
        filesEl.textContent = "";
        pendingSelected.clear();
      }
      lastPendingHash = null;
      return;
    }
    // The info hash fixes the file list. Select All and Select None omit the snapshot.
    const samePreview = lastPendingHash === p.info_hash;
    if (samePreview && previous) return;

    const updateSelectedSummary = () => {
      const selBytes = p.files
        .filter((f) => pendingSelected.has(f.index))
        .reduce((acc, f) => acc + f.length_bytes, 0);
      document.getElementById("torrent-modal-selected").textContent =
        `Selected: ${pendingSelected.size} / ${p.files.length} files (${formatBytes(selBytes)} / ${formatBytes(p.total_bytes)})`;
    };
    if (samePreview) {
      filesEl.querySelectorAll("[data-tfile]").forEach((cb) => {
        cb.checked = pendingSelected.has(Number(cb.dataset.tfile));
      });
      updateSelectedSummary();
      return;
    }

    lastPendingHash = p.info_hash;
    pendingSelected = new Set(p.files.filter((f) => f.selected).map((f) => f.index));
    modal.classList.remove("hidden");
    document.getElementById("torrent-modal-title").textContent = p.name;
    document.getElementById("torrent-modal-meta").textContent = `Info Hash: ${p.info_hash} · Full size: ${formatBytes(p.total_bytes)}`;
    updateSelectedSummary();
    filesEl.scrollTop = 0;
    filesEl.innerHTML = p.files
      .map(
        (f) => `<div class="torrent-file-check">
          <label><input type="checkbox" data-tfile="${f.index}" ${pendingSelected.has(f.index) ? "checked" : ""} /><span class="path">${esc(f.relative_path)}</span></label>
          <span class="muted small">${formatBytes(f.length_bytes)}</span>
        </div>`
      )
      .join("");
    filesEl.querySelectorAll("[data-tfile]").forEach((cb) => {
      cb.onchange = () => {
        const idx = Number(cb.dataset.tfile);
        if (cb.checked) pendingSelected.add(idx);
        else pendingSelected.delete(idx);
        updateSelectedSummary();
      };
    });
  }

  function renderStatusBar() {
    document.getElementById("status-summary").textContent =
      `${state.counts.active} active downloads · ${state.counts.seeding} seeding · Usage: ${formatBytes(state.month_downloaded_bytes)}`;
    const peerDot = document.getElementById("peer-dot");
    const online = state.counts.active > 0 || state.total_peers > 0;
    peerDot.classList.toggle("online", online);
    document.getElementById("status-peers").textContent = online
      ? `Connected to ${state.total_peers} peers`
      : "Idle";

    const toast = document.getElementById("banner-toast");
    if (state.last_error) {
      toast.textContent = state.last_error;
      toast.className = "toast error";
    } else if (state.status_message) {
      toast.textContent = state.status_message;
      toast.className = "toast";
    } else {
      toast.className = "toast hidden";
    }
  }

  function openAddModal() {
    document.getElementById("modal-add").classList.remove("hidden");
    const input = document.getElementById("add-input");
    input.focus();
  }
  function closeAddModal() {
    document.getElementById("modal-add").classList.add("hidden");
  }
  function openRemoveModal(id, name) {
    removeTargetId = id;
    document.getElementById("remove-modal-text").textContent =
      `Remove "${name}"? Choose what to do with downloaded files on disk:`;
    document.getElementById("modal-remove").classList.remove("hidden");
  }
  function closeRemoveModal() {
    removeTargetId = null;
    document.getElementById("modal-remove").classList.add("hidden");
  }

  function updateContextMenu() {
    const menu = document.getElementById("context-menu");
    if (menu.classList.contains("hidden")) return;
    const dl = downloadsById.get(Number(menu.dataset.downloadId));
    if (!dl) return closeContextMenu();
    document.getElementById("ctx-resume").disabled = !["Paused", "Stopped", "Queued", "Failed"].includes(dl.status);
    document.getElementById("ctx-pause").disabled = !["Downloading", "Checking", "Queued"].includes(dl.status);
    document.getElementById("ctx-stop").disabled = !canStopDownload(dl);
    for (const [attribute, value] of [["data-ctx-down", state.rate_limit_bps], ["data-ctx-up", state.upload_limit_bps], ["data-ctx-prio", dl.priority]]) {
      menu.querySelectorAll(`[${attribute}]`).forEach((button) => {
        button.classList.toggle("active", button.getAttribute(attribute) === String(value ?? ""));
      });
    }
  }

  function closeContextMenu() {
    const menu = document.getElementById("context-menu");
    if (menu) menu.classList.add("hidden");
  }

  function promptCustomSpeed(label, cmdName) {
    const raw = globalThis.prompt(`${label} limit in KB/s (0 or empty = unlimited):`, "");
    if (raw === null) return;
    const kbps = Number(raw.trim());
    if (kbps === 0) {
      // Number("1e-999") also returns zero. Only a blank or explicit zero clears the cap.
      const [significand] = raw.split(/e/i, 1);
      if (/[1-9]/.test(significand)) return;
      send({ cmd: cmdName, bytes_per_sec: null });
      return;
    }
    const bytesPerSec = Math.round(kbps * 1024);
    if (!Number.isSafeInteger(bytesPerSec) || bytesPerSec <= 0) return;
    send({ cmd: cmdName, bytes_per_sec: bytesPerSec });
  }

  function openContextMenu(dl, x, y) {
    const menu = document.getElementById("context-menu");
    if (!menu) return;
    const canResume =
      dl.status === "Paused" ||
      dl.status === "Stopped" ||
      dl.status === "Queued" ||
      dl.status === "Failed";
    const canPause =
      dl.status === "Downloading" ||
      dl.status === "Checking" ||
      dl.status === "Queued";
    const canStop = canStopDownload(dl);
    const curDown = state.rate_limit_bps;
    const curUp = state.upload_limit_bps;
    const copyItem = dl.has_source
      ? `<button class="ctx-item" role="menuitem" id="ctx-copy">Copy Source Link</button>`
      : "";

    const downPills = [
      ["∞", null],
      ["500K", 500 * 1024],
      ["1M", 1024 * 1024],
      ["3M", 3 * 1024 * 1024],
      ["10M", 10 * 1024 * 1024],
    ]
      .map(
        ([lbl, val]) =>
          `<button class="ctx-pill ${curDown === val ? "active" : ""}" data-ctx-down="${val === null ? "" : val}">${lbl}</button>`
      )
      .join("");
    const upPills = [
      ["∞", null],
      ["100K", 100 * 1024],
      ["500K", 500 * 1024],
      ["1M", 1024 * 1024],
    ]
      .map(
        ([lbl, val]) =>
          `<button class="ctx-pill ${curUp === val ? "active" : ""}" data-ctx-up="${val === null ? "" : val}">${lbl}</button>`
      )
      .join("");
    const prioPills = ["High", "Normal", "Low"]
      .map(
        (p) =>
          `<button class="ctx-pill ${dl.priority === p ? "active" : ""}" data-ctx-prio="${p}">${p}</button>`
      )
      .join("");

    menu.innerHTML = `
      <button class="ctx-item" role="menuitem" id="ctx-resume" ${canResume ? "" : "disabled"}>▶ Resume</button>
      <button class="ctx-item" role="menuitem" id="ctx-pause" ${canPause ? "" : "disabled"}>⏸ Pause</button>
      <button class="ctx-item" role="menuitem" id="ctx-stop" ${canStop ? "" : "disabled"}>⏹ Stop</button>
      <div class="ctx-sep"></div>
      <button class="ctx-item" role="menuitem" id="ctx-details">Show Details &amp; Files</button>
      <div class="ctx-sep"></div>
      <div class="ctx-section">
        <div class="ctx-label">Download Speed Limit</div>
        <div class="ctx-pills">${downPills}<button class="ctx-pill" id="ctx-down-custom">Custom</button></div>
      </div>
      <div class="ctx-section">
        <div class="ctx-label">Upload Speed Limit</div>
        <div class="ctx-pills">${upPills}<button class="ctx-pill" id="ctx-up-custom">Custom</button></div>
      </div>
      <div class="ctx-section">
        <div class="ctx-label">Priority</div>
        <div class="ctx-pills">${prioPills}</div>
      </div>
      <div class="ctx-sep"></div>
      <button class="ctx-item" role="menuitem" id="ctx-pick-art">Change Cover Art...</button>
      <button class="ctx-item" role="menuitem" id="ctx-art">Refresh Cover Art</button>
      <button class="ctx-item" role="menuitem" id="ctx-folder">Open Download Folder</button>
      ${copyItem}
      <button class="ctx-item danger" role="menuitem" id="ctx-remove">Remove...</button>`;

    menu.dataset.downloadId = dl.id;
    menu.classList.remove("hidden");
    const rect = menu.getBoundingClientRect();
    const left = Math.max(8, Math.min(x, window.innerWidth - rect.width - 8));
    const top = Math.max(8, Math.min(y, window.innerHeight - rect.height - 8));
    menu.style.left = `${left}px`;
    menu.style.top = `${top}px`;

    document.getElementById("ctx-resume").onclick = () => {
      if (document.getElementById("ctx-resume").disabled) return;
      send({ cmd: "start", id: dl.id });
      closeContextMenu();
    };
    document.getElementById("ctx-pause").onclick = () => {
      if (document.getElementById("ctx-pause").disabled) return;
      send({ cmd: "pause", id: dl.id });
      closeContextMenu();
    };
    document.getElementById("ctx-stop").onclick = () => {
      if (document.getElementById("ctx-stop").disabled) return;
      send({ cmd: "stop", id: dl.id });
      closeContextMenu();
    };
    document.getElementById("ctx-details").onclick = () => {
      detailsExpanded = true;
      renderInspector();
      closeContextMenu();
    };
    document.getElementById("ctx-pick-art").onclick = () => {
      closeContextMenu();
      send({ cmd: "search_artwork", id: dl.id, query: dl.name, category: "auto" });
    };
    document.getElementById("ctx-art").onclick = () => {
      send({ cmd: "refresh_artwork", id: dl.id });
      closeContextMenu();
    };
    document.getElementById("ctx-folder").onclick = () => {
      send({ cmd: "open_folder" });
      closeContextMenu();
    };
    const copyEl = document.getElementById("ctx-copy");
    if (copyEl) {
      copyEl.onclick = () => {
        // The raw source never appears in routine snapshots; ask the backend to
        // reveal it once, then copy it when the one-shot value arrives.
        send({ cmd: "copy_source", id: dl.id });
        closeContextMenu();
      };
    }
    document.getElementById("ctx-remove").onclick = () => {
      closeContextMenu();
      openRemoveModal(dl.id, dl.name);
    };
    menu.querySelectorAll("[data-ctx-down]").forEach((b) => {
      b.onclick = () => {
        const raw = b.dataset.ctxDown;
        send({ cmd: "set_rate_limit", bytes_per_sec: raw ? Number(raw) : null });
        closeContextMenu();
      };
    });
    menu.querySelectorAll("[data-ctx-up]").forEach((b) => {
      b.onclick = () => {
        const raw = b.dataset.ctxUp;
        send({ cmd: "set_upload_limit", bytes_per_sec: raw ? Number(raw) : null });
        closeContextMenu();
      };
    });
    menu.querySelectorAll("[data-ctx-prio]").forEach((b) => {
      b.onclick = () => {
        send({ cmd: "set_priority", id: dl.id, priority: b.dataset.ctxPrio });
        closeContextMenu();
      };
    });
    document.getElementById("ctx-down-custom").onclick = () => {
      closeContextMenu();
      promptCustomSpeed("Download", "set_rate_limit");
    };
    document.getElementById("ctx-up-custom").onclick = () => {
      closeContextMenu();
      promptCustomSpeed("Upload", "set_upload_limit");
    };
  }

  function renderArtworkPicker(previous) {
    const modal = document.getElementById("modal-artwork");
    const picker = state?.artwork_picker;
    const prior = previous?.artwork_picker;
    const grid = document.getElementById("artwork-grid");
    if (!picker) {
      modal.classList.add("hidden");
      if (prior) {
        grid.textContent = "";
        document.getElementById("artwork-query").value = "";
        document.getElementById("artwork-category").value = "auto";
      }
      return;
    }
    // A response can arrive while the user is already drafting another search.
    if (prior?.download_id !== picker.download_id) {
      modal.classList.remove("hidden");
      document.getElementById("artwork-query").value = picker.query || "";
      document.getElementById("artwork-category").value = picker.category || "auto";
    } else if (
      prior.loading === picker.loading &&
      JSON.stringify(prior.candidates) === JSON.stringify(picker.candidates)
    ) {
      return;
    }

    grid.scrollTop = 0;
    if (picker.loading) {
      grid.innerHTML = `<div class="muted small">Searching TMDB, TVmaze, Steam &amp; Jikan...</div>`;
      return;
    }
    if (!picker.candidates?.length) {
      grid.innerHTML = `<div class="muted small">No matches found. Try a shorter title, add a year (e.g. "Lost 2004"), or choose a local image.</div>`;
      return;
    }
    grid.innerHTML = picker.candidates
      .map(
        (c) => `<button class="artwork-option" data-art-url="${esc(c.image_url)}">
          <img src="${esc(c.image_url)}" alt="" loading="lazy" />
          <div class="artwork-option-meta">
            <div class="artwork-option-title">${esc(c.title)}</div>
            <div class="artwork-option-sub">${esc(c.source)}${c.year ? " · " + esc(c.year) : ""}</div>
          </div>
        </button>`
      )
      .join("");
    grid.querySelectorAll("[data-art-url]").forEach((btn) => {
      btn.onclick = () =>
        send({
          cmd: "apply_artwork_url",
          id: picker.download_id,
          image_url: btn.dataset.artUrl,
        });
    });
  }

  window.__biotorrentUpdate = function (next) {
    const previous = state;
    state = next;
    // Error and idle snapshots can predate the drop. Only its matching reply acknowledges it.
    if (awaitingDropRequestId !== null && state.drop_request_id === awaitingDropRequestId) awaitingDropRequestId = null;
    downloadsById.clear();
    filesByDownload.clear();
    for (const dl of state.downloads) {
      downloadsById.set(dl.id, dl);
      filesByDownload.set(dl.id, new Map((dl.files || []).map((file) => [file.index, file])));
    }
    if (state.revealed_source_url && navigator.clipboard?.writeText) {
      navigator.clipboard.writeText(state.revealed_source_url).catch(() => {});
    }
    document.documentElement.dataset.theme = state.theme || "dark";
    const searchEl = document.getElementById("search-input");
    if (document.activeElement !== searchEl && searchEl.value !== state.search_query) {
      searchEl.value = state.search_query || "";
    }
    document.getElementById("search-clear").classList.toggle("hidden", !(state.search_query || "").length);
    renderSidebar();
    renderViews(previous);
    renderInspector();
    renderTorrentModal(previous);
    renderArtworkPicker(previous);
    renderStatusBar();
    updateContextMenu();
  };

  window.__biotorrentProgress = function (patch) {
    if (!state) return send({ cmd: "get_state" });
    const { downloads, file_updates, active_listen_port, ...metrics } = patch;
    const previous = state;
    state = { ...state, ...metrics, connection_config: { ...state.connection_config, active_listen_port } };
    for (const update of downloads) {
      const dl = downloadsById.get(update.id);
      if (!dl) return send({ cmd: "get_state" });
      // Card summaries intentionally omit unchanged file metadata.
      const { files, ...summary } = update;
      Object.assign(dl, summary);
      const card = cards.get(dl.id);
      if (card && !document.getElementById("view-downloads").classList.contains("hidden")) patchCard(card, dl);
      if (inspected?.id === dl.id) patchInspector(document.getElementById("inspector-body"), dl);
    }
    for (const update of file_updates) {
      const file = filesByDownload.get(update.download_id)?.get(update.index);
      if (!file) return send({ cmd: "get_state" });
      file.done_bytes = update.done_bytes;
      file.progress_percent = update.progress_percent;
      file.state = update.state;
      const row = fileRows.get(update.index);
      if (inspected?.id === update.download_id && row) patchFileRow(row, file);
    }
    if (inspected) renderInspectorMetrics(document.getElementById("inspector-body"), inspected);
    renderSidebar();
    updateBulkActionButtons();
    if (state.active_section === "settings") renderSettingsView(previous);
    if (state.active_section === "quota") renderQuotaView(previous);
    renderStatusBar();
    updateContextMenu();
  };

  function wireStaticControls() {
    wireDropControls();
    document.querySelectorAll("[data-section]").forEach((btn) => {
      btn.addEventListener("click", () =>
        send({ cmd: "set_section", section: btn.dataset.section })
      );
    });
    document.getElementById("btn-focus-search").onclick = () => document.getElementById("search-input").focus();
    document.getElementById("btn-open-add").onclick = openAddModal;
    document.getElementById("btn-hero-add").onclick = openAddModal;
    document.getElementById("btn-close-add").onclick = closeAddModal;
    document.getElementById("btn-cancel-add").onclick = closeAddModal;
    document.getElementById("btn-hide-hero").onclick = () => {
      heroHidden = true;
      document.getElementById("hero-card").classList.add("hidden");
    };
    document.getElementById("btn-theme-toggle").onclick = () => send({ cmd: "toggle_theme" });
    document.getElementById("btn-pause-all").onclick = () => send({ cmd: "pause_all" });
    document.getElementById("btn-resume-all").onclick = () => send({ cmd: "resume_all" });
    document.getElementById("btn-remove-selected").onclick = () => {
      if (!state?.selected_id) return;
      const dl = state.downloads.find((d) => d.id === state.selected_id);
      if (dl) openRemoveModal(dl.id, dl.name);
    };
    document.getElementById("btn-browse-top").onclick = () => send({ cmd: "browse_torrent" });
    document.getElementById("btn-browse-modal").onclick = () => {
      closeAddModal();
      send({ cmd: "browse_torrent" });
    };
    document.getElementById("btn-open-folder").onclick = () => send({ cmd: "open_folder" });

    document.getElementById("search-input").addEventListener("input", (e) => {
      send({ cmd: "set_search", query: e.target.value });
    });
    document.getElementById("search-clear").onclick = () => send({ cmd: "set_search", query: "" });

    const setAddKind = (kind) => {
      addKind = kind;
      document.querySelectorAll("[data-kind]").forEach((b) => b.classList.toggle("active", b.dataset.kind === kind));
    };
    const autoDetectKind = (raw) => {
      const trimmed = (raw || "").trim().toLowerCase();
      if (trimmed.startsWith("magnet:?") || trimmed.endsWith(".torrent")) {
        setAddKind("torrent");
      } else if (trimmed.startsWith("http://") || trimmed.startsWith("https://")) {
        setAddKind("http");
      }
    };
    const copySafeDiagnostics = () => {
      if (!state) return;
      const cc = state.connection_config || {};
      const counts = state.counts || {};
      const summary = [
        "BioTorrent Diagnostics (secret-free)",
        `Theme: ${state.theme}`,
        `Section: ${state.active_section}`,
        `Downloads: total=${counts.all || 0}, active=${counts.active || 0}, paused=${counts.paused || 0}, completed=${counts.completed || 0}`,
        `HTTP Connections: ${cc.http_connections ?? 4}`,
        `Upload & Seeding: ${cc.allow_upload_and_seeding ? "enabled" : "disabled"}`,
        `UPnP: ${cc.enable_upnp ? "enabled" : "disabled"} | uTP: ${cc.enable_utp ? "enabled" : "disabled"}`,
        `Listener Port: ${cc.active_listen_port ?? "idle"} (configured=${cc.listen_port ?? 51413})`,
        `Peer Limit: ${cc.peer_limit ?? 100}`,
        `TMDB Configured: ${state.tmdb_configured ? "yes" : "no"}`,
        `Last Error: ${state.last_error || "none"}`,
      ].join("\n");
      if (navigator.clipboard?.writeText) {
        navigator.clipboard.writeText(summary).catch(() => {});
      }
      const msg = document.getElementById("diag-copied-msg");
      if (msg) {
        msg.textContent = "Copied!";
        setTimeout(() => {
          msg.textContent = "";
        }, 2000);
      }
    };

    document.querySelectorAll("[data-kind]").forEach((btn) => {
      btn.onclick = () => setAddKind(btn.dataset.kind);
    });
    document.getElementById("add-input").addEventListener("input", (e) => {
      autoDetectKind(e.target.value);
    });
    document.getElementById("btn-paste-add").onclick = async () => {
      if (!navigator.clipboard?.readText) return;
      try {
        const text = await navigator.clipboard.readText();
        const input = document.getElementById("add-input");
        input.value = text.trim();
        autoDetectKind(input.value);
        input.focus();
      } catch (_err) {
        // Clipboard permission denied; user can paste with Ctrl+V.
      }
    };
    document.getElementById("btn-copy-diag").onclick = copySafeDiagnostics;
    document.getElementById("btn-submit-add").onclick = () => {
      const input = document.getElementById("add-input").value.trim();
      if (!input) return;
      autoDetectKind(input);
      send({ cmd: "add_download", input, kind: addKind });
      document.getElementById("add-input").value = "";
      closeAddModal();
    };
    document.getElementById("add-input").addEventListener("keydown", (e) => {
      if (e.key === "Enter") document.getElementById("btn-submit-add").click();
    });

    document.getElementById("btn-close-torrent").onclick = () => send({ cmd: "cancel_pending_torrent" });
    document.getElementById("btn-cancel-torrent").onclick = () => send({ cmd: "cancel_pending_torrent" });
    document.getElementById("btn-torrent-all").onclick = () => {
      if (!state?.pending_torrent) return;
      pendingSelected = new Set(state.pending_torrent.files.map((f) => f.index));
      renderTorrentModal();
    };
    document.getElementById("btn-torrent-none").onclick = () => {
      pendingSelected.clear();
      renderTorrentModal();
    };
    document.getElementById("btn-confirm-torrent").onclick = () => {
      send({ cmd: "confirm_pending_torrent", selected_indices: Array.from(pendingSelected) });
    };

    document.getElementById("btn-close-remove").onclick = closeRemoveModal;
    document.getElementById("btn-cancel-remove").onclick = closeRemoveModal;
    document.getElementById("btn-remove-keep").onclick = () => {
      if (removeTargetId !== null) send({ cmd: "remove", id: removeTargetId, delete_files: false });
      closeRemoveModal();
    };
    document.getElementById("btn-remove-delete").onclick = () => {
      if (removeTargetId !== null) send({ cmd: "remove", id: removeTargetId, delete_files: true });
      closeRemoveModal();
    };
    document.getElementById("btn-close-artwork").onclick = () => send({ cmd: "close_artwork_picker" });
    document.getElementById("btn-cancel-artwork").onclick = () => send({ cmd: "close_artwork_picker" });
    document.getElementById("btn-search-artwork").onclick = () => {
      const picker = state?.artwork_picker;
      if (!picker) return;
      const query = document.getElementById("artwork-query").value.trim();
      const category = document.getElementById("artwork-category").value;
      send({ cmd: "search_artwork", id: picker.download_id, query, category });
    };
    document.getElementById("artwork-query").addEventListener("keydown", (e) => {
      if (e.key === "Enter") document.getElementById("btn-search-artwork").click();
    });
    document.getElementById("btn-local-artwork").onclick = () => {
      const picker = state?.artwork_picker;
      if (picker) send({ cmd: "pick_local_artwork", id: picker.download_id });
    };

    document.addEventListener("click", (e) => {
      if (!e.target.closest("#context-menu")) closeContextMenu();
    });
    document.addEventListener("keydown", handleGlobalKeydown);
  }

  function handleEscapeKey() {
    resetDropZone();
    const reader = dropReader;
    dropReader = null;
    if (reader) reader.abort();
    const cancelDroppedPreview = awaitingDropRequestId !== null || Boolean(state?.drop_import_pending);
    awaitingDropRequestId = null;
    closeContextMenu();
    closeAddModal();
    closeRemoveModal();
    if (state?.artwork_picker) send({ cmd: "close_artwork_picker" });
    if (state?.pending_torrent || cancelDroppedPreview) send({ cmd: "cancel_pending_torrent" });
  }

  function handleCtrlShortcut(e) {
    const key = e.key.toLowerCase();
    if (key === "n") {
      e.preventDefault();
      openAddModal();
      return true;
    }
    if (key === "o") {
      e.preventDefault();
      send({ cmd: "browse_torrent" });
      return true;
    }
    if (key === "f") {
      e.preventDefault();
      document.getElementById("search-input").focus();
      return true;
    }
    return false;
  }

  function handleSelectedDownloadKey(e) {
    if (!state?.selected_id) return;
    const dl = state.downloads.find((d) => d.id === state.selected_id);
    if (!dl) return;
    if (e.key === " ") {
      e.preventDefault();
      const canPause = ["Downloading", "Checking", "Queued"].includes(dl.status);
      const canStart = ["Paused", "Stopped", "Failed"].includes(dl.status);
      if (canPause) send({ cmd: "pause", id: dl.id });
      else if (canStart) send({ cmd: "start", id: dl.id });
    } else if (e.key === "Delete") {
      e.preventDefault();
      openRemoveModal(dl.id, dl.name);
    }
  }

  function handleGlobalKeydown(e) {
    if (e.key === "Escape") {
      handleEscapeKey();
      return;
    }
    const tag = document.activeElement?.tagName;
    if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return;
    if ((e.ctrlKey || e.metaKey) && handleCtrlShortcut(e)) return;
    handleSelectedDownloadKey(e);
  }

  document.addEventListener("DOMContentLoaded", () => {
    wireStaticControls();
    send({ cmd: "get_state" });
  });
})();
