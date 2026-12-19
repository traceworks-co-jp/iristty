import assert from "node:assert/strict";
import test from "node:test";
import { directoryBreadcrumbs, formatFileSize } from "../src/components/sftpPresentation.ts";

test("file sizes use decimal human-readable units and preserve small values", () => {
  for (const [bytes, expected] of [
    [0, "0 B"], [999, "999 B"], [1000, "1 KB"], [1200000, "1.2 MB"], [1000000000, "1 GB"],
  ]) {
    assert.equal(formatFileSize(bytes, "en"), expected);
  }
});

test("breadcrumbs retain exact home-relative navigation targets", () => {
  assert.deepEqual(directoryBreadcrumbs(""), []);
  assert.deepEqual(directoryBreadcrumbs("docs/日本語/report folder"), [
    { name: "docs", path: "docs" },
    { name: "日本語", path: "docs/日本語" },
    { name: "report folder", path: "docs/日本語/report folder" },
  ]);
});

