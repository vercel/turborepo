#!/usr/bin/env node

import { existsSync, readdirSync, readFileSync } from "node:fs";
import path from "node:path";

const JS_TEST_IGNORED_PREFIXES = [
  "crates/",
  "packages/turbo-repository/",
  "turborepo-tests/",
  "docs/",
  "examples/",
  "benchmark/",
  "scripts/"
];

const JS_TEST_IGNORED_FILES = new Set([
  "Cargo.toml",
  "Cargo.lock",
  "rust-toolchain.toml",
  "deny.toml",
  "clippy.toml",
  "rustfmt.toml",
  "AGENTS.md",
  "README.md",
  "CONTRIBUTING.md",
  "LICENSE"
]);

const JS_NATIVE_IGNORED_PREFIXES = [
  "docs/",
  "examples/",
  "turborepo-tests/",
  "benchmark/",
  "scripts/"
];

const JS_NATIVE_IGNORED_FILES = new Set([
  "deny.toml",
  "clippy.toml",
  "rustfmt.toml",
  "AGENTS.md",
  "README.md",
  "CONTRIBUTING.md",
  "LICENSE"
]);

/**
 * Parse a crate's `Cargo.toml` to extract its package name and any dependency
 * keys declared in `[dependencies]`, `[dev-dependencies]`, `[build-dependencies]`,
 * or target-scoped variants of those tables.
 */
function parseCargoManifest(tomlText) {
  let section = "";
  let packageName;
  const deps = new Set();

  for (const rawLine of tomlText.split(/\r?\n/)) {
    const line = rawLine.replace(/#.*$/, "").trim();
    if (!line) continue;

    const header = line.match(/^\[([^\]]+)\]$/);
    if (header) {
      section = header[1].trim();
      continue;
    }

    if (section === "package") {
      const nameMatch = line.match(/^name\s*=\s*"([^"]+)"/);
      if (nameMatch) {
        packageName = nameMatch[1];
      }
      continue;
    }

    const isDepSection =
      section === "dependencies" ||
      section === "dev-dependencies" ||
      section === "build-dependencies" ||
      /\.(dependencies|dev-dependencies|build-dependencies)$/.test(section);

    if (isDepSection) {
      // Check for renamed dependency `alias = { package = "real-name", ... }`
      const pkgMatch = line.match(/\bpackage\s*=\s*"([^"]+)"/);
      if (pkgMatch) {
        deps.add(pkgMatch[1]);
        continue;
      }
      const keyMatch = line.match(/^([A-Za-z0-9_-]+)\s*=/);
      if (keyMatch) {
        deps.add(keyMatch[1]);
      }
    }
  }

  return { packageName, deps };
}

/**
 * Compute the set of workspace directory prefixes (e.g. `crates/turbopath/`)
 * that `packages/turbo-repository/rust` transitively depends on.
 */
export function computeNapiCratePrefixes(repoRoot) {
  const packagesByName = new Map();
  const candidates = [];

  const cratesDir = path.join(repoRoot, "crates");
  if (existsSync(cratesDir)) {
    for (const entry of readdirSync(cratesDir, { withFileTypes: true })) {
      if (entry.isDirectory()) {
        const manifest = path.join(cratesDir, entry.name, "Cargo.toml");
        if (existsSync(manifest)) {
          candidates.push({ prefix: `crates/${entry.name}/`, manifest });
        }
      }
    }
  }

  const napiManifest = path.join(
    repoRoot,
    "packages/turbo-repository/rust/Cargo.toml"
  );
  if (!existsSync(napiManifest)) {
    throw new Error("Missing packages/turbo-repository/rust/Cargo.toml");
  }
  candidates.push({
    prefix: "packages/turbo-repository/rust/",
    manifest: napiManifest
  });

  for (const { prefix, manifest } of candidates) {
    const parsed = parseCargoManifest(readFileSync(manifest, "utf8"));
    if (parsed.packageName) {
      packagesByName.set(parsed.packageName, {
        prefix,
        deps: parsed.deps
      });
    }
  }

  if (!packagesByName.has("turborepo-napi")) {
    throw new Error("Could not find turborepo-napi package in workspace");
  }

  const visited = new Set();
  const prefixes = new Set();
  const queue = ["turborepo-napi"];

  while (queue.length > 0) {
    const name = queue.pop();
    if (visited.has(name)) continue;
    visited.add(name);

    const pkg = packagesByName.get(name);
    if (!pkg) continue;
    prefixes.add(pkg.prefix);

    for (const dep of pkg.deps) {
      if (packagesByName.has(dep) && !visited.has(dep)) {
        queue.push(dep);
      }
    }
  }

  return prefixes;
}

function affectsJsTests(file) {
  if (JS_TEST_IGNORED_FILES.has(file)) return false;
  if (file.startsWith(".cargo/")) return false;
  return !JS_TEST_IGNORED_PREFIXES.some((prefix) => file.startsWith(prefix));
}

function affectsJsNative(file, napiCratePrefixes) {
  if (file.startsWith("packages/turbo-repository/")) return true;
  if (file.startsWith("packages/")) return false;
  if (JS_NATIVE_IGNORED_FILES.has(file)) return false;
  if (JS_NATIVE_IGNORED_PREFIXES.some((prefix) => file.startsWith(prefix))) {
    return false;
  }
  if (file.startsWith("crates/")) {
    for (const prefix of napiCratePrefixes) {
      if (file.startsWith(prefix)) return true;
    }
    return false;
  }
  return true;
}

/**
 * Decide whether `js_tests` and `js_native_packages` need to run for a PR.
 * Fails closed (`true`) when the changed file list is empty or unreadable.
 */
export function classifyPrJobs(changedFiles, napiCratePrefixes) {
  const files = (changedFiles ?? [])
    .map((file) => String(file).trim())
    .filter(Boolean);

  if (files.length === 0) {
    return { runJsTests: true, runJsNative: true };
  }

  let runJsTests = false;
  let runJsNative = false;

  for (const file of files) {
    if (!runJsTests && affectsJsTests(file)) {
      runJsTests = true;
    }
    if (!runJsNative && affectsJsNative(file, napiCratePrefixes)) {
      runJsNative = true;
    }
    if (runJsTests && runJsNative) break;
  }

  return { runJsTests, runJsNative };
}

if (import.meta.url === `file://${process.argv[1]}`) {
  try {
    const repoRoot = process.env.REPO_ROOT || process.cwd();
    const raw = process.env.CHANGED_FILES ?? "";
    const files = raw.split(/\r?\n/).filter(Boolean);
    const napiPrefixes = computeNapiCratePrefixes(repoRoot);
    const { runJsTests, runJsNative } = classifyPrJobs(files, napiPrefixes);
    console.log(`run-js-tests=${runJsTests}`);
    console.log(`run-js-native=${runJsNative}`);
  } catch (error) {
    // Fail closed if classification fails for any reason.
    console.error(`::warning::PR job classification failed, running all jobs: ${error.message}`);
    console.log("run-js-tests=true");
    console.log("run-js-native=true");
  }
}
