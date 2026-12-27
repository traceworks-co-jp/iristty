import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { resolve } from "node:path";

const source = resolve(
  "src-tauri/icons/iristty-aperture-icon-white-artifact.png",
);
const output = resolve("src-tauri/icons");

if (!existsSync(source)) {
  console.error(`Icon source not found: ${source}`);
  process.exit(1);
}

const cli = resolve("node_modules/@tauri-apps/cli/tauri.js");
const result = spawnSync(
  process.execPath,
  [
    cli,
    "icon",
    source,
    "--fit",
    "contain",
    "--output",
    output,
  ],
  { stdio: "inherit" },
);

if (result.error) {
  console.error(result.error);
  process.exit(1);
}

process.exit(result.status ?? 1);
