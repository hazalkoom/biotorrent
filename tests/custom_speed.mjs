// Exercise both context-menu handlers and the serialized WebView messages offline.
const messages = [];
const controls = new Map();
const noop = () => undefined;
const card = {
  dataset: { selectId: "1" },
  addEventListener(event, handler) {
    if (event === "contextmenu") this.openMenu = handler;
  },
};
globalThis.window = {
  innerWidth: 800,
  innerHeight: 600,
  ipc: { postMessage: (json) => messages.push(JSON.parse(json)) },
};
globalThis.document = {
  documentElement: { dataset: {} },
  addEventListener: noop,
  querySelectorAll: () => [],
  getElementById(id) {
    if (!controls.has(id)) {
      controls.set(id, {
        classList: { add: noop, remove: noop, toggle: noop },
        style: {},
        getBoundingClientRect: () => ({ width: 240, height: 360 }),
        querySelectorAll: (selector) => selector === "[data-select-id]" ? [card] : [],
      });
    }
    return controls.get(id);
  },
};
await import("../assets/ui/app.js");
globalThis.window.__biotorrentUpdate({
  counts: { all: 1 },
  downloads: [{ id: 1, status: "Paused" }],
  rate_limit_bps: 1024,
  upload_limit_bps: 2048,
});
card.openMenu({ preventDefault: noop, clientX: 10, clientY: 10 });

// undefined means no command at all. A null payload deliberately removes the cap.
const cases = [
  [null, undefined],
  ["", null],
  ["  ", null],
  ["0", null],
  [" 0.00 ", null],
  ["0e-999", null],
  ["-1", undefined],
  ["invalid", undefined],
  ["1e-999", undefined],
  ["-1e-999", undefined],
  ["0.0001", undefined],
  ["0.00048828124", undefined],
  ["0.00048828125", 1], // Half a byte rounds up.
  ["0.0009765625", 1],
  ["1.2", 1229],
  [" 500 ", 512000],
  ["8796093022207.9990234375", Number.MAX_SAFE_INTEGER],
  ["8796093022208", undefined],
  ["1e306", undefined],
  ["1e999", undefined],
];
const failures = [];
for (const [button, cmd] of [
  ["ctx-down-custom", "set_rate_limit"],
  ["ctx-up-custom", "set_upload_limit"],
]) {
  for (const [input, bytes] of cases) {
    messages.length = 0;
    globalThis.prompt = () => input;
    controls.get(button).onclick();
    const matches = bytes === undefined
      ? messages.length === 0
      : messages.length === 1 && messages[0].cmd === cmd && messages[0].bytes_per_sec === bytes;
    if (!matches) {
      const expected = bytes === undefined ? [] : [{ cmd, bytes_per_sec: bytes }];
      failures.push(`${cmd} for ${JSON.stringify(input)} expected ${JSON.stringify(expected)}, got ${JSON.stringify(messages)}`);
    }
  }
}
if (failures.length) throw new Error(failures.join("\n"));
