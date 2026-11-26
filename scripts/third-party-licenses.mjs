#!/usr/bin/env node
// Write the license notices the app shows under More > Licenses (D4, D14): Effortline's own
// GPLv3 text; every Rust crate compiled into the macOS app and every build crate that vendors C
// code into it; and every JavaScript package in the bundle, each with its license, and each
// distinct license text once.
// Run it before each release: `pnpm --dir apps/desktop licenses`.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const repo = join(dirname(fileURLToPath(import.meta.url)), "..");
const output = join(repo, "apps/desktop/public/third-party-licenses.txt");
const target = "aarch64-apple-darwin";
const LICENSE_FILE = /^(licen[cs]e|copying|notice|unlicense)([-._].*)?$/i;

/** License files in a package folder and in its folders one level down, for vendored sources. */
function licenseFiles(folder) {
  const found = [];
  const scan = (dir, depth) => {
    let entries;
    try {
      entries = readdirSync(dir, { withFileTypes: true });
    } catch {
      return;
    }
    for (const entry of entries.sort((a, b) => a.name.localeCompare(b.name))) {
      const path = join(dir, entry.name);
      if (entry.isFile() && LICENSE_FILE.test(entry.name)) found.push(path);
      else if (entry.isDirectory() && depth === 0 && !entry.name.startsWith("."))
        scan(path, 1);
    }
  };
  scan(folder, 0);
  return found.filter((path) => statSync(path).size < 512 * 1024);
}

function rustCrates() {
  const metadata = JSON.parse(
    execFileSync(
      "cargo",
      ["metadata", "--format-version", "1", "--locked", "--filter-platform", target],
      { cwd: repo, maxBuffer: 256 * 1024 * 1024 },
    ).toString(),
  );
  const packages = new Map(metadata.packages.map((pkg) => [pkg.id, pkg]));
  const nodes = new Map(metadata.resolve.nodes.map((node) => [node.id, node]));
  const root = metadata.packages.find((pkg) => pkg.name === "effortline-desktop").id;
  const shipped = new Set();
  const stack = [root];
  while (stack.length > 0) {
    const id = stack.pop();
    if (shipped.has(id)) continue;
    shipped.add(id);
    for (const dep of nodes.get(id).deps) {
      const kinds = dep.dep_kinds.map((kind) => kind.kind);
      // Normal dependencies are compiled in. A build crate named *-src vendors C sources that
      // are compiled in too, but its own dependencies are build tools, so it is not walked.
      if (kinds.includes(null)) stack.push(dep.pkg);
      else if (kinds.includes("build") && packages.get(dep.pkg).name.endsWith("-src"))
        shipped.add(dep.pkg);
    }
  }
  return [...shipped]
    .map((id) => packages.get(id))
    .filter((pkg) => pkg.source !== null)
    .map((pkg) => ({
      name: pkg.name,
      version: pkg.version,
      license: pkg.license ?? "see the license file",
      files: licenseFiles(dirname(pkg.manifest_path)),
    }));
}

function javascriptPackages() {
  const listing = JSON.parse(
    execFileSync("pnpm", ["licenses", "list", "--prod", "--json"], {
      cwd: join(repo, "apps/desktop"),
      maxBuffer: 64 * 1024 * 1024,
    }).toString(),
  );
  return Object.values(listing)
    .flat()
    .flatMap((pkg) =>
      pkg.versions.map((version, index) => ({
        name: pkg.name,
        version,
        license: pkg.license,
        files: licenseFiles(pkg.paths[index] ?? pkg.paths[0]),
      })),
    );
}

const byName = (a, b) => a.name.localeCompare(b.name) || a.version.localeCompare(b.version);
const rust = rustCrates().sort(byName);
const javascript = javascriptPackages().sort(byName);

// Each distinct license text once, with the packages that use it.
const texts = new Map();
for (const pkg of [...rust, ...javascript]) {
  for (const file of pkg.files) {
    const text = readFileSync(file, "utf8").replace(/\r\n/g, "\n").trim();
    const key = createHash("sha256").update(text).digest("hex");
    if (!texts.has(key)) texts.set(key, { text, users: new Set() });
    texts.get(key).users.add(`${pkg.name} ${pkg.version}`);
  }
}

const list = (packages) =>
  packages.map((pkg) => `  ${pkg.name} ${pkg.version}: ${pkg.license}`).join("\n");
const sections = [
  "Third-party software in Effortline",
  "",
  "Effortline is free software under the GNU General Public License, version 3. It includes the",
  "software below, each under its own license.",
  "",
  `Rust crates (${rust.length})`,
  list(rust),
  "",
  `JavaScript packages (${javascript.length})`,
  list(javascript),
  "",
  "Effortline's license",
  "",
  readFileSync(join(repo, "LICENSE"), "utf8").trim(),
  "",
  "License texts",
  ...[...texts.values()]
    .sort((a, b) => [...a.users][0].localeCompare([...b.users][0]))
    .map(
      ({ text, users }) =>
        `\n${"=".repeat(72)}\nUsed by: ${[...users].sort().join(", ")}\n${"=".repeat(72)}\n\n${text}`,
    ),
];
writeFileSync(output, `${sections.join("\n")}\n`);
const missing = [...rust, ...javascript].filter((pkg) => pkg.files.length === 0);
console.log(
  `Wrote ${rust.length} crates, ${javascript.length} packages, and ${texts.size} license texts to ${output}.`,
);
if (missing.length > 0)
  console.log(
    `No license file in ${missing.length}: ${missing.map((pkg) => `${pkg.name} ${pkg.version} (${pkg.license})`).join(", ")}`,
  );
