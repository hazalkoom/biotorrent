import assert from "node:assert/strict";
import { test } from "node:test";
import { download, openUi } from "./harness.mjs";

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

for (const [button, command] of [
  ["#ctx-down-custom", "set_rate_limit"],
  ["#ctx-up-custom", "set_upload_limit"],
]) {
  test(command + " preserves the cap for invalid input and serializes valid limits", async (t) => {
    const ui = await openUi(t);
    ui.update({ downloads: [download({ status: "Paused" })], selected_id: 1 });
    for (const [input, bytes] of cases) {
      ui.get(".dl-card").dispatchEvent(new ui.window.MouseEvent("contextmenu", { bubbles: true }));
      ui.messages.length = 0;
      ui.window.prompt = () => input;
      ui.get(button).click();
      const expected = bytes === undefined ? [] : [{ cmd: command, bytes_per_sec: bytes }];
      assert.deepEqual(ui.messages, expected, command + " for " + JSON.stringify(input));
    }
  });
}
