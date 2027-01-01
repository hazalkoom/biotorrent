(function () {
  "use strict";

  const bt = window.__bt;

  window.__biotorrentUpdate = function (next) {
    const previous = bt.state;
    bt.state = next;
    // Error and idle snapshots can predate the drop. Only its matching reply acknowledges it.
    if (bt.awaitingDropRequestId !== null && bt.state.drop_request_id === bt.awaitingDropRequestId) bt.awaitingDropRequestId = null;
    bt.downloadsById.clear();
    bt.filesByDownload.clear();
    for (const dl of bt.state.downloads) {
      bt.downloadsById.set(dl.id, dl);
      bt.filesByDownload.set(dl.id, new Map((dl.files || []).map((file) => [file.index, file])));
    }
    if (bt.state.revealed_source_url && navigator.clipboard?.writeText) {
      navigator.clipboard.writeText(bt.state.revealed_source_url).catch(() => {});
    }
    document.documentElement.dataset.theme = bt.state.theme || "dark";
    const searchEl = document.getElementById("search-input");
    if (document.activeElement !== searchEl && searchEl.value !== bt.state.search_query) {
      searchEl.value = bt.state.search_query || "";
    }
    document.getElementById("search-clear").classList.toggle("hidden", !(bt.state.search_query || "").length);
    bt.renderSidebar();
    bt.renderViews(previous);
    bt.renderInspector();
    bt.renderTorrentModal(previous);
    bt.renderArtworkPicker(previous);
    bt.renderStatusBar();
    bt.updateContextMenu();
  };

  window.__biotorrentProgress = function (patch) {
    if (!bt.state) return bt.send({ cmd: "get_state" });
    const { downloads, file_updates, active_listen_port, ...metrics } = patch;
    const previous = bt.state;
    bt.state = { ...bt.state, ...metrics, connection_config: { ...bt.state.connection_config, active_listen_port } };
    for (const update of downloads) {
      const dl = bt.downloadsById.get(update.id);
      if (!dl) return bt.send({ cmd: "get_state" });
      // Card summaries intentionally omit unchanged file metadata.
      const { files, ...summary } = update;
      Object.assign(dl, summary);
      const card = bt.cards.get(dl.id);
      if (card && !document.getElementById("view-downloads").classList.contains("hidden")) bt.patchCard(card, dl);
      if (bt.inspected?.id === dl.id) bt.patchInspector(document.getElementById("inspector-body"), dl);
    }
    for (const update of file_updates) {
      const file = bt.filesByDownload.get(update.download_id)?.get(update.index);
      if (!file) return bt.send({ cmd: "get_state" });
      file.done_bytes = update.done_bytes;
      file.progress_percent = update.progress_percent;
      file.state = update.state;
      const row = bt.fileRows.get(update.index);
      if (bt.inspected?.id === update.download_id && row) bt.patchFileRow(row, file);
    }
    if (bt.inspected) bt.renderInspectorMetrics(document.getElementById("inspector-body"), bt.inspected);
    bt.renderSidebar();
    bt.updateBulkActionButtons();
    if (bt.state.active_section === "settings") bt.renderSettingsView(previous);
    if (bt.state.active_section === "quota") bt.renderQuotaView(previous);
    bt.renderStatusBar();
    bt.updateContextMenu();
  };

  function wireStaticControls() {
    bt.wireDropControls();
    document.querySelectorAll("[data-section]").forEach((btn) => {
      btn.addEventListener("click", () =>
        bt.send({ cmd: "set_section", section: btn.dataset.section })
      );
    });
    document.getElementById("btn-focus-search").onclick = () => document.getElementById("search-input").focus();
    document.getElementById("btn-open-add").onclick = bt.openAddModal;
    document.getElementById("btn-hero-add").onclick = bt.openAddModal;
    document.getElementById("btn-close-add").onclick = bt.closeAddModal;
    document.getElementById("btn-cancel-add").onclick = bt.closeAddModal;
    document.getElementById("btn-hide-hero").onclick = () => {
      bt.heroHidden = true;
      document.getElementById("hero-card").classList.add("hidden");
    };
    document.getElementById("btn-theme-toggle").onclick = () => bt.send({ cmd: "toggle_theme" });
    document.getElementById("btn-pause-all").onclick = () => bt.send({ cmd: "pause_all" });
    document.getElementById("btn-resume-all").onclick = () => bt.send({ cmd: "resume_all" });
    document.getElementById("btn-remove-selected").onclick = () => {
      if (!bt.state?.selected_id) return;
      const dl = bt.state.downloads.find((d) => d.id === bt.state.selected_id);
      if (dl) bt.openRemoveModal(dl.id, dl.name);
    };
    document.getElementById("btn-browse-top").onclick = () => bt.send({ cmd: "browse_torrent" });
    document.getElementById("btn-browse-modal").onclick = () => {
      bt.closeAddModal();
      bt.send({ cmd: "browse_torrent" });
    };
    document.getElementById("btn-open-folder").onclick = () => bt.send({ cmd: "open_folder" });

    document.getElementById("search-input").addEventListener("input", (e) => {
      bt.send({ cmd: "set_search", query: e.target.value });
    });
    document.getElementById("search-clear").onclick = () => bt.send({ cmd: "set_search", query: "" });

    const setAddKind = (kind) => {
      bt.addKind = kind;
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
      if (!bt.state) return;
      const cc = bt.state.connection_config || {};
      const counts = bt.state.counts || {};
      const summary = [
        "BioTorrent Diagnostics (secret-free)",
        `Theme: ${bt.state.theme}`,
        `Section: ${bt.state.active_section}`,
        `Downloads: total=${counts.all || 0}, active=${counts.active || 0}, paused=${counts.paused || 0}, completed=${counts.completed || 0}`,
        `HTTP Connections: ${cc.http_connections ?? 4}`,
        `Upload & Seeding: ${cc.allow_upload_and_seeding ? "enabled" : "disabled"}`,
        `UPnP: ${cc.enable_upnp ? "enabled" : "disabled"} | uTP: ${cc.enable_utp ? "enabled" : "disabled"}`,
        `Listener Port: ${cc.active_listen_port ?? "idle"} (configured=${cc.listen_port ?? 51413})`,
        `Peer Limit: ${cc.peer_limit ?? 100}`,
        `TMDB Configured: ${bt.state.tmdb_configured ? "yes" : "no"}`,
        `Last Error: ${bt.state.last_error || "none"}`,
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
      bt.send({ cmd: "add_download", input, kind: bt.addKind });
      document.getElementById("add-input").value = "";
      bt.closeAddModal();
    };
    document.getElementById("add-input").addEventListener("keydown", (e) => {
      if (e.key === "Enter") document.getElementById("btn-submit-add").click();
    });

    document.getElementById("btn-close-torrent").onclick = () => bt.send({ cmd: "cancel_pending_torrent" });
    document.getElementById("btn-cancel-torrent").onclick = () => bt.send({ cmd: "cancel_pending_torrent" });
    document.getElementById("btn-torrent-all").onclick = () => {
      if (!bt.state?.pending_torrent) return;
      bt.pendingSelected = new Set(bt.state.pending_torrent.files.map((f) => f.index));
      bt.renderTorrentModal();
    };
    document.getElementById("btn-torrent-none").onclick = () => {
      bt.pendingSelected.clear();
      bt.renderTorrentModal();
    };
    document.getElementById("btn-confirm-torrent").onclick = () => {
      bt.send({ cmd: "confirm_pending_torrent", selected_indices: Array.from(bt.pendingSelected) });
    };

    document.getElementById("btn-close-remove").onclick = bt.closeRemoveModal;
    document.getElementById("btn-cancel-remove").onclick = bt.closeRemoveModal;
    document.getElementById("btn-remove-keep").onclick = () => {
      if (bt.removeTargetId !== null) bt.send({ cmd: "remove", id: bt.removeTargetId, delete_files: false });
      bt.closeRemoveModal();
    };
    document.getElementById("btn-remove-delete").onclick = () => {
      if (bt.removeTargetId !== null) bt.send({ cmd: "remove", id: bt.removeTargetId, delete_files: true });
      bt.closeRemoveModal();
    };
    document.getElementById("btn-close-artwork").onclick = () => bt.send({ cmd: "close_artwork_picker" });
    document.getElementById("btn-cancel-artwork").onclick = () => bt.send({ cmd: "close_artwork_picker" });
    document.getElementById("btn-search-artwork").onclick = () => {
      const picker = bt.state?.artwork_picker;
      if (!picker) return;
      const query = document.getElementById("artwork-query").value.trim();
      const category = document.getElementById("artwork-category").value;
      bt.send({ cmd: "search_artwork", id: picker.download_id, query, category });
    };
    document.getElementById("artwork-query").addEventListener("keydown", (e) => {
      if (e.key === "Enter") document.getElementById("btn-search-artwork").click();
    });
    document.getElementById("btn-local-artwork").onclick = () => {
      const picker = bt.state?.artwork_picker;
      if (picker) bt.send({ cmd: "pick_local_artwork", id: picker.download_id });
    };

    document.addEventListener("click", (e) => {
      if (!e.target.closest("#context-menu")) bt.closeContextMenu();
    });
    document.addEventListener("keydown", handleGlobalKeydown);
  }

  function handleEscapeKey() {
    bt.resetDropZone();
    const reader = bt.dropReader;
    bt.dropReader = null;
    if (reader) reader.abort();
    const cancelDroppedPreview = bt.awaitingDropRequestId !== null || Boolean(bt.state?.drop_import_pending);
    bt.awaitingDropRequestId = null;
    bt.closeContextMenu();
    bt.closeAddModal();
    bt.closeRemoveModal();
    if (bt.state?.artwork_picker) bt.send({ cmd: "close_artwork_picker" });
    if (bt.state?.pending_torrent || cancelDroppedPreview) bt.send({ cmd: "cancel_pending_torrent" });
  }

  function handleCtrlShortcut(e) {
    const key = e.key.toLowerCase();
    if (key === "n") {
      e.preventDefault();
      bt.openAddModal();
      return true;
    }
    if (key === "o") {
      e.preventDefault();
      bt.send({ cmd: "browse_torrent" });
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
    if (!bt.state?.selected_id) return;
    const dl = bt.state.downloads.find((d) => d.id === bt.state.selected_id);
    if (!dl) return;
    if (e.key === " ") {
      e.preventDefault();
      const canPause = ["Downloading", "Checking", "Queued"].includes(dl.status);
      const canStart = ["Paused", "Stopped", "Failed"].includes(dl.status);
      if (canPause) bt.send({ cmd: "pause", id: dl.id });
      else if (canStart) bt.send({ cmd: "start", id: dl.id });
    } else if (e.key === "Delete") {
      e.preventDefault();
      bt.openRemoveModal(dl.id, dl.name);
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
    bt.send({ cmd: "get_state" });
  });
})();
