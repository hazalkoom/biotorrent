import assert from "node:assert/strict";
import { download, openUi, test } from "./harness.mjs";

function press(window, key, ctrlKey = false) {
  const event = new window.KeyboardEvent("keydown", { key, ctrlKey, bubbles: true, cancelable: true });
  window.document.activeElement.dispatchEvent(event);
  return event.defaultPrevented;
}

test("bulk actions follow transfer counts even without a selection", async (t) => {
  const { get, update, messages } = await openUi(t);
  const pause = get("#btn-pause-all");
  const resume = get("#btn-resume-all");
  for (const [task, canPause, canResume] of [
    [null, false, false],
    [download(), true, false],
    [download({ status: "Checking", kind: "Torrent" }), true, false],
    [download({ status: "Paused" }), false, true],
    [download({ status: "Queued" }), true, true],
    [download({ status: "Completed", kind: "Torrent", is_seeding: true }), true, false],
    [download({ status: "Completed" }), false, false],
  ]) {
    update({ downloads: task ? [task] : [], selected_id: null });
    const label = task?.is_seeding ? "Seeding" : task?.status || "Empty";
    assert.equal(pause.disabled, !canPause, label);
    assert.equal(resume.disabled, !canResume, label);
    assert.equal(get("#btn-remove-selected").disabled, true, label);
    pause.click();
    resume.click();
    get("#btn-remove-selected").click();
    assert.equal(get("#modal-remove").classList.contains("hidden"), true, label);
    const expected = [];
    if (canPause) expected.push({ cmd: "pause_all" });
    if (canResume) expected.push({ cmd: "resume_all" });
    assert.deepEqual(messages.splice(0), expected, label);
  }
});

test("Remove confirms the original selection and the explicit file choice", async (t) => {
  const { get, update, messages } = await openUi(t);
  const downloads = [download(), download({ id: 2, name: "Second file" })];
  for (const [button, deleteFiles] of [["#btn-remove-keep", false], ["#btn-remove-delete", true]]) {
    update({ downloads, selected_id: 2 });
    assert.equal(get("#btn-remove-selected").disabled, false);
    get("#btn-remove-selected").click();
    assert.equal(get("#modal-remove").classList.contains("hidden"), false);
    assert.match(get("#remove-modal-text").textContent, /Second file/);
    update({ downloads, selected_id: null });
    assert.equal(get("#btn-remove-selected").disabled, true);
    assert.deepEqual(messages, []);
    get(button).click();
    assert.deepEqual(messages.splice(0), [{ cmd: "remove", id: 2, delete_files: deleteFiles }]);
    assert.equal(get("#modal-remove").classList.contains("hidden"), true);
  }
});

test("right-click enables actions for the clicked card before selection updates", async (t) => {
  const { get, update, messages, window } = await openUi(t);
  for (const [status, enabled, is_seeding = false] of [
    ["Downloading", ["pause", "stop"]],
    ["Checking", ["pause"]],
    ["Queued", ["resume", "pause", "stop"]],
    ["Paused", ["resume", "stop"]],
    ["Stopped", ["resume"]],
    ["Failed", ["resume"]],
    ["Completed", []],
    ["Completed", ["stop"], true],
  ]) {
    const task = download({ id: 2, kind: "Torrent", status, is_seeding });
    update({ downloads: [download(), task], selected_id: 1 });
    const event = new window.MouseEvent("contextmenu", { button: 2, bubbles: true, cancelable: true });
    get('.dl-card[data-select-id="2"]').dispatchEvent(event);
    assert.equal(event.defaultPrevented, true);
    assert.equal(get("#context-menu").classList.contains("hidden"), false);
    assert.deepEqual(messages.splice(0), [{ cmd: "select", id: 2 }]);
    for (const action of ["resume", "pause", "stop"]) {
      const button = get(`#ctx-${action}`);
      assert.equal(button.disabled, !enabled.includes(action), `${status} ${action}`);
      if (button.disabled) button.click();
    }
    assert.deepEqual(messages, []);
    if (enabled.length) {
      get(`#ctx-${enabled[0]}`).click();
      const cmd = enabled[0] === "resume" ? "start" : enabled[0];
      assert.deepEqual(messages.splice(0), [{ cmd, id: 2 }]);
    } else {
      press(window, "Escape");
      assert.deepEqual(messages, []);
    }
    assert.equal(get("#context-menu").classList.contains("hidden"), true);
  }
});

test("Space targets the selected download and Delete waits for confirmation", async (t) => {
  const { get, update, messages, window } = await openUi(t);
  update({ downloads: [download()], selected_id: null });
  assert.equal(press(window, " "), false);
  assert.equal(press(window, "Delete"), false);
  assert.equal(get("#modal-remove").classList.contains("hidden"), true);
  assert.deepEqual(messages, []);

  for (const [status, cmd] of [
    ["Downloading", "pause"], ["Checking", "pause"], ["Queued", "pause"],
    ["Paused", "start"], ["Stopped", "start"], ["Failed", "start"], ["Completed", null],
  ]) {
    const task = download({ id: 2, kind: "Torrent", name: "Target", status });
    update({ downloads: [download(), task], selected_id: 2 });
    assert.equal(press(window, " "), true, status);
    assert.deepEqual(messages.splice(0), cmd ? [{ cmd, id: 2 }] : [], status);
  }
  assert.equal(press(window, "Delete"), true);
  assert.equal(get("#modal-remove").classList.contains("hidden"), false);
  assert.match(get("#remove-modal-text").textContent, /Target/);
  press(window, "Escape");
  assert.equal(get("#modal-remove").classList.contains("hidden"), true);
  assert.deepEqual(messages, []);
});

test("Ctrl+O browses, Ctrl+F focuses search and Ctrl+N opens Add until Escape", async (t) => {
  const { get, update, messages, window, document } = await openUi(t);
  update({ downloads: [download()], selected_id: 1 });
  assert.equal(press(window, "o", true), true);
  assert.deepEqual(messages.splice(0), [{ cmd: "browse_torrent" }]);
  assert.equal(press(window, "f", true), true);
  assert.equal(document.activeElement, get("#search-input"));
  assert.equal(press(window, " "), false);
  assert.equal(press(window, "Delete"), false);
  for (const key of ["n", "o", "f"]) {
    assert.equal(press(window, key, true), false, key);
  }
  assert.equal(get("#modal-remove").classList.contains("hidden"), true);
  assert.equal(get("#modal-add").classList.contains("hidden"), true);
  get("#search-input").blur();
  assert.equal(press(window, "n", true), true);
  assert.equal(get("#modal-add").classList.contains("hidden"), false);
  assert.equal(document.activeElement, get("#add-input"));
  press(window, "Escape");
  assert.equal(get("#modal-add").classList.contains("hidden"), true);
  assert.deepEqual(messages, []);
});

test("Settings browser extension button sends install_browser_hosts command", async (t) => {
  const { get, update, messages } = await openUi(t);
  update({ active_section: "settings" });
  get("#btn-browser-hosts").click();
  assert.deepEqual(messages, [{ cmd: "install_browser_hosts" }]);
});
