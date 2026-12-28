import assert from "node:assert/strict";
import { test } from "node:test";
import { openUi } from "./harness.mjs";

const policy = {
  kill_switch_enabled: false, required_interface: "tun0",
  proxy_url_redacted: "socks5://***:***@127.0.0.1:1080", disable_dht_on_proxy: true,
};
const settings = { active_section: "settings", network_policy: policy };
const unchanged = { cmd: "save_network_policy", kill_switch_enabled: false,
  required_interface: "tun0", disable_dht_on_proxy: true };

for (const mask of ["***", "***:***"]) {
  test("an unchanged proxy never submits the " + mask + " display mask", async (t) => {
    const { get, update, messages } = await openUi(t);
    const url = "socks5://" + mask + "@127.0.0.1:1080";
    update({ ...settings, network_policy: { ...policy, proxy_url_redacted: url } });
    get("#chk-ks").click();
    get("#btn-save-net").click();
    assert.deepEqual(messages, [{ ...unchanged, kill_switch_enabled: true }]);
    assert.equal(get("#ks-proxy").value, "");
    assert.match(get("#ks-proxy").placeholder, /127[.]0[.]0[.]1/);
    get("#ks-proxy").value = url;
    get("#btn-save-net").click();
    assert.equal(messages.length, 1);
    assert.equal(get("#ks-proxy").checkValidity(), false);
  });
}

test("replacing a proxy and explicitly clearing it are distinct from an empty draft", async (t) => {
  const { get, update, messages } = await openUi(t);
  update(settings);
  const url = "https://proxy.invalid:8080";
  get("#ks-proxy").value = url;
  get("#btn-save-net").click();
  assert.deepEqual(messages.shift(), { ...unchanged, proxy_url: url });
  update({ ...settings, network_policy: { ...policy, proxy_url_redacted: url } });
  assert.equal(get("#ks-proxy").value, "");
  get("#btn-save-net").click();
  assert.deepEqual(messages.shift(), unchanged);
  get("#ks-clear-proxy").click();
  update({ ...settings, network_policy: { ...policy, proxy_url_redacted: url } });
  get("#btn-save-net").click();
  assert.deepEqual(messages, [{ ...unchanged, proxy_url: "" }]);
});
