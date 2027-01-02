(function () {
  "use strict";

  const bt = window.__bt;

  function updateBulkActionButtons() {
    const counts = bt.state?.counts || {};
    const canPauseAll = (counts.active || 0) + (counts.queued || 0) + (counts.seeding || 0) > 0;
    const canResumeAll = (counts.paused || 0) + (counts.queued || 0) > 0;
    const pauseBtn = document.getElementById("btn-pause-all");
    const resumeBtn = document.getElementById("btn-resume-all");
    const removeBtn = document.getElementById("btn-remove-selected");
    if (pauseBtn) pauseBtn.disabled = !canPauseAll;
    if (resumeBtn) resumeBtn.disabled = !canResumeAll;
    if (removeBtn) removeBtn.disabled = !bt.state?.selected_id;
  }

  function renderSidebar() {
    const sec = bt.state.active_section || "all";
    document.querySelectorAll("[data-section]").forEach((btn) => {
      btn.classList.toggle("active", btn.dataset.section === sec);
    });
    bt.setBadge("badge-all", bt.state.counts.all, sec === "all");
    bt.setBadge("badge-active", bt.state.counts.active, sec === "active");
    bt.setBadge("badge-seeding", bt.state.counts.seeding, sec === "seeding");
    bt.setBadge("badge-completed", bt.state.counts.completed, sec === "completed");

    bt.renderSparkline(document.getElementById("sidebar-sparkline"),
      bt.state.speed_history,
      "sideSparkGrad"
    );
    document.getElementById("sidebar-up").textContent = "↑ " + bt.formatBytes(bt.state.total_upload_bps) + "/s";
    document.getElementById("sidebar-down").textContent = "↓ " + bt.formatBytes(bt.state.total_download_bps) + "/s";
    document.getElementById("sidebar-quota").textContent = bt.state.quota_warning
      ? "Quota: " + bt.state.quota_warning
      : "Usage: " + bt.formatBytes(bt.state.month_downloaded_bytes);
  }

  function renderViews(previous) {
    const sec = bt.state.active_section || "all";
    const isDownloads = ["all", "active", "queued", "paused", "completed", "seeding"].includes(sec);
    document.getElementById("view-downloads").classList.toggle("hidden", !isDownloads);
    document.getElementById("view-quota").classList.toggle("hidden", sec !== "quota");
    document.getElementById("view-settings").classList.toggle("hidden", sec !== "settings");
    document.getElementById("view-about").classList.toggle("hidden", sec !== "about");

    const hero = document.getElementById("hero-card");
    if (hero) hero.classList.toggle("hidden", bt.heroHidden || sec !== "all");

    if (isDownloads) renderDownloadsList(sec);
    if (sec === "quota") renderQuotaView(previous);
    if (sec === "settings") renderSettingsView(previous);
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
      if (ev.target.closest("[data-stop-id]")) return bt.send({ cmd: "stop", id });
      const toggle = ev.target.closest("[data-toggle-id]");
      if (toggle) return bt.send({ cmd: toggle.dataset.active === "true" ? "pause" : "start", id });
      if (ev.target.closest("[data-expand-id]")) bt.detailsExpanded = true;
      bt.send({ cmd: "select", id });
    };
    card.oncontextmenu = (ev) => {
      ev.preventDefault();
      bt.send({ cmd: "select", id });
      const dl = bt.state.downloads.find((item) => item.id === id);
      if (dl) bt.openContextMenu(dl, ev.clientX, ev.clientY);
    };
    return card;
  }

  function patchCard(card, dl) {
    card.classList.toggle("selected", bt.state.selected_id === dl.id);
    bt.setText(card.querySelector(".dl-title"), dl.name);
    bt.patchProgress(card, dl, dl.status === "Checking");
    bt.renderCardMetrics(card.querySelector(".dl-metrics"), dl);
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
      bt.setText(action, "⏹");
    } else {
      const active = bt.isActiveStatus(dl.status);
      delete action.dataset.stopId;
      action.dataset.toggleId = dl.id;
      action.dataset.active = active;
      action.title = active ? "Pause" : "Resume";
      bt.setText(action, active ? "⏸" : "▶");
    }
  }

  function renderDownloadsList(sec) {
    const titles = {
      all: "Active Downloads", active: "Active Downloads", queued: "Queued Downloads",
      paused: "Paused Downloads", completed: "Completed", seeding: "Seeding",
    };
    bt.setText(document.getElementById("section-heading"), `${titles[sec]} (${bt.state.downloads.length})`);
    updateBulkActionButtons();
    const list = document.getElementById("downloads-list");
    const empty = list.querySelector(".empty-state");
    if (!bt.state.downloads.length) {
      if (empty) return;
      bt.cards.clear();
      list.innerHTML = `<div class="empty-state">
        <p>No downloads here yet. Paste an HTTP/HTTPS URL, magnet link, or drop a <strong>.torrent</strong> file anywhere in this window.</p>
        <button class="accent-pill" id="btn-empty-add">Add Download</button>
      </div>`;
      document.getElementById("btn-empty-add").onclick = bt.openAddModal;
      return;
    }
    empty?.remove();
    bt.reconcile(list, bt.cards, bt.state.downloads, "id", createCard, patchCard);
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
    button.onclick = () => bt.send({
      cmd: "toggle_torrent_file", id: bt.inspected.id, file_index: index, download: button.dataset.dlNext === "true",
    });
    return row;
  }

  function patchFileRow(row, file) {
    const pct = Math.min(100, Math.max(0, Number(file.progress_percent) || 0)).toFixed(0);
    bt.setText(row.querySelector(".file-row-name"), file.relative_path);
    bt.setText(row.querySelector(".file-row-meta"),
      `${bt.formatBytes(file.done_bytes)} / ${bt.formatBytes(file.length_bytes)} (${pct}%) · ${file.state}`);
    row.querySelector(".mini-bar-fill").style.width = pct + "%";
    const button = row.querySelector("button");
    button.dataset.dlNext = !file.selected;
    button.classList.toggle("dl", !file.selected);
    bt.setText(button, file.selected ? "Skip" : "Download");
  }

  function mountInspector(body) {
    bt.fileRows.clear();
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
      bt.detailsExpanded = !bt.detailsExpanded;
      updateDetails(body);
    };
    document.getElementById("btn-insp-stop").onclick = () => bt.send({ cmd: "stop", id: bt.inspected.id });
    document.getElementById("btn-insp-pick-art").onclick = () =>
      bt.send({ cmd: "search_artwork", id: bt.inspected.id, query: bt.inspected.name, category: "auto" });
    document.getElementById("btn-insp-art").onclick = () => bt.send({ cmd: "refresh_artwork", id: bt.inspected.id });
    document.getElementById("btn-insp-remove").onclick = () => bt.openRemoveModal(bt.inspected.id, bt.inspected.name);
    body.querySelectorAll("[data-prio]").forEach((btn) => {
      btn.onclick = () => bt.send({ cmd: "set_priority", id: bt.inspected.id, priority: btn.dataset.prio });
    });
    document.getElementById("btn-files-all").onclick = () => bt.send({ cmd: "set_all_torrent_files", id: bt.inspected.id, download: true });
    document.getElementById("btn-files-none").onclick = () => bt.send({ cmd: "set_all_torrent_files", id: bt.inspected.id, download: false });
  }

  function updateDetails(body) {
    bt.setText(document.getElementById("btn-toggle-details"), bt.detailsExpanded ? "Hide Details ⌃" : "Show Details ⌄");
    body.querySelector(".insp-expanded").classList.toggle("hidden", !bt.detailsExpanded);
  }

  function patchInspector(body, dl) {
    bt.patchProgress(body, dl, false);
    bt.setText(body.querySelector(".insp-title"), dl.name);
    body.querySelector(".status-pill").className = `status-pill ${bt.displayStatusClass(dl)}`;
    bt.setText(body.querySelector(".status-label"), bt.displayStatusLabel(dl));
    bt.renderInspectorMetrics(body, dl);
    bt.setText(document.getElementById("insp-peers"), dl.peers);
    bt.setText(document.getElementById("insp-priority"), dl.priority);
    body.querySelectorAll("[data-prio]").forEach((button) => {
      button.classList.toggle("active", button.dataset.prio === dl.priority);
    });
    const stop = document.getElementById("btn-insp-stop");
    stop.disabled = !bt.canStopDownload(dl);
    let toggle = document.getElementById("btn-insp-toggle");
    if (dl.status === "Completed") {
      toggle?.remove();
    } else {
      if (!toggle) {
        toggle = document.createElement("button");
        toggle.id = "btn-insp-toggle";
        toggle.className = "accent-pill";
        toggle.onclick = () => bt.send({ cmd: bt.isActiveStatus(bt.inspected.status) ? "pause" : "start", id: bt.inspected.id });
        stop.before(toggle);
      }
      bt.setText(toggle, bt.isActiveStatus(dl.status) ? "Pause" : "Resume");
    }
  }

  function renderInspector() {
    const empty = document.getElementById("inspector-empty");
    const body = document.getElementById("inspector-body");
    const dl = bt.state.downloads.find((d) => d.id === bt.state.selected_id) || bt.state.downloads[0];
    empty.classList.toggle("hidden", !!dl);
    body.classList.toggle("hidden", !dl);
    if (!dl) {
      bt.inspected = null;
      bt.fileRows.clear();
      body.replaceChildren();
      return;
    }
    if (bt.inspected?.id !== dl.id) mountInspector(body);
    bt.inspected = dl;
    patchInspector(body, dl);
    updateDetails(body);
    const files = dl.files || [];
    body.querySelector(".file-summary-box").classList.toggle("hidden", !files.length);
    bt.setText(document.getElementById("file-total"), `Full Torrent: ${bt.formatBytes(dl.full_bytes)} (${files.length} files)`);
    bt.setText(document.getElementById("file-selected"),
      `Selected to Download: ${bt.formatBytes(dl.selected_bytes)} (${files.filter((f) => f.selected).length} files)`);
    bt.reconcile(document.getElementById("inspector-files"), bt.fileRows, files, "index", createFileRow, patchFileRow);
  }

  function renderQuotaView(previous) {
    const prev = previous?.active_section === "quota" ? previous : null;
    if (!prev) mountQuotaView(document.getElementById("view-quota"));
    if (prev?.month_downloaded_bytes !== bt.state.month_downloaded_bytes) {
      document.getElementById("quota-usage").textContent = bt.formatBytes(bt.state.month_downloaded_bytes);
    }
    const limitMb = (bytes) => (bytes ? Math.round(bytes / (1024 * 1024)) : "");
    bt.syncField("quota-mb", prev && limitMb(prev.monthly_limit_bytes), limitMb(bt.state.monthly_limit_bytes));
    bt.syncField("quota-autopause", prev?.auto_pause_on_limit, bt.state.auto_pause_on_limit);
    bt.syncPills("data-rate", prev?.rate_limit_bps, bt.state.rate_limit_bps);
    bt.syncPills("data-uprate", prev?.upload_limit_bps, bt.state.upload_limit_bps);
    bt.syncPills("data-conc", prev?.max_concurrent, bt.state.max_concurrent);
    if (prev?.seeding_policy !== bt.state.seeding_policy) {
      document.getElementById("btn-seed-always").classList.toggle("active", bt.state.seeding_policy === "seed_until_stopped");
      document.getElementById("btn-seed-stop").classList.toggle("active", bt.state.seeding_policy === "stop_on_completion");
    }
    if (!bt.sameRows(prev?.schedules, bt.state.schedules, ["id", "name", "enabled", "start", "end", "action"])) {
      renderSchedules();
    }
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
        bt.send({ cmd: "set_rate_limit", bytes_per_sec: raw ? Number(raw) : null });
      };
    });
    el.querySelectorAll("[data-uprate]").forEach((b) => {
      b.onclick = () => {
        const raw = b.dataset.uprate;
        bt.send({ cmd: "set_upload_limit", bytes_per_sec: raw ? Number(raw) : null });
      };
    });
    el.querySelectorAll("[data-conc]").forEach((b) => {
      b.onclick = () => bt.send({ cmd: "set_max_concurrent", max: Number(b.dataset.conc) });
    });
    document.getElementById("btn-save-quota").onclick = () => {
      const raw = document.getElementById("quota-mb").value.trim();
      const mb = raw ? Number(raw) * 1024 * 1024 : null;
      const auto = document.getElementById("quota-autopause").checked;
      bt.send({ cmd: "set_quota_policy", monthly_limit_bytes: mb, auto_pause_on_limit: auto });
    };
    document.getElementById("btn-reset-quota").onclick = () => bt.send({ cmd: "reset_quota" });
    document.getElementById("btn-seed-always").onclick = () =>
      bt.send({ cmd: "set_seeding_policy", policy: "seed_until_stopped" });
    document.getElementById("btn-seed-stop").onclick = () =>
      bt.send({ cmd: "set_seeding_policy", policy: "stop_on_completion" });
    el.querySelectorAll("[data-preset]").forEach((b) => {
      b.onclick = () => bt.send({ cmd: "add_schedule_preset", preset: b.dataset.preset });
    });
  }

  function renderSchedules() {
    const el = document.getElementById("quota-schedules");
    el.innerHTML = bt.state.schedules.length
      ? bt.state.schedules
          .map(
            (r) => `<div class="file-row">
              <div class="file-row-info"><div class="file-row-name">${bt.esc(r.name)} [${bt.esc(r.start)}–${bt.esc(r.end)}]</div><div class="file-row-meta">${r.enabled ? "Enabled" : "Disabled"} · ${bt.esc(r.action)}</div></div>
              <button class="file-action" data-sched-toggle="${bt.esc(r.id)}">Toggle</button>
              <button class="file-action" data-sched-rm="${bt.esc(r.id)}">Remove</button>
            </div>`
          )
          .join("")
      : `<div class="muted small">No schedules configured.</div>`;
    el.querySelectorAll("[data-sched-toggle]").forEach((b) => {
      b.onclick = () => bt.send({ cmd: "toggle_schedule", id: Number(b.dataset.schedToggle) });
    });
    el.querySelectorAll("[data-sched-rm]").forEach((b) => {
      b.onclick = () => bt.send({ cmd: "remove_schedule", id: Number(b.dataset.schedRm) });
    });
  }

  function renderSettingsView(previous) {
    const prev = previous?.active_section === "settings" ? previous : null;
    if (!prev) mountSettingsView(document.getElementById("view-settings"));
    const cc = bt.connectionConfig(bt.state);
    const old = prev && bt.connectionConfig(prev);
    bt.syncPills("data-http-conn", old?.http_connections, cc.http_connections);
    bt.syncPills("data-peer-limit", old?.peer_limit, cc.peer_limit);
    bt.syncField("listen-port-input", old?.listen_port, cc.listen_port);
    bt.syncField("chk-upnp", old?.enable_upnp, cc.enable_upnp);
    bt.syncField("chk-utp", old?.enable_utp, cc.enable_utp);
    bt.syncField("chk-allow-upload", old?.allow_upload_and_seeding, cc.allow_upload_and_seeding);
    if (old?.active_listen_port !== cc.active_listen_port) {
      const listener = document.getElementById("listen-status");
      listener.className = cc.active_listen_port ? "configured-pill" : "muted small";
      listener.textContent = cc.active_listen_port ? `● Listening on ${cc.active_listen_port}` : "(Listener idle)";
    }
    bt.syncField("save-dir-input", prev?.save_dir, bt.state.save_dir);
    bt.syncField("chk-autofetch", prev?.auto_fetch_artwork, bt.state.auto_fetch_artwork);
    if (prev?.tmdb_configured !== bt.state.tmdb_configured) {
      document.getElementById("tmdb-status").classList.toggle("hidden", !bt.state.tmdb_configured);
      document.getElementById("btn-clear-tmdb").classList.toggle("hidden", !bt.state.tmdb_configured);
      document.getElementById("tmdb-token-input").placeholder = bt.state.tmdb_configured
        ? "Saved locally — paste to replace" : "Paste TMDB Read Access Token or v3 API Key...";
    }
    if (prev?.os_paths.db_path !== bt.state.os_paths.db_path) {
      document.getElementById("db-path").textContent = bt.state.os_paths.db_path;
    }
    const np = bt.state.network_policy;
    const prior = prev?.network_policy;
    bt.syncField("chk-ks", prior?.kill_switch_enabled, np.kill_switch_enabled);
    bt.syncField("ks-iface", prior && (prior.required_interface ?? ""), np.required_interface ?? "");
    bt.syncField("chk-dht", prior?.disable_dht_on_proxy, np.disable_dht_on_proxy);
    if (!bt.sameRows(prev?.detected_interfaces, bt.state.detected_interfaces, ["name", "is_up", "is_vpn_like"])) {
      renderInterfaces();
    }
    syncProxy(prior?.proxy_url_redacted, np.proxy_url_redacted);
  }

  function renderInterfaces() {
    const row = document.getElementById("interface-row");
    row.innerHTML = bt.state.detected_interfaces
      .map(
        (i) =>
          `<button class="glass-pill" data-iface="${bt.esc(i.name)}">${bt.esc(i.name)} (${i.is_up ? "UP" : "DOWN"}${i.is_vpn_like ? " VPN" : ""})</button>`
      )
      .join("");
    row.querySelectorAll("[data-iface]").forEach((button) => {
      button.onclick = () => {
        document.getElementById("ks-iface").value = button.dataset.iface;
      };
    });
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
      const submitted = bt.proxyUrl(proxy.value.trim());
      if (!submitted || submitted !== bt.proxyUrl(saved)) return;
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
          <button class="glass-pill" id="btn-browser-hosts">Enable Browser Extension (Chrome/Brave/Edge/Firefox)</button>
          <button class="glass-pill" id="btn-autostart-on">Enable Start with OS</button>
          <button class="glass-pill" id="btn-autostart-off">Disable Start with OS</button>
        </div>
      </div>`;

    for (const attribute of ["data-http-conn", "data-peer-limit"]) {
      el.querySelectorAll(`[${attribute}]`).forEach((button) => {
        button.onclick = () => bt.syncPills(attribute, undefined, button.getAttribute(attribute));
      });
    }
    document.getElementById("btn-save-conn").onclick = () => {
      // Keep saved values outside the presets unless the user picked a pill.
      const cc = bt.connectionConfig(bt.state);
      bt.send({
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
      bt.send({ cmd: "set_save_dir", path: document.getElementById("save-dir-input").value });
    document.getElementById("chk-autofetch").onchange = (e) =>
      bt.send({ cmd: "set_auto_fetch_artwork", enabled: e.target.checked });
    document.getElementById("btn-save-tmdb").onclick = () => {
      const val = document.getElementById("tmdb-token-input").value.trim();
      if (!val) return;
      bt.send({ cmd: "save_tmdb_token", token: val });
      document.getElementById("tmdb-token-input").value = "";
    };
    document.getElementById("btn-clear-tmdb").onclick = () => bt.send({ cmd: "save_tmdb_token", token: "" });
    document.getElementById("btn-refresh-ifaces").onclick = () => bt.send({ cmd: "refresh_interfaces" });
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
      if (replacement && !bt.proxyUrl(replacement)) {
        proxy.setCustomValidity("Enter an HTTP, HTTPS, SOCKS5 or SOCKS5H proxy URL without credentials.");
        proxy.reportValidity();
        return;
      }
      const updateProxy = clear.checked || replacement !== "";
      if (updateProxy) proxy.dataset.submitted = "true";
      bt.send({
        cmd: "save_network_policy",
        kill_switch_enabled: document.getElementById("chk-ks").checked,
        required_interface: document.getElementById("ks-iface").value,
        ...(updateProxy && { proxy_url: replacement }),
        disable_dht_on_proxy: document.getElementById("chk-dht").checked,
      });
    };
    document.getElementById("btn-xdg-install").onclick = () => bt.send({ cmd: "install_desktop_entry" });
    document.getElementById("btn-browser-hosts").onclick = () => bt.send({ cmd: "install_browser_hosts" });
    document.getElementById("btn-autostart-on").onclick = () => bt.send({ cmd: "set_autostart", enabled: true });
    document.getElementById("btn-autostart-off").onclick = () => bt.send({ cmd: "set_autostart", enabled: false });
  }

  function renderStatusBar() {
    document.getElementById("status-summary").textContent =
      `${bt.state.counts.active} active downloads · ${bt.state.counts.seeding} seeding · Usage: ${bt.formatBytes(bt.state.month_downloaded_bytes)}`;
    const peerDot = document.getElementById("peer-dot");
    const online = bt.state.counts.active > 0 || bt.state.total_peers > 0;
    peerDot.classList.toggle("online", online);
    document.getElementById("status-peers").textContent = online
      ? `Connected to ${bt.state.total_peers} peers`
      : "Idle";

    const toast = document.getElementById("banner-toast");
    if (bt.state.last_error) {
      toast.textContent = bt.state.last_error;
      toast.className = "toast error";
    } else if (bt.state.status_message) {
      toast.textContent = bt.state.status_message;
      toast.className = "toast";
    } else {
      toast.className = "toast hidden";
    }
  }

  Object.assign(bt, {
    updateBulkActionButtons,
    renderSidebar,
    renderViews,
    createCard,
    patchCard,
    renderDownloadsList,
    createFileRow,
    patchFileRow,
    mountInspector,
    updateDetails,
    patchInspector,
    renderInspector,
    renderQuotaView,
    mountQuotaView,
    renderSchedules,
    renderSettingsView,
    renderInterfaces,
    syncProxy,
    mountSettingsView,
    renderStatusBar,
  });
})();
