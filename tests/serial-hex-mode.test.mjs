import assert from "node:assert/strict";
import test from "node:test";
import { toggleSerialHexMode } from "../src/serialHexMode.ts";

const tab = (tabId, kind, backendSessionId, status = "ready") => ({
  tabId, target: { kind }, backendSessionId, status, hexMode: false,
});

test("HEX toggling changes only the selected serial session and preserves other tab identities", () => {
  const tabs = [
    tab("one", "serial", "serial-1"),
    tab("two", "serial", "serial-2"),
    tab("ssh", "ssh", "ssh-1"),
    tab("local", "local", "local-1"),
  ];
  const first = toggleSerialHexMode(tabs, "one", "serial-1");
  assert.equal(first[0].hexMode, true);
  assert.equal(tabs[0].hexMode, false);
  assert.strictEqual(first[1], tabs[1]);
  assert.strictEqual(first[2], tabs[2]);
  assert.strictEqual(first[3], tabs[3]);

  const second = toggleSerialHexMode(first, "two", "serial-2");
  assert.equal(second[0].hexMode, true);
  assert.equal(second[1].hexMode, true);
  assert.equal(toggleSerialHexMode(second, "one", "serial-1")[0].hexMode, false);
});

test("non-serial, unavailable, closed, and replaced sessions cannot be toggled", () => {
  const tabs = [
    tab("serial", "serial", "serial-new"),
    tab("connecting", "serial", null, "connecting"),
    tab("closed", "serial", "serial-closed", "closed"),
    tab("ssh", "ssh", "ssh-1"),
    tab("local", "local", "local-1"),
  ];
  for (const [tabId, sessionId] of [
    ["serial", "serial-old"], ["missing", "serial-new"],
    ["connecting", ""], ["closed", "serial-closed"],
    ["ssh", "ssh-1"], ["local", "local-1"],
  ]) {
    assert.strictEqual(toggleSerialHexMode(tabs, tabId, sessionId), tabs);
  }
});

test("stale actions cannot affect a closed or reconnected tab", () => {
  const original = [tab("one", "serial", "serial-1"), tab("two", "serial", "serial-2")];
  const enabled = toggleSerialHexMode(original, "one", "serial-1");
  const remaining = enabled.filter((item) => item.tabId !== "one");
  assert.strictEqual(toggleSerialHexMode(remaining, "one", "serial-1"), remaining);

  const reconnected = [{ ...enabled[0], backendSessionId: "serial-3" }, enabled[1]];
  assert.strictEqual(toggleSerialHexMode(reconnected, "one", "serial-1"), reconnected);
  assert.equal(toggleSerialHexMode(reconnected, "one", "serial-3")[0].hexMode, false);
});
