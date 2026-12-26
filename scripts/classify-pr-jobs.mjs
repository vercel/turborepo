#!/usr/bin/env node

import { execFileSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import path from "node:path";

const JS_TEST_IGNORED_PREFIXES = [
  "crates/",
  "packages/turbo-repository/",
  "turborepo-tests/",
  "docs/",
  "apps/docs/content/",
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
  "apps/docs/content/",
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
  const devDeps = new Set();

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

    const isDevSection =
      section === "dev-dependencies" ||
      /\.dev-dependencies$/.test(section);
    const isDepSection =
      isDevSection ||
      section === "dependencies" ||
      section === "build-dependencies" ||
      /\.(dependencies|build-dependencies)$/.test(section);

    if (isDepSection) {
      const target = isDevSection ? devDeps : deps;
      // Check for renamed dependency `alias = { package = "real-name", ... }`
      const pkgMatch = line.match(/\bpackage\s*=\s*"([^"]+)"/);
      if (pkgMatch) {
        target.add(pkgMatch[1]);
        continue;
      }
      const keyMatch = line.match(/^([A-Za-z0-9_-]+)\s*=/);
      if (keyMatch) {
        target.add(keyMatch[1]);
      }
    }
  }

  return { packageName, deps, devDeps };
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
        deps: parsed.deps,
        devDeps: parsed.devDeps
      });
    }
  }

  if (!packagesByName.has("turborepo-napi")) {
    throw new Error("Could not find turborepo-napi package in workspace");
  }

  const visited = new Set();
  const prefixes = new Set();
  // Cargo compiles dev-dependencies only for the package under test, never
  // for its dependencies.
  const queue = [{ name: "turborepo-napi", includeDev: true }];

  while (queue.length > 0) {
    const { name, includeDev } = queue.pop();
    if (visited.has(name)) continue;
    visited.add(name);

    const pkg = packagesByName.get(name);
    if (!pkg) continue;
    prefixes.add(pkg.prefix);

    const deps = includeDev ? [...pkg.deps, ...pkg.devDeps] : pkg.deps;
    for (const dep of deps) {
      if (packagesByName.has(dep) && !visited.has(dep)) {
        queue.push({ name: dep, includeDev: false });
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

// Keep the skip list narrow: Rust reads fixtures, config and even files in
// packages/ (for example turbo-types/src/json/frameworks.json).
function affectsRust(file) {
  return !(
    ["README.md", "CONTRIBUTING.md", "AGENTS.md"].includes(file) ||
    file.startsWith("apps/docs/content/") ||
    file.startsWith("docs/link-checker/") ||
    /^packages\/(?!turbo-repository\/)[^/]+\/src\/.+\.tsx?$/.test(file)
  );
}

const ALL_JOBS = { runJsTests: true, runJsNative: true, runRust: true };

export function classifyPrJobs(changedFiles, napiCratePrefixes) {
  if (!changedFiles?.length) return ALL_JOBS;
  return {
    runJsTests: changedFiles.some(affectsJsTests),
    runJsNative: changedFiles.some((file) =>
      affectsJsNative(file, napiCratePrefixes)
    ),
    runRust: changedFiles.some(affectsRust)
  };
}

if (import.meta.url === `file://${process.argv[1]}`) {
  let jobs = ALL_JOBS;
  try {
    // GitHub can regenerate the merge ref after the event. A depth-two
    // checkout contains its parents, but not necessarily the event's base.
    const parents = execFileSync("git", ["show", "-s", "--format=%P", "HEAD"], {
      encoding: "utf8"
    })
      .trim()
      .split(" ");
    const base = parents.length === 2 ? parents[0] : process.env.PR_BASE_SHA;
    if (!/^[a-f0-9]{40}$/.test(base)) throw new Error("Invalid PR base");
    console.log(`scm-base=${base}`);

    // A rename must classify both the old and new path.
    const files = execFileSync(
      "git",
      ["diff", "--name-only", "--no-renames", "-z", base, "HEAD", "--"],
      { encoding: "utf8" }
    )
      .split("\0")
      .filter(Boolean);
    jobs = classifyPrJobs(files, computeNapiCratePrefixes(process.cwd()));
  } catch (error) {
    console.error(
      `::warning::PR job classification failed, running all jobs: ${error.message}`
    );
  }
  console.log(`run-js-tests=${jobs.runJsTests}`);
  console.log(`run-js-native=${jobs.runJsNative}`);
  console.log(`run-rust=${jobs.runRust}`);
}
