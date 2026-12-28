(function () {
  "use strict";

  let state = null;
  let addKind = "http";
  let detailsExpanded = false;
  let heroHidden = false;
  let removeTargetId = null;
  let pendingSelected = new Set();
  let lastPendingHash = null;

  function send(cmd) {
    if (window.ipc && typeof window.ipc.postMessage === "function") {
      window.ipc.postMessage(JSON.stringify(cmd));
    }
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

  function sparklineSvg(samples, gradId) {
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
    return `<svg viewBox="0 0 ${w} ${h}" preserveAspectRatio="none">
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

  function renderCardMetrics(dl) {
    const parts = [`<span class="size-hl">${esc(dl.size_label)}</span>`];
    if (dl.status === "Completed" && dl.is_seeding === true) {
      const upStr = formatBytes(dl.upload_bps) + "/s";
      parts.push(
        `<span class="status-tag seeding">Seeding</span>`,
        `<span class="up-hl">↑ ${esc(upStr)}</span>`
      );
      return parts.join("<span>·</span>");
    }
    if (dl.status === "Completed") {
      parts.push(`<span class="status-tag finished">Finished</span>`);
      return parts.join("<span>·</span>");
    }
    if (dl.status === "Checking") {
      parts.push(
        `<span class="status-tag checking">Checking</span>`,
        `<span>Verifying pieces...</span>`
      );
      return parts.join("<span>·</span>");
    }
    if (dl.status === "Downloading") {
      const speedStr = formatBytes(dl.speed_bps) + "/s";
      parts.push(`<span class="speed-hl">↓ ${esc(speedStr)}</span>`);
      if (dl.kind === "Torrent" || (Number(dl.upload_bps) || 0) > 0) {
        const upStr = formatBytes(dl.upload_bps) + "/s";
        parts.push(`<span class="up-hl">↑ ${esc(upStr)}</span>`);
      }
      parts.push(`<span>${esc(dl.eta_label)} left</span>`);
      return parts.join("<span>·</span>");
    }
    const cls = displayStatusClass(dl);
    const label = displayStatusLabel(dl);
    parts.push(`<span class="status-tag ${cls}">${esc(label)}</span>`);
    return parts.join("<span>·</span>");
  }

  function canStopDownload(dl) {
    if (dl.status === "Checking" || dl.status === "Stopped" || dl.status === "Failed") {
      return false;
    }
    return dl.status !== "Completed" || dl.is_seeding === true;
  }

  function renderInspectorMetrics(dl) {
    if (dl.status === "Checking") {
      const checkTotal = dl.full_bytes || dl.bytes_total || 0;
      const checkedText =
        checkTotal > 0
          ? `${formatBytes(dl.bytes_done)} / ${formatBytes(checkTotal)}`
          : formatBytes(dl.bytes_done);
      return `
        <div class="insp-grid">
          <div class="metric-item"><span class="metric-icon">●</span><div><div class="metric-val">Checking</div><div class="metric-lbl">Status</div></div></div>
          <div class="metric-item"><span class="metric-icon">▤</span><div><div class="metric-val">${esc(checkedText)}</div><div class="metric-lbl">Checksum</div></div></div>
        </div>`;
    }
    if (dl.status === "Downloading") {
      return `
        <div class="insp-grid">
          <div class="metric-item"><span class="metric-icon">↓</span><div><div class="metric-val">${formatBytes(dl.speed_bps)}/s</div><div class="metric-lbl">Download</div></div></div>
          <div class="metric-item"><span class="metric-icon">↑</span><div><div class="metric-val">${formatBytes(dl.upload_bps)}/s</div><div class="metric-lbl">Upload</div></div></div>
          <div class="metric-item"><span class="metric-icon">◷</span><div><div class="metric-val">${esc(dl.eta_label)}</div><div class="metric-lbl">Left</div></div></div>
          <div class="metric-item"><span class="metric-icon">▤</span><div><div class="metric-val">${formatBytes(dl.bytes_done)}</div><div class="metric-lbl">Downloaded</div></div></div>
        </div>
        <div class="insp-spark">${sparklineSvg(state.speed_history, "inspSparkGrad")}</div>`;
    }
    if (dl.status === "Completed" && dl.is_seeding === true) {
      return `
        <div class="insp-grid">
          <div class="metric-item"><span class="metric-icon">●</span><div><div class="metric-val">Seeding</div><div class="metric-lbl">Status</div></div></div>
          <div class="metric-item"><span class="metric-icon">↑</span><div><div class="metric-val">${formatBytes(dl.upload_bps)}/s</div><div class="metric-lbl">Upload</div></div></div>
          <div class="metric-item"><span class="metric-icon">▤</span><div><div class="metric-val">${formatBytes(dl.bytes_done)}</div><div class="metric-lbl">Downloaded</div></div></div>
        </div>`;
    }
    return `
      <div class="insp-grid">
        <div class="metric-item"><span class="metric-icon">●</span><div><div class="metric-val">${esc(displayStatusLabel(dl))}</div><div class="metric-lbl">Status</div></div></div>
        <div class="metric-item"><span class="metric-icon">▤</span><div><div class="metric-val">${formatBytes(dl.bytes_done)}</div><div class="metric-lbl">Downloaded</div></div></div>
      </div>`;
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

    document.getElementById("sidebar-sparkline").innerHTML = sparklineSvg(
      state.speed_history,
      "sideSparkGrad"
    );
    document.getElementById("sidebar-up").textContent = "↑ " + formatBytes(state.total_upload_bps) + "/s";
    document.getElementById("sidebar-down").textContent = "↓ " + formatBytes(state.total_download_bps) + "/s";
    document.getElementById("sidebar-quota").textContent = state.quota_warning
      ? "Quota: " + state.quota_warning
      : "Usage: " + formatBytes(state.month_downloaded_bytes);
  }

  function renderViews() {
    const sec = state.active_section || "all";
    const isDownloads = ["all", "active", "queued", "paused", "completed", "seeding"].includes(sec);
    document.getElementById("view-downloads").classList.toggle("hidden", !isDownloads);
    document.getElementById("view-quota").classList.toggle("hidden", sec !== "quota");
    document.getElementById("view-settings").classList.toggle("hidden", sec !== "settings");
    document.getElementById("view-about").classList.toggle("hidden", sec !== "about");

    const hero = document.getElementById("hero-card");
    if (hero) hero.classList.toggle("hidden", heroHidden || sec !== "all");

    if (isDownloads) renderDownloadsList(sec);
    if (sec === "quota") renderQuotaView();
    if (sec === "settings") renderSettingsView();
  }

  function renderDownloadsList(sec) {
    const titles = {
      all: "Active Downloads",
      active: "Active Downloads",
      queued: "Queued Downloads",
      paused: "Paused Downloads",
      completed: "Completed",
      seeding: "Seeding",
    };
    document.getElementById("section-heading").textContent =
      `${titles[sec] || "Downloads"} (${state.downloads.length})`;
    updateBulkActionButtons();

    const list = document.getElementById("downloads-list");
    if (!state.downloads.length) {
      list.innerHTML = `<div class="empty-state">
        <p>No downloads here yet. Paste an HTTP/HTTPS URL, magnet link, or drop a <strong>.torrent</strong> file anywhere in this window.</p>
        <button class="accent-pill" id="btn-empty-add">Add Download</button>
      </div>`;
      const btn = document.getElementById("btn-empty-add");
      if (btn) btn.onclick = openAddModal;
      return;
    }

    list.innerHTML = state.downloads
      .map((dl) => {
        const selected = state.selected_id === dl.id ? "selected" : "";
        const active = isActiveStatus(dl.status);
        const isSeeding = dl.is_seeding === true;
        const pct = Math.min(100, Math.max(0, Number(dl.progress_percent) || 0)).toFixed(1);
        const pctLabel = dl.status === "Checking" ? `Checking ${pct}%` : `${pct}%`;
        const metricsHtml = renderCardMetrics(dl);
        const actionSym = active ? "⏸" : "▶";
        const actionTitle = active ? "Pause" : "Resume";
        const completedActionBtn = isSeeding
          ? `<button class="circle-btn" data-stop-id="${dl.id}" title="Stop seeding">⏹</button>`
          : "";
        const actionBtn =
          dl.status === "Completed"
            ? completedActionBtn
            : `<button class="circle-btn" data-toggle-id="${dl.id}" data-active="${active}" title="${actionTitle}">${actionSym}</button>`;
        return `<div class="dl-card ${selected}" data-select-id="${dl.id}">
          <img class="dl-thumb" src="${esc(dl.artwork_url)}" alt="" />
          <div class="dl-main">
            <div class="dl-title">${esc(dl.name)}</div>
            <div class="dl-progress-row">
              <div class="progress-track"><div class="progress-fill" style="width:${pct}%"></div></div>
              <div class="dl-pct">${pctLabel}</div>
            </div>
            <div class="dl-metrics">
              ${metricsHtml}
            </div>
          </div>
          <div class="dl-controls">
            ${actionBtn}
            <button class="chevron-btn" data-expand-id="${dl.id}" title="Toggle details">⌄</button>
          </div>
        </div>`;
      })
      .join("");

    list.querySelectorAll("[data-select-id]").forEach((card) => {
      card.addEventListener("click", (ev) => {
        if (ev.target.closest("[data-toggle-id]") || ev.target.closest("[data-stop-id]")) return;
        const id = Number(card.dataset.selectId);
        if (ev.target.closest("[data-expand-id]")) {
          detailsExpanded = true;
        }
        send({ cmd: "select", id });
      });
      card.addEventListener("contextmenu", (ev) => {
        ev.preventDefault();
        const id = Number(card.dataset.selectId);
        send({ cmd: "select", id });
        const dl = state.downloads.find((d) => d.id === id);
        if (dl) openContextMenu(dl, ev.clientX, ev.clientY);
      });
    });

    list.querySelectorAll("[data-toggle-id]").forEach((btn) => {
      btn.addEventListener("click", (ev) => {
        ev.stopPropagation();
        const id = Number(btn.dataset.toggleId);
        const active = btn.dataset.active === "true";
        send({ cmd: active ? "pause" : "start", id });
      });
    });

    list.querySelectorAll("[data-stop-id]").forEach((btn) => {
      btn.addEventListener("click", (ev) => {
        ev.stopPropagation();
        send({ cmd: "stop", id: Number(btn.dataset.stopId) });
      });
    });
  }

  function renderInspector() {
    const empty = document.getElementById("inspector-empty");
    const body = document.getElementById("inspector-body");
    const dl = state.downloads.find((d) => d.id === state.selected_id) || state.downloads[0];
    if (!dl) {
      empty.classList.remove("hidden");
      body.classList.add("hidden");
      return;
    }
    empty.classList.add("hidden");
    body.classList.remove("hidden");

    const pct = Math.min(100, Math.max(0, Number(dl.progress_percent) || 0)).toFixed(1);
    const active = isActiveStatus(dl.status);
    const toggleLabel = active ? "Pause" : "Resume";
    const toggleBtnHtml =
      dl.status !== "Completed"
        ? `<button class="accent-pill" id="btn-insp-toggle">${toggleLabel}</button>`
        : "";
    const filesHtml = dl.files?.length
        ? `<div class="file-summary-box">
             <div>Full Torrent: ${formatBytes(dl.full_bytes || 0)} (${dl.files.length} files)</div>
             <div class="accent-text">Selected to Download: ${formatBytes(dl.selected_bytes || 0)} (${dl.files.filter((f) => f.selected).length} files)</div>
             <div class="ctrl-row" style="margin-top:8px">
               <button class="accent-pill" id="btn-files-all">Download All</button>
               <button class="glass-pill" id="btn-files-none">Skip All</button>
             </div>
           </div>
           <div>${dl.files
             .map((f) => {
               const fp = Math.min(100, Math.max(0, Number(f.progress_percent) || 0)).toFixed(0);
               return `<div class="file-row">
                 <div class="file-row-info">
                   <div class="file-row-name">${esc(f.relative_path)}</div>
                   <div class="file-row-meta">${formatBytes(f.done_bytes)} / ${formatBytes(f.length_bytes)} (${fp}%) · ${esc(f.state)}</div>
                   <div class="mini-bar"><div class="mini-bar-fill" style="width:${fp}%"></div></div>
                 </div>
                 <button class="file-action ${f.selected ? "" : "dl"}" data-file-idx="${f.index}" data-dl-next="${!f.selected}">
                   ${f.selected ? "Skip" : "Download"}
                 </button>
               </div>`;
             })
             .join("")}</div>`
        : "";

    body.innerHTML = `
      <div class="insp-hero">
        <img src="${esc(dl.artwork_url)}" alt="" />
        <div class="insp-hero-fade"></div>
        <div class="status-pill ${displayStatusClass(dl)}"><span class="dot"></span>${esc(displayStatusLabel(dl))}</div>
      </div>
      <div class="insp-content">
        <div class="insp-title">${esc(dl.name)}</div>
        <div class="insp-progress-row">
          <div class="progress-track"><div class="progress-fill" style="width:${pct}%"></div></div>
          <div class="dl-pct">${pct}%</div>
        </div>
        ${renderInspectorMetrics(dl)}
        <div class="insp-stats">
          <div class="insp-stat-row"><span>Peers</span><strong>${dl.peers}</strong></div>
          <div class="insp-stat-row"><span>Priority</span><strong>${esc(dl.priority)}</strong></div>
        </div>
        <button class="insp-details-btn" id="btn-toggle-details">${detailsExpanded ? "Hide Details ⌃" : "Show Details ⌄"}</button>
        <div class="insp-expanded ${detailsExpanded ? "" : "hidden"}">
          <div class="ctrl-row">
            ${["Low", "Normal", "High"]
              .map(
                (p) =>
                  `<button class="glass-pill ${dl.priority === p ? "active" : ""}" data-prio="${p}">${p}</button>`
              )
              .join("")}
          </div>
          <div class="ctrl-row">
            ${toggleBtnHtml}
            <button class="glass-pill" id="btn-insp-stop" ${canStopDownload(dl) ? "" : "disabled"}>Stop</button>
            <button class="glass-pill" id="btn-insp-pick-art">Change Cover...</button>
            <button class="glass-pill" id="btn-insp-art">Refresh Cover</button>
            <button class="danger-pill" id="btn-insp-remove">Remove</button>
          </div>
          ${filesHtml}
        </div>
      </div>`;

    document.getElementById("btn-toggle-details").onclick = () => {
      detailsExpanded = !detailsExpanded;
      renderInspector();
    };
    const tBtn = document.getElementById("btn-insp-toggle");
    if (tBtn) tBtn.onclick = () => send({ cmd: active ? "pause" : "start", id: dl.id });
    document.getElementById("btn-insp-stop").onclick = () => send({ cmd: "stop", id: dl.id });
    document.getElementById("btn-insp-pick-art").onclick = () =>
      send({ cmd: "search_artwork", id: dl.id, query: dl.name, category: "auto" });
    document.getElementById("btn-insp-art").onclick = () => send({ cmd: "refresh_artwork", id: dl.id });
    document.getElementById("btn-insp-remove").onclick = () => openRemoveModal(dl.id, dl.name);

    body.querySelectorAll("[data-prio]").forEach((btn) => {
      btn.onclick = () => send({ cmd: "set_priority", id: dl.id, priority: btn.dataset.prio });
    });
    const allBtn = document.getElementById("btn-files-all");
    if (allBtn) allBtn.onclick = () => send({ cmd: "set_all_torrent_files", id: dl.id, download: true });
    const noneBtn = document.getElementById("btn-files-none");
    if (noneBtn) noneBtn.onclick = () => send({ cmd: "set_all_torrent_files", id: dl.id, download: false });
    body.querySelectorAll("[data-file-idx]").forEach((btn) => {
      btn.onclick = () =>
        send({
          cmd: "toggle_torrent_file",
          id: dl.id,
          file_index: Number(btn.dataset.fileIdx),
          download: btn.dataset.dlNext === "true",
        });
    });
  }

  function renderQuotaView() {
    const el = document.getElementById("view-quota");
    const limitMb = state.monthly_limit_bytes ? Math.round(state.monthly_limit_bytes / (1024 * 1024)) : "";
    const curRate = state.rate_limit_bps;
    const curUp = state.upload_limit_bps;
    el.innerHTML = `
      <div class="panel-card">
        <h3>Bandwidth &amp; Monthly Quota</h3>
        <div class="muted small">Monthly Usage: <strong>${formatBytes(state.month_downloaded_bytes)}</strong></div>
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
                `<button class="glass-pill ${curRate === val ? "active" : ""}" data-rate="${val === null ? "" : val}">${lbl}</button>`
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
                `<button class="glass-pill ${curUp === val ? "active" : ""}" data-uprate="${val === null ? "" : val}">${lbl}</button>`
            )
            .join("")}
        </div>
        <label class="field-label">Max Concurrent Downloads</label>
        <div class="ctrl-row">
          ${[1, 2, 3, 5, 8]
            .map(
              (n) =>
                `<button class="glass-pill ${state.max_concurrent === n ? "active" : ""}" data-conc="${n}">${n}</button>`
            )
            .join("")}
        </div>
        <label class="field-label" for="quota-mb">Monthly Limit (MB, empty = unlimited)</label>
        <input id="quota-mb" class="text-input" type="number" min="0" value="${limitMb}" />
        <label class="checkbox-row"><input type="checkbox" id="quota-autopause" ${state.auto_pause_on_limit ? "checked" : ""} /> Auto-pause active transfers when quota is exceeded</label>
        <div class="ctrl-row">
          <button class="accent-pill" id="btn-save-quota">Apply Quota</button>
          <button class="glass-pill" id="btn-reset-quota">Reset Counters</button>
        </div>
      </div>
      <div class="panel-card">
        <h3>Schedules &amp; Seeding Policy</h3>
        <div class="ctrl-row" style="margin-bottom:10px">
          <button class="glass-pill ${state.seeding_policy === "seed_until_stopped" ? "active" : ""}" id="btn-seed-always">Seed Until Stopped</button>
          <button class="glass-pill ${state.seeding_policy === "stop_on_completion" ? "active" : ""}" id="btn-seed-stop">Stop On Completion</button>
        </div>
        <div class="ctrl-row" style="margin-bottom:10px">
          <button class="glass-pill" data-preset="night_owl">+ Night Owl (23:00–06:00)</button>
          <button class="glass-pill" data-preset="work_hours">+ Work Hours (500 KB/s)</button>
          <button class="glass-pill" data-preset="evening_peak">+ Evening Peak (Pause)</button>
        </div>
        ${
          state.schedules.length
            ? state.schedules
                .map(
                  (r) => `<div class="file-row">
                    <div class="file-row-info"><div class="file-row-name">${esc(r.name)} [${esc(r.start)}–${esc(r.end)}]</div><div class="file-row-meta">${r.enabled ? "Enabled" : "Disabled"} · ${esc(r.action)}</div></div>
                    <button class="file-action" data-sched-toggle="${r.id}">Toggle</button>
                    <button class="file-action" data-sched-rm="${r.id}">Remove</button>
                  </div>`
                )
                .join("")
            : `<div class="muted small">No schedules configured.</div>`
        }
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
    el.querySelectorAll("[data-sched-toggle]").forEach((b) => {
      b.onclick = () => send({ cmd: "toggle_schedule", id: Number(b.dataset.schedToggle) });
    });
    el.querySelectorAll("[data-sched-rm]").forEach((b) => {
      b.onclick = () => send({ cmd: "remove_schedule", id: Number(b.dataset.schedRm) });
    });
  }

  function renderSettingsView() {
    const el = document.getElementById("view-settings");
    const np = state.network_policy;
    const cc = state.connection_config || {
      http_connections: 4,
      listen_port: 51413,
      enable_upnp: false,
      enable_utp: true,
      peer_limit: 100,
      allow_upload_and_seeding: false,
      active_listen_port: null,
    };
    el.innerHTML = `
      <div class="panel-card">
        <h3>Speed &amp; Connection</h3>
        <label class="field-label">Parallel HTTP Connections (for large normal downloads)</label>
        <div class="ctrl-row" id="http-conn-row">
          ${[1, 2, 4, 6, 8]
            .map(
              (n) =>
                `<button class="glass-pill ${cc.http_connections === n ? "active" : ""}" data-http-conn="${n}">${n}</button>`
            )
            .join("")}
        </div>
        <label class="checkbox-row" style="margin-top:10px"><input type="checkbox" id="chk-allow-upload" ${cc.allow_upload_and_seeding ? "checked" : ""} /> Allow torrent uploading &amp; seeding</label>
        <div class="muted small" style="margin-bottom:10px">Off by default to save metered internet quota. Turn on if you have unlimited internet.</div>
        <label class="field-label" for="listen-port-input">Torrent Listening Port ${cc.active_listen_port ? `<span class="configured-pill">● Listening on ${cc.active_listen_port}</span>` : '<span class="muted small">(Listener idle)</span>'}</label>
        <div class="ctrl-row" style="flex-wrap:nowrap">
          <input id="listen-port-input" class="text-input" type="number" min="0" max="65535" value="${cc.listen_port}" />
        </div>
        <label class="checkbox-row"><input type="checkbox" id="chk-upnp" ${cc.enable_upnp ? "checked" : ""} /> Enable UPnP port forwarding (opt-in — helps find more peers)</label>
        <label class="checkbox-row"><input type="checkbox" id="chk-utp" ${cc.enable_utp ? "checked" : ""} /> Enable uTP congestion control (TCP + uTP)</label>
        <label class="field-label">Max Peers per Torrent</label>
        <div class="ctrl-row" id="peer-limit-row">
          ${[50, 100, 200]
            .map(
              (n) =>
                `<button class="glass-pill ${cc.peer_limit === n ? "active" : ""}" data-peer-limit="${n}">${n}</button>`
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
          <input id="save-dir-input" class="text-input" type="text" value="${esc(state.save_dir)}" />
          <button class="accent-pill" id="btn-save-dir">Save</button>
        </div>
        <label class="checkbox-row"><input type="checkbox" id="chk-autofetch" ${state.auto_fetch_artwork ? "checked" : ""} /> Auto-fetch cover artwork for games, shows, anime &amp; movies</label>
        <label class="field-label" for="tmdb-token-input">TMDB API Key or Read Access Token ${state.tmdb_configured ? '<span class="configured-pill">● Configured</span>' : ""}</label>
        <div class="ctrl-row" style="flex-wrap:nowrap">
          <input id="tmdb-token-input" class="text-input" type="password" autocomplete="off" placeholder="${state.tmdb_configured ? "Saved locally — paste to replace" : "Paste TMDB Read Access Token or v3 API Key..."}" />
          <button class="accent-pill" id="btn-save-tmdb">Save</button>
          ${state.tmdb_configured ? '<button class="glass-pill" id="btn-clear-tmdb">Clear</button>' : ""}
        </div>
        <div class="muted small" style="margin-top:6px">Stored locally in SQLite only — never logged or uploaded anywhere except api.themoviedb.org.</div>
        <div class="muted small" style="margin-top:6px">Database: ${esc(state.os_paths.db_path)}</div>
      </div>
      <div class="panel-card">
        <h3>VPN Kill-Switch &amp; Proxy Privacy</h3>
        <label class="checkbox-row"><input type="checkbox" id="chk-ks" ${np.kill_switch_enabled ? "checked" : ""} /> Enable VPN Kill-Switch (pause/block transfers if VPN drops)</label>
        <label class="field-label" for="ks-iface">Required Interface (empty = any VPN)</label>
        <div class="ctrl-row" style="flex-wrap:nowrap">
          <input id="ks-iface" class="text-input" type="text" value="${esc(np.required_interface || "")}" />
          <button class="glass-pill" id="btn-refresh-ifaces">Refresh</button>
        </div>
        <div class="ctrl-row" style="margin-top:8px">
          ${state.detected_interfaces
            .map(
              (i) =>
                `<button class="glass-pill" data-iface="${esc(i.name)}">${esc(i.name)} (${i.is_up ? "UP" : "DOWN"}${i.is_vpn_like ? " VPN" : ""})</button>`
            )
            .join("")}
        </div>
        <label class="field-label" for="ks-proxy">Proxy URL (http://, https://, socks5://)</label>
        <input id="ks-proxy" class="text-input" type="text" placeholder="http://127.0.0.1:8080" value="${esc(np.proxy_url_redacted || "")}" />
        <label class="checkbox-row"><input type="checkbox" id="chk-dht" ${np.disable_dht_on_proxy ? "checked" : ""} /> Disable BitTorrent DHT when proxy is configured</label>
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

    let pendingHttpConns = cc.http_connections;
    let pendingPeerLimit = cc.peer_limit;
    el.querySelectorAll("[data-http-conn]").forEach((b) => {
      b.onclick = () => {
        pendingHttpConns = Number(b.dataset.httpConn);
        el.querySelectorAll("[data-http-conn]").forEach((x) => x.classList.toggle("active", x === b));
      };
    });
    el.querySelectorAll("[data-peer-limit]").forEach((b) => {
      b.onclick = () => {
        pendingPeerLimit = Number(b.dataset.peerLimit);
        el.querySelectorAll("[data-peer-limit]").forEach((x) => x.classList.toggle("active", x === b));
      };
    });
    document.getElementById("btn-save-conn").onclick = () =>
      send({
        cmd: "save_connection_config",
        http_connections: pendingHttpConns,
        listen_port: Math.max(0, Math.min(65535, Number(document.getElementById("listen-port-input").value) || 0)),
        enable_upnp: document.getElementById("chk-upnp").checked,
        enable_utp: document.getElementById("chk-utp").checked,
        peer_limit: pendingPeerLimit,
        allow_upload_and_seeding: document.getElementById("chk-allow-upload").checked,
      });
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
    const clearTmdb = document.getElementById("btn-clear-tmdb");
    if (clearTmdb) clearTmdb.onclick = () => send({ cmd: "save_tmdb_token", token: "" });
    document.getElementById("btn-refresh-ifaces").onclick = () => send({ cmd: "refresh_interfaces" });
    el.querySelectorAll("[data-iface]").forEach((b) => {
      b.onclick = () => {
        document.getElementById("ks-iface").value = b.dataset.iface;
      };
    });
    document.getElementById("btn-save-net").onclick = () =>
      send({
        cmd: "save_network_policy",
        kill_switch_enabled: document.getElementById("chk-ks").checked,
        required_interface: document.getElementById("ks-iface").value,
        proxy_url: document.getElementById("ks-proxy").value,
        disable_dht_on_proxy: document.getElementById("chk-dht").checked,
      });
    document.getElementById("btn-xdg-install").onclick = () => send({ cmd: "install_desktop_entry" });
    document.getElementById("btn-autostart-on").onclick = () => send({ cmd: "set_autostart", enabled: true });
    document.getElementById("btn-autostart-off").onclick = () => send({ cmd: "set_autostart", enabled: false });
  }

  function renderTorrentModal() {
    const modal = document.getElementById("modal-torrent");
    const p = state.pending_torrent;
    if (!p) {
      modal.classList.add("hidden");
      lastPendingHash = null;
      return;
    }
    if (lastPendingHash !== p.info_hash) {
      lastPendingHash = p.info_hash;
      pendingSelected = new Set(p.files.filter((f) => f.selected).map((f) => f.index));
    }
    modal.classList.remove("hidden");
    document.getElementById("torrent-modal-title").textContent = p.name;
    document.getElementById("torrent-modal-meta").textContent = `Info Hash: ${p.info_hash} · Full size: ${formatBytes(p.total_bytes)}`;

    const updateSelectedSummary = () => {
      const selBytes = p.files
        .filter((f) => pendingSelected.has(f.index))
        .reduce((acc, f) => acc + f.length_bytes, 0);
      document.getElementById("torrent-modal-selected").textContent =
        `Selected: ${pendingSelected.size} / ${p.files.length} files (${formatBytes(selBytes)} / ${formatBytes(p.total_bytes)})`;
    };
    updateSelectedSummary();

    const filesEl = document.getElementById("torrent-modal-files");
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

    menu.classList.remove("hidden");
    const rect = menu.getBoundingClientRect();
    const left = Math.max(8, Math.min(x, window.innerWidth - rect.width - 8));
    const top = Math.max(8, Math.min(y, window.innerHeight - rect.height - 8));
    menu.style.left = `${left}px`;
    menu.style.top = `${top}px`;

    document.getElementById("ctx-resume").onclick = () => {
      if (!canResume) return;
      send({ cmd: "start", id: dl.id });
      closeContextMenu();
    };
    document.getElementById("ctx-pause").onclick = () => {
      if (!canPause) return;
      send({ cmd: "pause", id: dl.id });
      closeContextMenu();
    };
    document.getElementById("ctx-stop").onclick = () => {
      if (!canStop) return;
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

  function renderArtworkPicker() {
    const modal = document.getElementById("modal-artwork");
    const picker = state?.artwork_picker;
    if (!picker) {
      modal.classList.add("hidden");
      return;
    }
    modal.classList.remove("hidden");
    const qInput = document.getElementById("artwork-query");
    if (document.activeElement !== qInput) qInput.value = picker.query || "";
    const catSelect = document.getElementById("artwork-category");
    catSelect.value = picker.category || "auto";

    const grid = document.getElementById("artwork-grid");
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
    state = next;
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
    renderViews();
    renderInspector();
    renderTorrentModal();
    renderArtworkPicker();
    renderStatusBar();
  };

  function wireStaticControls() {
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
    closeContextMenu();
    closeAddModal();
    closeRemoveModal();
    if (state?.artwork_picker) send({ cmd: "close_artwork_picker" });
    if (state?.pending_torrent) send({ cmd: "cancel_pending_torrent" });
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
