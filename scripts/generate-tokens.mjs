import { readFileSync, writeFileSync, mkdirSync } from "node:fs";
import { resolve, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = dirname(fileURLToPath(import.meta.url));
const rootDir = resolve(__dirname, "..");
const tokensPath = resolve(rootDir, "design/tokens.json");
const outPath = resolve(rootDir, "src/styles/tokens.css");

const raw = JSON.parse(readFileSync(tokensPath, "utf8"));

function flattenEntries(obj, prefix = []) {
  const entries = [];
  for (const [key, value] of Object.entries(obj)) {
    const kebab = key.replace(/[A-Z]/g, (m) => `-${m.toLowerCase()}`);
    const next = [...prefix, kebab];
    if (value !== null && typeof value === "object" && !("size" in value)) {
      entries.push(...flattenEntries(value, next));
    } else if (value !== null && typeof value === "object" && "size" in value) {
      entries.push([`${next.join("-")}-size`, value.size]);
      entries.push([`${next.join("-")}-line-height`, value.lineHeight]);
    } else {
      entries.push([next.join("-"), String(value)]);
    }
  }
  return entries;
}

const baseVars = [
  ...flattenEntries(raw.spacing, ["space"]),
  ...flattenEntries(raw.radius, ["radius"]),
  ...flattenEntries(raw.typography.fontFamily, ["font"]),
  ...flattenEntries(raw.typography.fontSize, ["text"]),
  ...flattenEntries(raw.typography.fontWeight, ["weight"]),
];

const darkVars = flattenEntries(raw.themes.dark);
const hcDarkVars = flattenEntries(raw.themes.highContrastDark);

const renderBlock = (selector, pairs) =>
  `${selector} {\n${pairs.map(([k, v]) => `  --iris-${k}: ${v};`).join("\n")}\n}\n`;

const header = `/* AUTO-GENERATED FROM design/tokens.json — DO NOT EDIT DIRECTLY */\n\n`;
const css =
  header +
  renderBlock(":root, [data-theme='dark']", [...baseVars, ...darkVars]) +
  "\n" +
  renderBlock("[data-theme='high-contrast-dark']", hcDarkVars);

mkdirSync(dirname(outPath), { recursive: true });
writeFileSync(outPath, css, "utf8");
console.log(`Generated ${outPath}`);
