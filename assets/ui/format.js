(function () {
  "use strict";

  const bt = (window.__bt = {
    state: null,
    addKind: "http",
    detailsExpanded: false,
    heroHidden: false,
    removeTargetId: null,
    pendingSelected: new Set(),
    lastPendingHash: null,
    dragDepth: 0,
    dropReader: null,
    awaitingDropRequestId: null,
    dropRequestCounter: 0,
    cards: new Map(),
    fileRows: new Map(),
    downloadsById: new Map(),
    filesByDownload: new Map(),
    inspected: null,
  });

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

  function statusClass(status) {
    const s = String(status || "").toLowerCase();
    if (s === "completed") return "completed";
    if (s === "paused") return "paused";
    if (s === "queued") return "queued";
    if (s === "failed") return "failed";
    if (s === "stopped") return "stopped";
    return "downloading";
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

  function canStopDownload(dl) {
    if (dl.status === "Checking" || dl.status === "Stopped" || dl.status === "Failed") {
      return false;
    }
    return dl.status !== "Completed" || dl.is_seeding === true;
  }

  function setText(node, value) {
    const text = String(value ?? "");
    if (node.textContent !== text) node.textContent = text;
  }

  function setBadge(id, value, active) {
    const el = document.getElementById(id);
    if (!el) return;
    el.textContent = String(value ?? 0);
    el.classList.toggle("muted", !active && (value ?? 0) === 0);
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
    if (dl.status === "Downloading") renderSparkline(spark, bt.state.speed_history, "inspSparkGrad");
  }

  function placeBefore(parent, node, next) {
    if (next) next.before(node);
    else parent.append(node);
  }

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
        placeBefore(parent, node, next);
      } else if (node !== next) {
        if (parent.moveBefore) parent.moveBefore(node, next);
        else placeBefore(parent, node, next);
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

  function proxyUrl(value) {
    try {
      const url = new URL(value);
      if (!["http:", "https:", "socks5:", "socks5h:"].includes(url.protocol)) return null;
      return url.hostname && !url.username && !url.password ? url.href : null;
    } catch {
      return null;
    }
  }

  Object.assign(bt, {
    send,
    esc,
    formatBytes,
    renderSparkline,
    isActiveStatus,
    statusClass,
    displayStatusLabel,
    displayStatusClass,
    canStopDownload,
    setText,
    setBadge,
    cardMetrics,
    renderCardMetrics,
    inspectorMetrics,
    renderInspectorMetrics,
    reconcile,
    patchProgress,
    syncField,
    syncPills,
    sameRows,
    connectionConfig,
    proxyUrl,
  });
})();
