(function () {
  "use strict";

  const bt = window.__bt;
  const maxDroppedTorrentBytes = 8 * 1024 * 1024;
  const maxDroppedInputBytes = 16 * 1024;

  function setDropZone(visible) {
    const zone = document.getElementById("drop-zone");
    zone.classList.toggle("hidden", !visible);
    zone.setAttribute("aria-hidden", String(!visible));
  }

  function resetDropZone() {
    bt.dragDepth = 0;
    setDropZone(false);
  }

  function dropError(reason) {
    bt.send({ cmd: "drop_error", reason });
  }

  function createDropRequestId() {
    bt.dropRequestCounter += 1;
    const fallback = Date.now().toString(36) + "-" + bt.dropRequestCounter.toString(36);
    if (typeof window.crypto?.randomUUID !== "function") return fallback;
    try {
      const id = window.crypto.randomUUID();
      return typeof id === "string" && id.length > 0 && id.length <= 64 ? id : fallback;
    } catch (_err) { // NOSONAR — randomUUID can throw in restricted WebView contexts; timestamp+counter fallback is intentional.
      return fallback;
    }
  }

  function sendTorrentDrop(command) {
    bt.awaitingDropRequestId = createDropRequestId();
    bt.send({ ...command, request_id: bt.awaitingDropRequestId });
  }

  function hasPendingTorrentDrop() {
    return bt.dropReader !== null || bt.awaitingDropRequestId !== null || Boolean(bt.state?.drop_import_pending || bt.state?.pending_torrent);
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
    bt.dropReader = reader;
    const failed = () => {
      if (bt.dropReader !== reader) return;
      bt.dropReader = null;
      dropError("read_failed");
    };
    reader.onerror = failed;
    reader.onabort = failed;
    reader.onload = () => {
      // Escape detaches the reader before aborting. A late event cannot reopen a preview.
      if (bt.dropReader !== reader) return;
      if (!(reader.result instanceof ArrayBuffer)) return failed();
      bt.dropReader = null;
      const bytes = new Uint8Array(reader.result);
      if (!bytes.length) return dropError("read_failed");
      if (bytes.length > maxDroppedTorrentBytes) return dropError("too_large");
      sendTorrentDrop({ cmd: "drop_torrent", name: file.name, bytes: Array.from(bytes) });
    };
    try {
      reader.readAsArrayBuffer(file); // NOSONAR — FileReader provides synchronous abort() on Escape and preserves existing error/race handling.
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
    bt.send({ cmd: "drop_input", input: inputs[0] });
  }

  function wireDropControls() {
    document.addEventListener("dragenter", (event) => {
      event.preventDefault();
      if (!event.dataTransfer) return;
      bt.dragDepth += 1;
      setDropZone(true);
    });
    document.addEventListener("dragover", (event) => {
      event.preventDefault();
      if (event.dataTransfer) event.dataTransfer.dropEffect = "copy";
    });
    document.addEventListener("dragleave", (event) => {
      event.preventDefault();
      if (event.target === document.documentElement && !event.relatedTarget) return resetDropZone();
      bt.dragDepth = Math.max(0, bt.dragDepth - 1);
      if (!bt.dragDepth) resetDropZone();
    });
    document.addEventListener("drop", handleDrop);
    document.addEventListener("dragend", resetDropZone);
    window.addEventListener("blur", resetDropZone);
  }

  Object.assign(bt, {
    setDropZone,
    resetDropZone,
    dropError,
    createDropRequestId,
    sendTorrentDrop,
    hasPendingTorrentDrop,
    readDroppedTorrent,
    handleDrop,
    wireDropControls,
  });
})();
