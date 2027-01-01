(function () {
  "use strict";

  const bt = window.__bt;

  function renderTorrentModal(previous) {
    const modal = document.getElementById("modal-torrent");
    const filesEl = document.getElementById("torrent-modal-files");
    const p = bt.state.pending_torrent;
    if (!p) {
      modal.classList.add("hidden");
      if (bt.lastPendingHash !== null) {
        filesEl.textContent = "";
        bt.pendingSelected.clear();
      }
      bt.lastPendingHash = null;
      return;
    }
    // The info hash fixes the file list. Select All and Select None omit the snapshot.
    const samePreview = bt.lastPendingHash === p.info_hash;
    if (samePreview && previous) return;

    const updateSelectedSummary = () => {
      const selBytes = p.files
        .filter((f) => bt.pendingSelected.has(f.index))
        .reduce((acc, f) => acc + f.length_bytes, 0);
      document.getElementById("torrent-modal-selected").textContent =
        `Selected: ${bt.pendingSelected.size} / ${p.files.length} files (${bt.formatBytes(selBytes)} / ${bt.formatBytes(p.total_bytes)})`;
    };
    if (samePreview) {
      filesEl.querySelectorAll("[data-tfile]").forEach((cb) => {
        cb.checked = bt.pendingSelected.has(Number(cb.dataset.tfile));
      });
      updateSelectedSummary();
      return;
    }

    bt.lastPendingHash = p.info_hash;
    bt.pendingSelected = new Set(p.files.filter((f) => f.selected).map((f) => f.index));
    modal.classList.remove("hidden");
    document.getElementById("torrent-modal-title").textContent = p.name;
    document.getElementById("torrent-modal-meta").textContent = `Info Hash: ${p.info_hash} · Full size: ${bt.formatBytes(p.total_bytes)}`;
    updateSelectedSummary();
    filesEl.scrollTop = 0;
    filesEl.innerHTML = p.files
      .map(
        (f) => `<div class="torrent-file-check">
          <label><input type="checkbox" data-tfile="${f.index}" ${bt.pendingSelected.has(f.index) ? "checked" : ""} /><span class="path">${bt.esc(f.relative_path)}</span></label>
          <span class="muted small">${bt.formatBytes(f.length_bytes)}</span>
        </div>`
      )
      .join("");
    filesEl.querySelectorAll("[data-tfile]").forEach((cb) => {
      cb.onchange = () => {
        const idx = Number(cb.dataset.tfile);
        if (cb.checked) bt.pendingSelected.add(idx);
        else bt.pendingSelected.delete(idx);
        updateSelectedSummary();
      };
    });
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
    bt.removeTargetId = id;
    document.getElementById("remove-modal-text").textContent =
      `Remove "${name}"? Choose what to do with downloaded files on disk:`;
    document.getElementById("modal-remove").classList.remove("hidden");
  }

  function closeRemoveModal() {
    bt.removeTargetId = null;
    document.getElementById("modal-remove").classList.add("hidden");
  }

  function updateContextMenu() {
    const menu = document.getElementById("context-menu");
    if (menu.classList.contains("hidden")) return;
    const dl = bt.downloadsById.get(Number(menu.dataset.downloadId));
    if (!dl) return closeContextMenu();
    document.getElementById("ctx-resume").disabled = !["Paused", "Stopped", "Queued", "Failed"].includes(dl.status);
    document.getElementById("ctx-pause").disabled = !["Downloading", "Checking", "Queued"].includes(dl.status);
    document.getElementById("ctx-stop").disabled = !bt.canStopDownload(dl);
    for (const [attribute, value] of [["data-ctx-down", bt.state.rate_limit_bps], ["data-ctx-up", bt.state.upload_limit_bps], ["data-ctx-prio", dl.priority]]) {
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
      bt.send({ cmd: cmdName, bytes_per_sec: null });
      return;
    }
    const bytesPerSec = Math.round(kbps * 1024);
    if (!Number.isSafeInteger(bytesPerSec) || bytesPerSec <= 0) return;
    bt.send({ cmd: cmdName, bytes_per_sec: bytesPerSec });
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
    const canStop = bt.canStopDownload(dl);
    const curDown = bt.state.rate_limit_bps;
    const curUp = bt.state.upload_limit_bps;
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
      bt.send({ cmd: "start", id: dl.id });
      closeContextMenu();
    };
    document.getElementById("ctx-pause").onclick = () => {
      if (document.getElementById("ctx-pause").disabled) return;
      bt.send({ cmd: "pause", id: dl.id });
      closeContextMenu();
    };
    document.getElementById("ctx-stop").onclick = () => {
      if (document.getElementById("ctx-stop").disabled) return;
      bt.send({ cmd: "stop", id: dl.id });
      closeContextMenu();
    };
    document.getElementById("ctx-details").onclick = () => {
      bt.detailsExpanded = true;
      bt.renderInspector();
      closeContextMenu();
    };
    document.getElementById("ctx-pick-art").onclick = () => {
      closeContextMenu();
      bt.send({ cmd: "search_artwork", id: dl.id, query: dl.name, category: "auto" });
    };
    document.getElementById("ctx-art").onclick = () => {
      bt.send({ cmd: "refresh_artwork", id: dl.id });
      closeContextMenu();
    };
    document.getElementById("ctx-folder").onclick = () => {
      bt.send({ cmd: "open_folder" });
      closeContextMenu();
    };
    const copyEl = document.getElementById("ctx-copy");
    if (copyEl) {
      copyEl.onclick = () => {
        // The raw source never appears in routine snapshots; ask the backend to
        // reveal it once, then copy it when the one-shot value arrives.
        bt.send({ cmd: "copy_source", id: dl.id });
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
        bt.send({ cmd: "set_rate_limit", bytes_per_sec: raw ? Number(raw) : null });
        closeContextMenu();
      };
    });
    menu.querySelectorAll("[data-ctx-up]").forEach((b) => {
      b.onclick = () => {
        const raw = b.dataset.ctxUp;
        bt.send({ cmd: "set_upload_limit", bytes_per_sec: raw ? Number(raw) : null });
        closeContextMenu();
      };
    });
    menu.querySelectorAll("[data-ctx-prio]").forEach((b) => {
      b.onclick = () => {
        bt.send({ cmd: "set_priority", id: dl.id, priority: b.dataset.ctxPrio });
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
    const picker = bt.state?.artwork_picker;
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
        (c) => `<button class="artwork-option" data-art-url="${bt.esc(c.image_url)}">
          <img src="${bt.esc(c.image_url)}" alt="" loading="lazy" />
          <div class="artwork-option-meta">
            <div class="artwork-option-title">${bt.esc(c.title)}</div>
            <div class="artwork-option-sub">${bt.esc(c.source)}${c.year ? " · " + bt.esc(c.year) : ""}</div>
          </div>
        </button>`
      )
      .join("");
    grid.querySelectorAll("[data-art-url]").forEach((btn) => {
      btn.onclick = () =>
        bt.send({
          cmd: "apply_artwork_url",
          id: picker.download_id,
          image_url: btn.dataset.artUrl,
        });
    });
  }

  Object.assign(bt, {
    renderTorrentModal,
    openAddModal,
    closeAddModal,
    openRemoveModal,
    closeRemoveModal,
    updateContextMenu,
    closeContextMenu,
    promptCustomSpeed,
    openContextMenu,
    renderArtworkPicker,
  });
})();
