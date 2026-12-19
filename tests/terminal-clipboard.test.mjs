import assert from "node:assert/strict";
import test from "node:test";
import { allowTerminalKeyEvent, readTerminalClipboard } from "../src/components/terminalClipboard.ts";

const key = (key, modifiers = {}) => ({
  key, ctrlKey: false, metaKey: false, altKey: false, shiftKey: false, ...modifiers,
});

test("paste shortcuts bypass xterm so Ctrl+V cannot become shell-side clipboard input", () => {
  for (const event of [
    key("v", { ctrlKey: true }),
    key("V", { ctrlKey: true, shiftKey: true }),
    key("v", { metaKey: true }),
    key("Insert", { shiftKey: true }),
  ]) {
    assert.equal(allowTerminalKeyEvent(event), false);
  }
  for (const event of [
    key("v"), key("c", { ctrlKey: true }), key("Insert"),
    key("v", { ctrlKey: true, altKey: true }),
  ]) {
    assert.equal(allowTerminalKeyEvent(event), true);
  }
});

test("clipboard input preserves zero-width, directional, CSI and OSC bytes for backend assessment", () => {
  for (const text of [
    "echo hello\u200b \u202eworld",
    "\x1b[2Jwhoami\x1b]0;injected-title\x07",
  ]) {
    assert.deepEqual(readTerminalClipboard({
      types: ["text/plain"],
      getData(format) {
        assert.equal(format, "text/plain");
        return text;
      },
    }), { ok: true, text });
  }
});

test("missing, empty and non-text clipboard data return explicit failure reasons", () => {
  assert.deepEqual(readTerminalClipboard(null), { ok: false, error: { reason: "unavailable" } });
  assert.deepEqual(readTerminalClipboard({ types: ["text/plain"], getData: () => "" }),
    { ok: false, error: { reason: "empty" } });
  assert.deepEqual(readTerminalClipboard({ types: ["image/png"], getData: () => "" }),
    { ok: false, error: { reason: "noText" } });
});

test("clipboard access exceptions keep their reason instead of producing an empty preview", () => {
  const result = readTerminalClipboard({
    types: ["text/plain"],
    getData() { throw new Error("Clipboard access denied"); },
  });
  assert.deepEqual(result, {
    ok: false,
    error: { reason: "failed", detail: "Clipboard access denied" },
  });
});
