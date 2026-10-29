import { readFileSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(fileURLToPath(new URL("..", import.meta.url)));
const checkOnly = process.argv.includes("--check");
const unknownArgs = process.argv.slice(2).filter((arg) => arg !== "--check");

if (unknownArgs.length > 0) {
  console.error(`Unknown argument: ${unknownArgs.join(" ")}`);
  process.exit(2);
}

const cargoTomlPath = resolve(root, "Cargo.toml");
const tauriConfigPath = resolve(root, "src-tauri/tauri.conf.json");
const packageJsonPath = resolve(root, "ui/package.json");

function readWorkspaceVersion() {
  const cargoToml = readFileSync(cargoTomlPath, "utf8");
  const section = cargoToml
    .split(/\r?\n\[workspace\.package\]\r?\n/)
    .at(1)
    ?.split(/\r?\n\[/)
    .at(0);

  const version = section
    ?.split(/\r?\n/)
    .map((line) => line.match(/^\s*version\s*=\s*"([^"]+)"\s*$/)?.[1])
    .find(Boolean);

  if (!version) {
    throw new Error("Cargo.toml is missing [workspace.package].version");
  }
  return version;
}

function syncJsonVersion(path, version) {
  const original = readFileSync(path, "utf8");
  const json = JSON.parse(original);
  if (json.version === version) {
    return true;
  }
  json.version = version;
  const updated = `${JSON.stringify(json, null, 2)}\n`;

  if (checkOnly) {
    return false;
  }
  writeFileSync(path, updated);
  return true;
}

const version = readWorkspaceVersion();
const checks = [
  ["src-tauri/tauri.conf.json", syncJsonVersion(tauriConfigPath, version)],
  ["ui/package.json", syncJsonVersion(packageJsonPath, version)],
];
const stale = checks.filter(([, ok]) => !ok).map(([path]) => path);

if (stale.length > 0) {
  console.error(
    `Version drift detected. Run "corepack pnpm --dir ui sync:versions". Stale files: ${stale.join(", ")}`,
  );
  process.exit(1);
}

console.log(`Release version synchronized: ${version}`);
