#!/usr/bin/env node

// Opt-in, read-only history replay for Turborepo Rust test selection.
//
// Usage:
//   node scripts/replay-rust-selection.mjs \
//     --checkout <path> --rev <revision> --count <n> --out <dir> \
//     [--turbo <path>] [--package <name>] [--inventory <tip-tests.json>] \
//     [--offline] [--no-compilation] [--no-additional-readers] \
//     [--no-split-tasks] [--keep-worktree]
//
// Isolates snapshots in a clean disposable linked worktree without modifying
// the source checkout, invokes the real `turbo` production entry point with
// the host PackageGraph, and separates exact inventories from tip-weighted
// case estimates, all changes from Rust edits, and compilation from execution.

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";

export const REPORT_SCHEMA = "turbotrace-rust-selection-replay";
export const REPORT_VERSION = 1;
const CARGO_SELECTION_REPORT_ENV = "TURBO_TRACE_CARGO_SELECTION_REPORT";
const MAX_BUFFER = 1 << 29;
const SPLIT_TASK_NAMES = [
  "test:unit",
  "test:integration",
  "test:doc",
  "test:examples"
];

export function usage() {
  return [
    "Usage: node scripts/replay-rust-selection.mjs --checkout <path> --rev <rev> --count <n> --out <dir> [options]",
    "",
    "Options:",
    "  --checkout <path>         Source git checkout (read-only; replayed in a disposable worktree)",
    "  --rev <revision>          Tip git revision to walk first-parent history from (default: HEAD)",
    "  --count <n>               Number of first-parent commits to replay (required positive integer)",
    "  --out <dir>               New output directory for rows.jsonl, rows.csv, summary.json, report.md (must not exist)",
    "  --turbo <path>            Path to the turbo binary (default: <checkout>/target/release/turbo or PATH)",
    "  --package <name>          Turborepo package name for the Cargo workspace (default: Cargo.toml [workspace.metadata].name)",
    "  --inventory <path>        Optional tip case-inventory JSON for separate tip-weighted case estimates",
    "  --offline                 Pass --offline to the full Cargo unit-graph baseline too",
    "  --no-compilation          Skip narrowed Cargo unit-graph compilation/feature comparison",
    "  --no-additional-readers   Skip `turbo trace why --summary --tests cargo-test --json` per commit",
    "  --no-split-tasks          Skip split-task narrowing check at the tip commit",
    "  --keep-worktree           Keep the disposable worktree after exiting",
    "  -h, --help                Show this help text"
  ].join("\n");
}

export function parseArgs(argv) {
  const options = {
    checkout: null,
    rev: "HEAD",
    count: null,
    out: null,
    turbo: null,
    packageName: null,
    inventory: null,
    offline: false,
    checkCompilation: true,
    additionalReaders: true,
    checkSplitTasks: true,
    keepWorktree: false,
    help: false
  };

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    const next = () => {
      if (i + 1 >= argv.length) {
        throw new Error(`Missing value for ${arg}`);
      }
      i += 1;
      return argv[i];
    };
    switch (arg) {
      case "-h":
      case "--help":
        options.help = true;
        break;
      case "--checkout":
        options.checkout = next();
        break;
      case "--rev":
        options.rev = next();
        break;
      case "--count": {
        const raw = next();
        const parsed = Number.parseInt(raw, 10);
        if (!/^\d+$/.test(raw) || parsed <= 0) {
          throw new Error(`--count must be a positive integer (got ${raw})`);
        }
        options.count = parsed;
        break;
      }
      case "--out":
        options.out = next();
        break;
      case "--turbo":
        options.turbo = next();
        break;
      case "--package":
        options.packageName = next();
        break;
      case "--inventory":
        options.inventory = next();
        break;
      case "--offline":
        options.offline = true;
        break;
      case "--no-compilation":
        options.checkCompilation = false;
        break;
      case "--no-additional-readers":
        options.additionalReaders = false;
        break;
      case "--no-split-tasks":
        options.checkSplitTasks = false;
        break;
      case "--keep-worktree":
        options.keepWorktree = true;
        break;
      default:
        throw new Error(`Unknown argument: ${arg}`);
    }
  }

  if (options.help) {
    return options;
  }
  if (!options.checkout) {
    throw new Error("Missing required flag: --checkout <path>");
  }
  if (!options.count) {
    throw new Error("Missing required flag: --count <n>");
  }
  if (!options.out) {
    throw new Error("Missing required flag: --out <dir>");
  }
  return options;
}

function runCommand(cmd, args, opts = {}) {
  try {
    return execFileSync(cmd, args, {
      cwd: opts.cwd,
      env: opts.env ?? process.env,
      encoding: opts.encoding ?? "utf8",
      input: opts.input,
      maxBuffer: MAX_BUFFER,
      stdio: ["pipe", "pipe", "pipe"]
    });
  } catch (error) {
    const stderr =
      typeof error.stderr === "string"
        ? error.stderr.trim()
        : Buffer.isBuffer(error.stderr)
          ? error.stderr.toString("utf8").trim()
          : "";
    const stdout =
      typeof error.stdout === "string"
        ? error.stdout.trim()
        : Buffer.isBuffer(error.stdout)
          ? error.stdout.toString("utf8").trim()
          : "";
    const detail = stderr || stdout || error.message;
    const status = error.status ?? "error";
    throw new Error(`${cmd} ${args.join(" ")} failed (exit ${status}): ${detail}`);
  }
}

function runCommandWithStderr(cmd, args, opts = {}) {
  // Capture both stdout and stderr cleanly by redirecting stderr to a temp file
  // so `turbo run --dry=json` keeps pure JSON on stdout while preserving notes.
  const stderrFile = path.join(
    os.tmpdir(),
    `replay-stderr-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}.log`
  );
  const fd = fs.openSync(stderrFile, "w");
  try {
    const stdout = execFileSync(cmd, args, {
      cwd: opts.cwd,
      env: opts.env ?? process.env,
      encoding: "utf8",
      maxBuffer: MAX_BUFFER,
      stdio: ["ignore", "pipe", fd]
    });
    fs.closeSync(fd);
    const stderr = fs.readFileSync(stderrFile, "utf8");
    return { stdout, stderr };
  } catch (error) {
    try {
      fs.closeSync(fd);
    } catch {
      // already closed
    }
    const stderr = fs.existsSync(stderrFile)
      ? fs.readFileSync(stderrFile, "utf8").trim()
      : "";
    const stdout = typeof error.stdout === "string" ? error.stdout.trim() : "";
    const status = error.status ?? "error";
    throw new Error(
      `${cmd} ${args.join(" ")} failed (exit ${status}): ${stderr || stdout || error.message}`
    );
  } finally {
    fs.rmSync(stderrFile, { force: true });
  }
}

export function parseRustToolchainChannel(text) {
  if (!text) {
    return null;
  }
  const tomlMatch = text.match(/^\s*channel\s*=\s*["']([^"']+)["']/m);
  if (tomlMatch) {
    return tomlMatch[1].trim();
  }
  const plain = text
    .split(/\r?\n/)
    .map((line) => line.replace(/#.*/, "").trim())
    .find(Boolean);
  if (plain && !plain.includes("=") && !plain.startsWith("[")) {
    return plain;
  }
  return null;
}

export function validateToolchain({
  requiredChannel,
  rustcVersion,
  rustcVerbose,
  cargoVersion,
  unitGraphError
}) {
  if (!rustcVersion || !cargoVersion) {
    throw new Error(
      "Missing Rust toolchain: both `rustc` and `cargo` must be executable."
    );
  }
  if (requiredChannel) {
    const dateMatch = requiredChannel.match(/^nightly-(\d{4}-\d{2}-\d{2})$/);
    if (dateMatch) {
      const expectedDate = dateMatch[1];
      if (!rustcVersion.includes("nightly")) {
        throw new Error(
          `Toolchain mismatch: repository pins ${requiredChannel}, but active rustc is "${rustcVersion.trim()}".`
        );
      }
      // Rust nightly builds are stamped one day before the channel release date
      // (for example channel nightly-2026-07-03 ships rustc dated 2026-07-02).
      const expectedMs = Date.parse(`${expectedDate}T00:00:00Z`);
      const actualMatch = rustcVersion.match(/(\d{4}-\d{2}-\d{2})\)/);
      if (actualMatch) {
        const actualMs = Date.parse(`${actualMatch[1]}T00:00:00Z`);
        const deltaDays = Math.round((expectedMs - actualMs) / 86_400_000);
        if (deltaDays < 0 || deltaDays > 2) {
          throw new Error(
            `Toolchain mismatch: repository pins ${requiredChannel}, but active rustc is "${rustcVersion.trim()}".`
          );
        }
      }
    } else if (
      requiredChannel === "nightly" &&
      !rustcVersion.includes("nightly")
    ) {
      throw new Error(
        `Toolchain mismatch: repository pins nightly, but active rustc is "${rustcVersion.trim()}".`
      );
    }
  }
  if (unitGraphError) {
    throw new Error(
      `Cargo --unit-graph preflight failed (nightly Cargo with -Z unstable-options --unit-graph is required): ${unitGraphError}`
    );
  }
  const hostMatch = rustcVerbose?.match(/^host:\s*(.+)$/m);
  return {
    os: process.platform,
    arch: process.arch,
    rustc_host: hostMatch ? hostMatch[1].trim() : null,
    rustc_version: rustcVersion.trim(),
    cargo_version: cargoVersion.trim(),
    required_toolchain: requiredChannel ?? null
  };
}

function parseTomlStringArray(body, key) {
  const regex = new RegExp(`^\\s*${key}\\s*=\\s*\\[([\\s\\S]*?)\\]`, "m");
  const match = body.match(regex);
  if (!match) {
    return [];
  }
  const values = [];
  for (const item of match[1].matchAll(/["']([^"']+)["']/g)) {
    values.push(item[1]);
  }
  return values;
}

export function parseWorkspaceTestConfig(cargoTomlText) {
  const sections = new Map();
  let current = "";
  const lines = cargoTomlText.split(/\r?\n/);
  for (const rawLine of lines) {
    const line = rawLine.replace(/#.*$/, "");
    const header = line.match(/^\s*\[([^\]]+)\]\s*$/);
    if (header) {
      current = header[1].trim();
      if (!sections.has(current)) {
        sections.set(current, []);
      }
      continue;
    }
    if (sections.has(current)) {
      sections.get(current).push(line);
    }
  }

  const metadataBody = (sections.get("workspace.metadata") ?? []).join("\n");
  const nameMatch = metadataBody.match(/^\s*name\s*=\s*["']([^"']+)["']/m);
  const testBody = (sections.get("workspace.metadata.turborepo.test") ?? []).join(
    "\n"
  );

  return {
    workspaceName: nameMatch ? nameMatch[1].trim() : null,
    excludePatterns: parseTomlStringArray(testBody, "exclude"),
    skipSubstrings: parseTomlStringArray(testBody, "skip")
  };
}

export function matchesGlobPattern(value, pattern) {
  const escaped = pattern.replace(/[.+?^${}()|[\]\\]/g, "\\$&");
  const regex = new RegExp(`^${escaped.replace(/\*/g, ".*")}$`);
  return regex.test(value);
}

export function expandExcludedPackages(memberNames, patterns) {
  return memberNames
    .filter((name) => patterns.some((pattern) => matchesGlobPattern(name, pattern)))
    .sort();
}

export function splitCommandArgs(command) {
  const tokens = [];
  let current = "";
  let quote = null;
  for (let i = 0; i < command.length; i++) {
    const ch = command[i];
    if (quote) {
      if (ch === quote) {
        quote = null;
      } else {
        current += ch;
      }
    } else if (ch === "'" || ch === '"') {
      quote = ch;
    } else if (/\s/.test(ch)) {
      if (current.length > 0) {
        tokens.push(current);
        current = "";
      }
    } else {
      current += ch;
    }
  }
  if (current.length > 0) {
    tokens.push(current);
  }
  return tokens;
}

export function parseCargoTestCommand(command) {
  const tokens = splitCommandArgs(command);
  const sep = tokens.indexOf("--");
  const cargoArgs = sep === -1 ? tokens : tokens.slice(0, sep);
  const passThrough = sep === -1 ? [] : tokens.slice(sep + 1);

  const excluded = [];
  const packages = [];
  const features = [];
  const tests = [];
  let libOnly = false;
  let docOnly = false;

  for (let i = 0; i < cargoArgs.length; i++) {
    const token = cargoArgs[i];
    if (token === "--exclude" && i + 1 < cargoArgs.length) {
      excluded.push(cargoArgs[++i]);
    } else if (token.startsWith("--exclude=")) {
      excluded.push(token.slice("--exclude=".length));
    } else if ((token === "-p" || token === "--package") && i + 1 < cargoArgs.length) {
      packages.push(cargoArgs[++i]);
    } else if (token.startsWith("--package=")) {
      packages.push(token.slice("--package=".length));
    } else if (token === "--features" && i + 1 < cargoArgs.length) {
      features.push(...cargoArgs[++i].split(/[,\s]+/).filter(Boolean));
    } else if (token.startsWith("--features=")) {
      features.push(
        ...token
          .slice("--features=".length)
          .split(/[,\s]+/)
          .filter(Boolean)
      );
    } else if (token === "--test" && i + 1 < cargoArgs.length) {
      tests.push(cargoArgs[++i]);
    } else if (token.startsWith("--test=")) {
      tests.push(token.slice("--test=".length));
    } else if (token === "--lib") {
      libOnly = true;
    } else if (token === "--doc") {
      docOnly = true;
    }
  }

  const exact = passThrough.includes("--exact");
  const skips = [];
  for (let i = 0; i < passThrough.length; i++) {
    const token = passThrough[i];
    if (token === "--skip" && i + 1 < passThrough.length) {
      skips.push(passThrough[++i]);
    } else if (token.startsWith("--skip=")) {
      skips.push(token.slice("--skip=".length));
    }
  }

  return {
    tokens,
    cargoArgs,
    passThrough,
    excluded: [...new Set(excluded)].sort(),
    packages: [...new Set(packages)].sort(),
    features: [...new Set(features)].sort(),
    tests: [...new Set(tests)].sort(),
    libOnly,
    docOnly,
    exact,
    skips
  };
}

function normalizeRelPath(absPath, repoRoot) {
  const normalizedRoot = fs.existsSync(repoRoot)
    ? fs.realpathSync(repoRoot)
    : path.resolve(repoRoot);
  const candidate = fs.existsSync(absPath)
    ? fs.realpathSync(absPath)
    : path.resolve(absPath);
  const rel = path.relative(normalizedRoot, candidate);
  return rel.split(path.sep).join("/");
}

export function pkgNameFromId(pkgId) {
  const hashIdx = pkgId.lastIndexOf("#");
  if (hashIdx !== -1) {
    const tail = pkgId.slice(hashIdx + 1);
    const atIdx = tail.indexOf("@");
    if (atIdx !== -1) {
      return tail.slice(0, atIdx);
    }
    if (tail && !/^\d/.test(tail)) {
      return tail;
    }
    const before = pkgId.slice(0, hashIdx);
    return path.basename(before);
  }
  return pkgId.split(" ")[0];
}

export function targetKey(pkg, kind, name) {
  return `${pkg}|${kind}|${name}`;
}

export function extractUnitGraphInventory(unitGraph, repoRoot, pkgNamesById = new Map()) {
  const units = unitGraph.units ?? [];
  const roots = unitGraph.roots ?? [];
  const targets = new Map();
  const rootUnits = new Map();

  for (const idx of roots) {
    const unit = units[idx];
    if (!unit || !["test", "doctest"].includes(unit.mode)) {
      continue;
    }
    const pkg = pkgNamesById.get(unit.pkg_id) ?? pkgNameFromId(unit.pkg_id);
    const rawKind = unit.mode === "doctest" ? "doctest" : unit.target.kind[0];
    const key = targetKey(pkg, rawKind, unit.target.name);
    const srcPath = normalizeRelPath(unit.target.src_path, repoRoot);
    if (!targets.has(key)) {
      targets.set(key, {
        key,
        pkg_id: unit.pkg_id,
        package: pkg,
        kind: rawKind,
        target: unit.target.name,
        mode: unit.mode,
        src_path: srcPath,
        features: [...(unit.features ?? [])].sort()
      });
    }
    rootUnits.set(key, idx);
  }

  return {
    unitCount: units.length,
    targets,
    rootUnits
  };
}

function transitiveClosure(units, rootIndex, pkgNamesById) {
  const seen = new Set();
  const stack = [rootIndex];
  const featuresByUnit = new Map();
  const depIds = new Set();

  while (stack.length > 0) {
    const idx = stack.pop();
    if (seen.has(idx)) {
      continue;
    }
    seen.add(idx);
    const unit = units[idx];
    if (!unit) {
      continue;
    }
    const pkg = pkgNamesById.get(unit.pkg_id) ?? pkgNameFromId(unit.pkg_id);
    const unitId = `${unit.pkg_id}|${unit.target.kind.join(",")}|${unit.target.name}|${unit.mode}`;
    depIds.add(unitId);
    const existing = featuresByUnit.get(unitId) ?? { pkg, features: new Set() };
    for (const feat of unit.features ?? []) {
      existing.features.add(feat);
    }
    featuresByUnit.set(unitId, existing);
    for (const dep of unit.dependencies ?? []) {
      if (!seen.has(dep.index)) {
        stack.push(dep.index);
      }
    }
  }

  return { featuresByUnit, depIds };
}

export function compareCompilationGraphs(
  fullGraph,
  narrowedGraph,
  repoRoot,
  pkgNamesById = new Map()
) {
  const fullInv = extractUnitGraphInventory(fullGraph, repoRoot, pkgNamesById);
  const narrowedInv = extractUnitGraphInventory(
    narrowedGraph,
    repoRoot,
    pkgNamesById
  );

  let retainedRootCount = 0;
  let retainedRootFeatureDrift = 0;
  let transitiveFeatureLostRoots = 0;
  let transitiveFeatureGainedRoots = 0;
  let missingDepRoots = 0;
  let extraDepRoots = 0;
  const lostFeatures = new Set();
  const gainedFeatures = new Set();

  for (const [key, narrowedRootIdx] of narrowedInv.rootUnits.entries()) {
    const fullRootIdx = fullInv.rootUnits.get(key);
    if (fullRootIdx === undefined) {
      continue;
    }
    retainedRootCount += 1;

    const fullOwn = fullInv.targets.get(key).features.join(",");
    const narrowedOwn = narrowedInv.targets.get(key).features.join(",");
    if (fullOwn !== narrowedOwn) {
      retainedRootFeatureDrift += 1;
    }

    const fullClosure = transitiveClosure(
      fullGraph.units,
      fullRootIdx,
      pkgNamesById
    );
    const narrowedClosure = transitiveClosure(
      narrowedGraph.units,
      narrowedRootIdx,
      pkgNamesById
    );

    let rootLost = false;
    let rootGained = false;
    let rootMissingDep = false;
    let rootExtraDep = false;

    for (const unitId of fullClosure.depIds) {
      if (!narrowedClosure.depIds.has(unitId)) {
        rootMissingDep = true;
      }
    }
    for (const unitId of narrowedClosure.depIds) {
      if (!fullClosure.depIds.has(unitId)) {
        rootExtraDep = true;
      }
    }
    for (const [unitId, fullEntry] of fullClosure.featuresByUnit.entries()) {
      const narrowedEntry = narrowedClosure.featuresByUnit.get(unitId);
      if (!narrowedEntry) {
        continue;
      }
      const { pkg, features: fullFeats } = fullEntry;
      const narrowedFeats = narrowedEntry.features;
      for (const feat of fullFeats) {
        if (!narrowedFeats.has(feat)) {
          rootLost = true;
          lostFeatures.add(`${pkg}/${feat}`);
        }
      }
      for (const feat of narrowedFeats) {
        if (!fullFeats.has(feat)) {
          rootGained = true;
          gainedFeatures.add(`${pkg}/${feat}`);
        }
      }
    }

    if (rootLost) {
      transitiveFeatureLostRoots += 1;
    }
    if (rootGained) {
      transitiveFeatureGainedRoots += 1;
    }
    if (rootMissingDep) {
      missingDepRoots += 1;
    }
    if (rootExtraDep) {
      extraDepRoots += 1;
    }
  }

  return {
    full_compile_units: fullInv.unitCount,
    narrowed_compile_units: narrowedInv.unitCount,
    retained_root_count: retainedRootCount,
    retained_root_feature_drift: retainedRootFeatureDrift,
    transitive_feature_lost_roots: transitiveFeatureLostRoots,
    transitive_feature_gained_roots: transitiveFeatureGainedRoots,
    missing_dep_roots: missingDepRoots,
    extra_dep_roots: extraDepRoots,
    feature_changed:
      retainedRootFeatureDrift > 0 ||
      transitiveFeatureLostRoots > 0 ||
      transitiveFeatureGainedRoots > 0,
    sample_lost_features: [...lostFeatures].sort().slice(0, 25),
    sample_gained_features: [...gainedFeatures].sort().slice(0, 25)
  };
}

export function classifyCliTaskCommand(
  commandText,
  cliNotes,
  configuredExclusions,
  eligiblePackages,
  taskId = null
) {
  const skippedNote = (cliNotes ?? []).some((line) => {
    const trimmed = line.trim();
    if (taskId) {
      return (
        trimmed ===
          `affected tests: no test of ${taskId} is selected; it does not run` ||
        trimmed === `no test of ${taskId} is selected; it does not run`
      );
    }
    return (
      !commandText?.startsWith("cargo ") && trimmed.includes("it does not run")
    );
  });
  if (skippedNote || commandText === "<NONEXISTENT>") {
    return {
      mode: "skipped",
      parsedCommand: {
        tokens: [],
        cargoArgs: [],
        passThrough: [],
        excluded: [...eligiblePackages, ...configuredExclusions].sort(),
        packages: [],
        features: [],
        tests: [],
        libOnly: false,
        docOnly: false,
        exact: false,
        skips: []
      }
    };
  }
  // When `affected_cargo_packages` selects every eligible crate (or falls back
  // with no extra exclusions), `turbo run --dry=json` keeps the unnarrowed
  // inferred aggregate command `<AGGREGATE>`, which runs the full configured
  // workspace suite.
  if (commandText === "<AGGREGATE>") {
    return {
      mode: "full_aggregate",
      parsedCommand: {
        tokens: [],
        cargoArgs: [],
        passThrough: [],
        excluded: [...configuredExclusions].sort(),
        packages: [],
        features: [],
        tests: [],
        libOnly: false,
        docOnly: false,
        exact: false,
        skips: []
      }
    };
  }
  if (!commandText || !commandText.startsWith("cargo ")) {
    throw new Error(
      `Unexpected Cargo task command in turbo dry run: ${JSON.stringify(commandText)}`
    );
  }
  return {
    mode: "cargo",
    parsedCommand: parseCargoTestCommand(commandText)
  };
}

export function extractCommandTargets(fullTargets, parsedCommand, selectionReport) {
  const excludedSet = new Set(parsedCommand.excluded);
  const selectedCommandTargets = [];

  for (const target of fullTargets.values()) {
    if (excludedSet.has(target.package)) {
      continue;
    }
    if (parsedCommand.libOnly && target.kind !== "lib") {
      continue;
    }
    if (parsedCommand.docOnly && target.kind !== "doctest") {
      continue;
    }
    if (
      parsedCommand.tests.length > 0 &&
      !(target.kind === "test" && parsedCommand.tests.includes(target.target))
    ) {
      continue;
    }
    selectedCommandTargets.push(target);
  }

  // Binary-only selection keeps every target owned by a selected root (or
  // fallback full set) without widening to sibling targets in the same package.
  let binaryOnlyTargets;
  if (!selectionReport || selectionReport.outcome !== "selected") {
    binaryOnlyTargets = [...fullTargets.values()];
  } else {
    const selectedPaths = new Set(
      (selectionReport.selected_roots ?? []).map((root) => root.path)
    );
    const unmappedPackages = new Set(
      (selectionReport.unmapped_packages ?? []).map((item) => item.package)
    );
    binaryOnlyTargets = [...fullTargets.values()].filter(
      (target) =>
        selectedPaths.has(target.src_path) || unmappedPackages.has(target.package)
    );
  }

  selectedCommandTargets.sort((a, b) => a.key.localeCompare(b.key));
  binaryOnlyTargets.sort((a, b) => a.key.localeCompare(b.key));

  return {
    commandTargets: selectedCommandTargets,
    binaryOnlyTargets
  };
}

function targetWeightFromItem(item) {
  const runnable = Array.isArray(item.tests)
    ? item.tests.length
    : Number(item.runnable ?? item.cases ?? 0);
  return {
    runnable,
    ignored: Number(item.ignored ?? 0),
    skipped: Number(item.skipped ?? item.filtered ?? 0)
  };
}

export function loadTipInventory(inventoryPath) {
  const raw = JSON.parse(fs.readFileSync(inventoryPath, "utf8"));
  const weights = new Map();

  if (Array.isArray(raw)) {
    for (const item of raw) {
      const key =
        item.key ?? targetKey(item.package, item.kind, item.target ?? item.name);
      weights.set(key, targetWeightFromItem(item));
    }
  } else if (raw && typeof raw === "object") {
    const entries = raw.targets ?? raw.harnesses ?? raw;
    for (const [key, item] of Object.entries(entries)) {
      if (!item || typeof item !== "object") {
        continue;
      }
      const resolvedKey =
        item.package && item.kind && (item.target || item.name)
          ? targetKey(item.package, item.kind, item.target ?? item.name)
          : key;
      weights.set(resolvedKey, targetWeightFromItem(item));
    }
  }

  if (weights.size === 0) {
    throw new Error(`Tip inventory ${inventoryPath} contained no target weights.`);
  }
  return weights;
}

export function applyTipCaseWeights(targets, tipWeights) {
  if (!tipWeights) {
    return null;
  }
  let runnable = 0;
  let ignored = 0;
  let skipped = 0;
  const missingTargets = [];
  for (const target of targets) {
    if (target.kind === "doctest") {
      continue;
    }
    const weight = tipWeights.get(target.key);
    if (!weight) {
      missingTargets.push(target.key);
      continue;
    }
    runnable += weight.runnable;
    ignored += weight.ignored;
    skipped += weight.skipped;
  }
  return {
    accounting: "tip_weighted_estimate",
    runnable_cases: runnable,
    ignored_cases: ignored,
    skipped_cases: skipped,
    missing_targets: missingTargets.sort()
  };
}

function directReasonSummary(fullTargets, selectionReport, tipWeights) {
  const byTarget = {};
  const byTipCases = tipWeights ? {} : null;

  if (!selectionReport || selectionReport.outcome !== "selected") {
    const kind = selectionReport?.fallback?.kind
      ? `fallback:${selectionReport.fallback.kind}`
      : "fallback";
    byTarget[kind] = fullTargets.size;
    if (byTipCases) {
      const weighted = applyTipCaseWeights([...fullTargets.values()], tipWeights);
      byTipCases[kind] = weighted.runnable_cases;
    }
    return { byTarget, byTipCases };
  }

  const reasonByPath = new Map();
  for (const root of selectionReport.selected_roots ?? []) {
    reasonByPath.set(
      root.path,
      root.reason?.__typename ?? "UnknownReason"
    );
  }
  const unmappedPackages = new Set(
    (selectionReport.unmapped_packages ?? []).map((item) => item.package)
  );

  for (const target of fullTargets.values()) {
    let reason = reasonByPath.get(target.src_path);
    if (!reason && unmappedPackages.has(target.package)) {
      reason = "UnmappedTask";
    }
    if (!reason) {
      continue;
    }
    byTarget[reason] = (byTarget[reason] ?? 0) + 1;
    if (byTipCases && target.kind !== "doctest") {
      const weight = tipWeights.get(target.key);
      if (weight) {
        byTipCases[reason] = (byTipCases[reason] ?? 0) + weight.runnable;
      }
    }
  }
  return { byTarget, byTipCases };
}

function pctReduction(full, selected) {
  if (full === 0) {
    return 0;
  }
  return Number((((full - selected) / full) * 100).toFixed(2));
}

function aggregateSlice(rows, hasInventory) {
  const count = rows.length;
  const fullPackages = rows.reduce((acc, r) => acc + r.exact.eligible_packages_count, 0);
  const selectedPackages = rows.reduce(
    (acc, r) => acc + r.exact.selected_packages_count,
    0
  );
  const fullTargets = rows.reduce((acc, r) => acc + r.exact.full_targets_count, 0);
  const commandTargets = rows.reduce(
    (acc, r) => acc + r.exact.command_targets_count,
    0
  );
  const binaryTargets = rows.reduce(
    (acc, r) => acc + r.exact.binary_only_targets_count,
    0
  );
  const fullHarnesses = rows.reduce(
    (acc, r) => acc + r.exact.full_harnesses_count,
    0
  );
  const commandHarnesses = rows.reduce(
    (acc, r) => acc + r.exact.command_harnesses_count,
    0
  );
  const binaryHarnesses = rows.reduce(
    (acc, r) => acc + r.exact.binary_only_harnesses_count,
    0
  );
  const fullDoctests = rows.reduce(
    (acc, r) => acc + r.exact.full_doctests_count,
    0
  );
  const commandDoctests = rows.reduce(
    (acc, r) => acc + r.exact.command_doctests_count,
    0
  );
  const fullCompileUnits = rows.reduce(
    (acc, r) => acc + (r.compilation?.full_compile_units ?? 0),
    0
  );
  const narrowedCompileUnits = rows.reduce(
    (acc, r) => acc + (r.compilation?.narrowed_compile_units ?? 0),
    0
  );
  const featureChangedCommits = rows.filter(
    (r) => r.compilation?.feature_changed
  ).length;
  const narrowedCommits = rows.filter(
    (r) =>
      r.exact.narrowed_exclusions.length > 0 ||
      r.exact.exact_skip_count > 0 ||
      r.exact.command_targets_count < r.exact.full_targets_count
  ).length;
  const exactSkipCommits = rows.filter((r) => r.exact.exact_skip_count > 0).length;
  const fallbackCommits = rows.filter((r) => r.fallback !== null).length;

  let tipWeighted = null;
  if (hasInventory) {
    const fullCases = rows.reduce(
      (acc, r) => acc + (r.tip_weighted_estimate?.full.runnable_cases ?? 0),
      0
    );
    const commandCases = rows.reduce(
      (acc, r) => acc + (r.tip_weighted_estimate?.command.runnable_cases ?? 0),
      0
    );
    const binaryCases = rows.reduce(
      (acc, r) => acc + (r.tip_weighted_estimate?.binary_only.runnable_cases ?? 0),
      0
    );
    tipWeighted = {
      accounting: "tip_weighted_estimate",
      full_cases: fullCases,
      command_cases: commandCases,
      command_reduction_pct: pctReduction(fullCases, commandCases),
      binary_only_cases: binaryCases,
      binary_only_reduction_pct: pctReduction(fullCases, binaryCases)
    };
  }

  return {
    commits: count,
    exact_inventory: {
      full_package_runs: fullPackages,
      selected_package_runs: selectedPackages,
      package_reduction_pct: pctReduction(fullPackages, selectedPackages),
      full_targets: fullTargets,
      command_targets: commandTargets,
      command_target_reduction_pct: pctReduction(fullTargets, commandTargets),
      binary_only_targets: binaryTargets,
      binary_only_target_reduction_pct: pctReduction(fullTargets, binaryTargets),
      full_harnesses: fullHarnesses,
      command_harnesses: commandHarnesses,
      command_harness_reduction_pct: pctReduction(fullHarnesses, commandHarnesses),
      binary_only_harnesses: binaryHarnesses,
      binary_only_harness_reduction_pct: pctReduction(fullHarnesses, binaryHarnesses),
      full_doctests: fullDoctests,
      command_doctests: commandDoctests
    },
    tip_weighted_case_estimates: tipWeighted,
    compilation: {
      narrowed_commits: narrowedCommits,
      feature_changed_commits: featureChangedCommits,
      full_compile_units: fullCompileUnits,
      narrowed_compile_units: narrowedCompileUnits
    },
    execution: {
      exact_skip_commits: exactSkipCommits,
      fallback_commits: fallbackCommits,
      direct_edited_roots: rows.reduce(
        (acc, r) => acc + r.safety.direct_edited_roots.length,
        0
      ),
      missed_edited_roots: rows.reduce(
        (acc, r) => acc + r.safety.missed_edited_roots.length,
        0
      ),
      missed_owner_crates: rows.reduce(
        (acc, r) => acc + r.safety.missed_owner_crates.length,
        0
      )
    }
  };
}

export function summarizeReplay({ meta, rows, splitTasksAtTip }) {
  if (rows.length !== meta.count) {
    throw new Error(
      `Missing replay rows: expected ${meta.count}, collected ${rows.length}.`
    );
  }
  const seenShas = new Set();
  for (const row of rows) {
    if (!row.sha || !row.parent) {
      throw new Error("Replay row missing commit sha or first parent.");
    }
    if (seenShas.has(row.sha)) {
      throw new Error(`Duplicate replay row for commit ${row.sha}.`);
    }
    seenShas.add(row.sha);
    if (!row.exact || !row.graph_freshness) {
      throw new Error(`Incomplete replay row for commit ${row.sha}.`);
    }
  }

  const rustRows = rows.filter((r) => r.touches_rust);
  const nonRustRows = rows.filter((r) => !r.touches_rust);

  const directReasonsByTarget = {};
  const directReasonsByTipCases = {};
  const fallbacksByKind = {};
  const freshnessByMode = {};
  const lostFeaturesCount = new Map();
  const readerAggregate = new Map();

  let totalShardsTraced = 0;
  let totalShardsReused = 0;
  let totalRefreshMs = 0;

  for (const row of rows) {
    for (const [reason, count] of Object.entries(row.direct_reasons.by_target)) {
      directReasonsByTarget[reason] =
        (directReasonsByTarget[reason] ?? 0) + count;
    }
    if (row.direct_reasons.by_tip_cases) {
      for (const [reason, count] of Object.entries(
        row.direct_reasons.by_tip_cases
      )) {
        directReasonsByTipCases[reason] =
          (directReasonsByTipCases[reason] ?? 0) + count;
      }
    }
    if (row.fallback) {
      const kind = row.fallback.kind;
      if (!fallbacksByKind[kind]) {
        fallbacksByKind[kind] = { count: 0, commits: [] };
      }
      fallbacksByKind[kind].count += 1;
      fallbacksByKind[kind].commits.push(row.sha.slice(0, 10));
    }
    const mode = row.graph_freshness.mode ?? "unavailable";
    freshnessByMode[mode] = (freshnessByMode[mode] ?? 0) + 1;
    totalShardsTraced += row.graph_freshness.shards_traced ?? 0;
    totalShardsReused += row.graph_freshness.shards_reused ?? 0;
    totalRefreshMs += row.graph_freshness.total_ms ?? 0;

    for (const feat of row.compilation?.sample_lost_features ?? []) {
      lostFeaturesCount.set(feat, (lostFeaturesCount.get(feat) ?? 0) + 1);
    }

    for (const construct of row.additional_readers?.top_constructs ?? []) {
      const key = `${construct.class ?? ""}|${construct.reason ?? ""}|${construct.construct ?? ""}`;
      const existing = readerAggregate.get(key) ?? {
        class: construct.class ?? null,
        reason: construct.reason ?? null,
        link: construct.link ?? null,
        construct: construct.construct ?? null,
        commits: 0,
        tests: 0,
        also_selected: 0,
        no_change: 0
      };
      existing.commits += 1;
      existing.tests += construct.tests ?? 0;
      existing.also_selected += construct.alsoSelected ?? 0;
      existing.no_change += construct.noChange ?? 0;
      readerAggregate.set(key, existing);
    }
  }

  const topAdditionalReaders = [...readerAggregate.values()]
    .sort((a, b) => b.tests - a.tests || b.also_selected - a.also_selected)
    .slice(0, 15);
  const topLostTransitiveFeatures = [...lostFeaturesCount.entries()]
    .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
    .slice(0, 15)
    .map(([feature, commits]) => ({ feature, commits }));

  const hasInventory = rows.some((r) => r.tip_weighted_estimate !== null);

  return {
    schema: REPORT_SCHEMA,
    version: REPORT_VERSION,
    meta,
    host_platform: {
      ...meta.toolchain,
      os_caveat:
        "Measurements apply only to this host OS/target triple. Cargo cfg-gated targets, dependencies, and test lists differ across Linux, macOS, and Windows and must be measured separately on each platform."
    },
    slices: {
      all: aggregateSlice(rows, hasInventory),
      rust_edits: aggregateSlice(rustRows, hasInventory),
      non_rust_edits: aggregateSlice(nonRustRows, hasInventory)
    },
    direct_reasons: {
      by_exact_target: directReasonsByTarget,
      by_tip_weighted_cases:
        Object.keys(directReasonsByTipCases).length > 0
          ? directReasonsByTipCases
          : null
    },
    fallbacks: {
      total: Object.values(fallbacksByKind).reduce((a, b) => a + b.count, 0),
      by_kind: fallbacksByKind
    },
    graph_freshness: {
      by_mode: freshnessByMode,
      total_shards_traced: totalShardsTraced,
      total_shards_reused: totalShardsReused,
      total_refresh_ms: totalRefreshMs
    },
    compilation_drift: {
      top_lost_transitive_features: topLostTransitiveFeatures
    },
    additional_readers: {
      enabled: meta.additional_readers,
      top_constructs: topAdditionalReaders
    },
    split_tasks_at_tip: splitTasksAtTip,
    external_corpora: {
      optional: true,
      status: "not_run",
      detail:
        "External corpora are optional and measured separately against their own checkouts."
    }
  };
}

const FORMULA_PREFIX_RE = /^(?:[\t\r]|[\s\u0000-\u001f\u007f-\u009f]*[=+\-@])/;

export function csvEscape(value) {
  let str = value === null || value === undefined ? "" : String(value);
  if (typeof value !== "number" && FORMULA_PREFIX_RE.test(str)) {
    str = `'${str}`;
  }
  if (/[",\n\r]/.test(str)) {
    return `"${str.replace(/"/g, '""')}"`;
  }
  return str;
}

export function formatCsv(rows) {
  const headers = [
    "sha",
    "parent",
    "subject",
    "touches_rust",
    "touches_cargo_lock",
    "touches_cargo_toml",
    "exact_eligible_packages",
    "exact_selected_packages",
    "exact_configured_exclusions",
    "exact_narrowed_exclusions",
    "exact_full_targets",
    "exact_command_targets",
    "exact_binary_only_targets",
    "exact_full_harnesses",
    "exact_command_harnesses",
    "exact_binary_only_harnesses",
    "exact_full_doctests",
    "exact_command_doctests",
    "exact_skip_count",
    "est_tip_full_cases",
    "est_tip_command_cases",
    "est_tip_binary_only_cases",
    "compile_full_units",
    "compile_narrowed_units",
    "compile_feature_changed",
    "compile_transitive_lost_roots",
    "compile_transitive_gained_roots",
    "fallback_kind",
    "graph_freshness_mode",
    "graph_shards_traced",
    "graph_shards_reused",
    "additional_reader_constructs",
    "missed_edited_roots",
    "missed_owner_crates"
  ];
  const lines = [headers.join(",")];
  for (const row of rows) {
    lines.push(
      [
        row.sha.slice(0, 10),
        row.parent.slice(0, 10),
        row.subject,
        row.touches_rust,
        row.touches_cargo_lock,
        row.touches_cargo_toml,
        row.exact.eligible_packages_count,
        row.exact.selected_packages_count,
        row.exact.configured_exclusions.length,
        row.exact.narrowed_exclusions.length,
        row.exact.full_targets_count,
        row.exact.command_targets_count,
        row.exact.binary_only_targets_count,
        row.exact.full_harnesses_count,
        row.exact.command_harnesses_count,
        row.exact.binary_only_harnesses_count,
        row.exact.full_doctests_count,
        row.exact.command_doctests_count,
        row.exact.exact_skip_count,
        row.tip_weighted_estimate?.full.runnable_cases ?? "",
        row.tip_weighted_estimate?.command.runnable_cases ?? "",
        row.tip_weighted_estimate?.binary_only.runnable_cases ?? "",
        row.compilation?.full_compile_units ?? "",
        row.compilation?.narrowed_compile_units ?? "",
        row.compilation?.feature_changed ?? "",
        row.compilation?.transitive_feature_lost_roots ?? "",
        row.compilation?.transitive_feature_gained_roots ?? "",
        row.fallback?.kind ?? "",
        row.graph_freshness.mode ?? "",
        row.graph_freshness.shards_traced ?? "",
        row.graph_freshness.shards_reused ?? "",
        row.additional_readers?.construct_count ?? "",
        row.safety.missed_edited_roots.length,
        row.safety.missed_owner_crates.length
      ]
        .map(csvEscape)
        .join(",")
    );
  }
  return `${lines.join("\n")}\n`;
}

export function formatMarkdownReport(summary) {
  const { meta, host_platform: hp, slices } = summary;
  const lines = [
    `# Rust test selection replay (${meta.package_name}, ${meta.count} first-parent commits ending at ${meta.tip_sha.slice(0, 10)})`,
    "",
    `- **Host platform:** \`${hp.os}/${hp.arch}\` (\`${hp.rustc_host ?? "unknown"}\`), \`${hp.rustc_version}\`${hp.required_toolchain ? ` (pinned \`${hp.required_toolchain}\`)` : ""}`,
    `- **Platform caveat:** ${hp.os_caveat}`,
    `- **External corpora:** Optional (\`${summary.external_corpora.status}\`; ${summary.external_corpora.detail})`,
    "",
    "## Exact inventories (packages and Cargo test targets)",
    "",
    "| Slice | Commits | Eligible pkg-runs | Selected pkg-runs | Full harnesses | Command harnesses | Binary-only harnesses | Doctests (cmd/full) |",
    "|---|---:|---:|---:|---:|---:|---:|---:|"
  ];

  for (const [label, key] of [
    ["All changes", "all"],
    ["Rust edits (`.rs`)", "rust_edits"],
    ["Non-Rust edits", "non_rust_edits"]
  ]) {
    const s = slices[key];
    const ex = s.exact_inventory;
    lines.push(
      `| ${label} | ${s.commits} | ${ex.full_package_runs} | ${ex.selected_package_runs} (-${ex.package_reduction_pct}%) | ${ex.full_harnesses} | ${ex.command_harnesses} (-${ex.command_harness_reduction_pct}%) | ${ex.binary_only_harnesses} (-${ex.binary_only_harness_reduction_pct}%) | ${ex.command_doctests}/${ex.full_doctests} |`
    );
  }

  lines.push("");
  if (slices.all.tip_weighted_case_estimates) {
    lines.push(
      "## Tip-weighted case estimates (not exact historical case counts or CI timings)",
      "",
      "| Slice | Commits | Full cases (est.) | Command cases (est.) | Binary-only cases (est.) |",
      "|---|---:|---:|---:|---:|"
    );
    for (const [label, key] of [
      ["All changes", "all"],
      ["Rust edits (`.rs`)", "rust_edits"],
      ["Non-Rust edits", "non_rust_edits"]
    ]) {
      const s = slices[key];
      const est = s.tip_weighted_case_estimates;
      lines.push(
        `| ${label} | ${s.commits} | ${est.full_cases} | ${est.command_cases} (-${est.command_reduction_pct}%) | ${est.binary_only_cases} (-${est.binary_only_reduction_pct}%) |`
      );
    }
    lines.push("");
  } else {
    lines.push(
      "## Tip-weighted case estimates",
      "",
      "Not computed (pass `--inventory <tip-tests.json>` to compute separate tip-weighted case estimates).",
      ""
    );
  }

  lines.push(
    "## Compilation vs. execution",
    "",
    "| Slice | Narrowed commits | Commits with transitive feature drift | Full compile units | Narrowed compile units | Exact-skip commits | Fallbacks | Missed edited roots |",
    "|---|---:|---:|---:|---:|---:|---:|---:|"
  );
  for (const [label, key] of [
    ["All changes", "all"],
    ["Rust edits (`.rs`)", "rust_edits"],
    ["Non-Rust edits", "non_rust_edits"]
  ]) {
    const s = slices[key];
    lines.push(
      `| ${label} | ${s.compilation.narrowed_commits} | ${s.compilation.feature_changed_commits} | ${s.compilation.full_compile_units} | ${s.compilation.narrowed_compile_units} | ${s.execution.exact_skip_commits} | ${s.execution.fallback_commits} | ${s.execution.missed_edited_roots} |`
    );
  }

  lines.push(
    "",
    "## Direct reasons and graph freshness",
    "",
    `- **Direct reasons (exact targets):** ${Object.entries(summary.direct_reasons.by_exact_target)
      .map(([k, v]) => `\`${k}\`: ${v}`)
      .join(", ") || "none"}`,
    `- **Fallbacks:** ${summary.fallbacks.total}${summary.fallbacks.total > 0 ? ` (${Object.entries(summary.fallbacks.by_kind).map(([k, v]) => `${k}: ${v.count}`).join(", ")})` : ""}`,
    `- **Graph freshness modes:** ${Object.entries(summary.graph_freshness.by_mode)
      .map(([k, v]) => `\`${k}\`: ${v}`)
      .join(", ")} (traced ${summary.graph_freshness.total_shards_traced} shards, reused ${summary.graph_freshness.total_shards_reused} shards, ${summary.graph_freshness.total_refresh_ms} ms)`
  );

  if (summary.additional_readers.top_constructs.length > 0) {
    lines.push(
      "",
      "## Additional readers (`turbo trace why --summary`)",
      "",
      "| Class | Reason | Construct | Commits | First-selected tests | Also selected |",
      "|---|---|---|---:|---:|---:|"
    );
    for (const item of summary.additional_readers.top_constructs.slice(0, 10)) {
      lines.push(
        `| ${item.class ?? ""} | ${item.reason ?? ""} | \`${item.construct ?? ""}\` | ${item.commits} | ${item.tests} | ${item.also_selected} |`
      );
    }
  }

  return `${lines.join("\n")}\n`;
}

function resolveTurboBinary(options, checkoutDir) {
  if (options.turbo) {
    const resolved = path.resolve(options.turbo);
    if (!fs.existsSync(resolved)) {
      throw new Error(`--turbo binary does not exist: ${resolved}`);
    }
    return resolved;
  }
  for (const rel of ["target/release/turbo", "target/debug/turbo"]) {
    const candidate = path.join(checkoutDir, rel);
    if (fs.existsSync(candidate)) {
      return candidate;
    }
  }
  try {
    return runCommand("which", ["turbo"]).trim();
  } catch {
    throw new Error(
      "Could not find `turbo` binary. Pass --turbo <path> or build `cargo build --release -p turbo`."
    );
  }
}

function assertCleanTree(worktree, expectedSha) {
  const dirty = runCommand("git", [
    "-C",
    worktree,
    "status",
    "--porcelain",
    "--untracked-files=normal"
  ]).trim();
  if (dirty) {
    throw new Error(
      `Disposable worktree is dirty at ${expectedSha.slice(0, 10)}:\n${dirty}`
    );
  }
  const actualTree = runCommand("git", ["-C", worktree, "write-tree"]).trim();
  const expectedTree = runCommand("git", [
    "-C",
    worktree,
    "rev-parse",
    `${expectedSha}^{tree}`
  ]).trim();
  if (actualTree !== expectedTree) {
    throw new Error(
      `Tree mismatch at ${expectedSha.slice(0, 10)}: write-tree=${actualTree} expected=${expectedTree}`
    );
  }
}

function inspectWorktreeToolchain(worktree) {
  let requiredChannel = null;
  for (const name of ["rust-toolchain.toml", "rust-toolchain"]) {
    const p = path.join(worktree, name);
    if (fs.existsSync(p)) {
      requiredChannel = parseRustToolchainChannel(fs.readFileSync(p, "utf8"));
      break;
    }
  }
  let rustcVersion = "";
  let rustcVerbose = "";
  let cargoVersion = "";
  try {
    rustcVersion = runCommand("rustc", ["--version"], { cwd: worktree });
    rustcVerbose = runCommand("rustc", ["-vV"], { cwd: worktree });
    cargoVersion = runCommand("cargo", ["--version"], { cwd: worktree });
  } catch (error) {
    throw new Error(
      `Missing Rust toolchain in ${worktree}: ${error.message}`
    );
  }
  let unitGraphError = null;
  try {
    runCommand("cargo", ["test", "--help"], { cwd: worktree });
  } catch (error) {
    unitGraphError = error.message;
  }
  return validateToolchain({
    requiredChannel,
    rustcVersion,
    rustcVerbose,
    cargoVersion,
    unitGraphError
  });
}

function loadCargoMetadata(worktree) {
  const stdout = runCommand(
    "cargo",
    ["metadata", "--format-version", "1", "--no-deps", "--locked", "--offline"],
    { cwd: worktree }
  );
  const meta = JSON.parse(stdout);
  const memberIds = new Set(meta.workspace_members ?? []);
  const pkgNamesById = new Map();
  const memberDirByName = new Map();
  const memberNames = [];

  for (const pkg of meta.packages ?? []) {
    pkgNamesById.set(pkg.id, pkg.name);
    if (memberIds.has(pkg.id)) {
      memberNames.push(pkg.name);
      const relDir = normalizeRelPath(path.dirname(pkg.manifest_path), worktree);
      memberDirByName.set(pkg.name, relDir);
    }
  }
  memberNames.sort();
  return {
    memberNames,
    memberIds: [...memberIds].sort(),
    pkgNamesById,
    memberDirByName
  };
}

export function buildSnapshotCliEnv(
  baseEnv,
  { parentSha, sha, reportFile = null, extraEnv = null }
) {
  const env = {
    ...baseEnv,
    TURBO_SCM_BASE: parentSha,
    TURBO_SCM_HEAD: sha,
    TURBO_TELEMETRY_DISABLED: "1",
    ...(extraEnv ?? {})
  };
  if (reportFile) {
    env[CARGO_SELECTION_REPORT_ENV] = reportFile;
  }
  return env;
}

function sameSortedStrings(a, b) {
  if (!Array.isArray(a) || !Array.isArray(b) || a.length !== b.length) {
    return false;
  }
  const left = [...a].sort();
  const right = [...b].sort();
  return left.every((value, idx) => value === right[idx]);
}

export function selectWorkspaceSelectionReport(
  rawText,
  { memberIds = [], memberNames = [], reportPath = "<report>" }
) {
  const trimmed = rawText.trim();
  if (!trimmed) {
    throw new Error(`Empty Cargo selection report (${reportPath}).`);
  }

  let reports;
  try {
    const parsed = JSON.parse(trimmed);
    reports = Array.isArray(parsed) ? parsed : [parsed];
  } catch {
    reports = trimmed
      .split(/\r?\n/)
      .map((line) => line.trim())
      .filter(Boolean)
      .map((line) => JSON.parse(line));
  }

  const matching = reports.filter((report) => {
    if (Array.isArray(report.workspace_member_ids) && memberIds.length > 0) {
      return sameSortedStrings(report.workspace_member_ids, memberIds);
    }
    if (Array.isArray(report.workspace_members) && memberNames.length > 0) {
      return sameSortedStrings(report.workspace_members, memberNames);
    }
    return reports.length === 1;
  });

  if (matching.length === 0) {
    throw new Error(
      `No Cargo selection report matched workspace members [${memberNames.join(", ")}] in ${reportPath} (saw ${reports.length} report(s)).`
    );
  }

  return matching[matching.length - 1];
}

export function findMissedOwnerCrates({
  eligiblePackages,
  memberDirByName,
  changedFiles,
  targets,
  selectedPackages
}) {
  const selectedPkgSet = new Set(selectedPackages);
  const packagesWithTargets = new Set();
  for (const target of targets) {
    packagesWithTargets.add(target.package);
  }

  const normalizedDirs = [];
  for (const [pkg, rawDir] of memberDirByName.entries()) {
    if (typeof rawDir !== "string") {
      continue;
    }
    const dir = rawDir === "." ? "" : rawDir.replace(/\/+$/, "");
    normalizedDirs.push({ pkg, dir });
  }
  normalizedDirs.sort((a, b) => b.dir.length - a.dir.length);

  const editedOwners = new Set();
  for (const file of changedFiles) {
    if (!file.endsWith(".rs")) {
      continue;
    }
    for (const { pkg, dir } of normalizedDirs) {
      if (dir === "" || file.startsWith(`${dir}/`)) {
        editedOwners.add(pkg);
        break;
      }
    }
  }

  return eligiblePackages
    .filter(
      (pkg) =>
        editedOwners.has(pkg) &&
        packagesWithTargets.has(pkg) &&
        !selectedPkgSet.has(pkg)
    )
    .sort();
}

function loadUnitGraph(worktree, args, { offline }) {
  const fullArgs = [
    "test",
    "--workspace",
    "--locked",
    ...(offline ? ["--offline"] : []),
    "-Z",
    "unstable-options",
    "--unit-graph",
    ...args
  ];
  const stdout = runCommand("cargo", fullArgs, { cwd: worktree });
  return JSON.parse(stdout);
}

function readChangedFiles(checkoutDir, parentSha, sha) {
  const raw = runCommand("git", [
    "-C",
    checkoutDir,
    "diff",
    "--name-only",
    "--no-renames",
    parentSha,
    sha
  ]);
  return raw
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean);
}

function runSplitTaskCheck(turboBin, worktree, packageName, parentSha, tipSha) {
  const env = buildSnapshotCliEnv(process.env, {
    parentSha,
    sha: tipSha
  });
  const { stdout, stderr } = runCommandWithStderr(
    turboBin,
    ["run", ...SPLIT_TASK_NAMES, `--filter=${packageName}`, "--dry=json"],
    { cwd: worktree, env }
  );
  const dryRun = JSON.parse(stdout);
  return {
    stderr_notes: stderr
      .split(/\r?\n/)
      .map((line) => line.trim())
      .filter((line) => line.startsWith("affected tests:")),
    tasks: (dryRun.tasks ?? []).map((task) => {
      const parsed = parseCargoTestCommand(task.command ?? "");
      return {
        task_id: task.taskId,
        command: task.command,
        excluded: parsed.excluded,
        features: parsed.features
      };
    })
  };
}

function assertNoCheckoutSymlinks(outDir, checkoutDir) {
  const resolvedCheckout = path.resolve(checkoutDir);
  const roots = [resolvedCheckout];
  try {
    const realCheckout = fs.realpathSync(resolvedCheckout);
    if (realCheckout !== resolvedCheckout) {
      roots.push(realCheckout);
    }
  } catch {
    // Checkout path validation happens later when git runs.
  }

  for (const root of roots) {
    const rel = path.relative(root, outDir);
    if (rel === "" || (!rel.startsWith("..") && !path.isAbsolute(rel))) {
      let current = root;
      for (const segment of rel.split(path.sep).filter(Boolean)) {
        current = path.join(current, segment);
        let stat = null;
        try {
          stat = fs.lstatSync(current);
        } catch (error) {
          if (error?.code === "ENOENT") {
            break;
          }
          throw error;
        }
        if (stat.isSymbolicLink()) {
          throw new Error(
            `Output directory path contains a symbolic link inside the checkout: ${current}`
          );
        }
      }
    }
  }
}

export function prepareOutputDir(outPath, checkoutDir = null) {
  const outDir = path.resolve(outPath);

  if (checkoutDir) {
    assertNoCheckoutSymlinks(outDir, checkoutDir);
  }

  let existingStat = null;
  try {
    existingStat = fs.lstatSync(outDir);
  } catch (error) {
    if (error?.code !== "ENOENT") {
      throw error;
    }
  }
  if (existingStat) {
    const kind = existingStat.isSymbolicLink() ? "symbolic link" : "path";
    throw new Error(
      `Output directory already exists (${kind}): ${outDir}. Pass a new path for --out.`
    );
  }

  const parentDir = path.dirname(outDir);
  if (parentDir && parentDir !== outDir) {
    fs.mkdirSync(parentDir, { recursive: true, mode: 0o700 });
  }

  try {
    fs.mkdirSync(outDir, { mode: 0o700 });
  } catch (error) {
    if (error?.code === "EEXIST") {
      throw new Error(
        `Output directory already exists: ${outDir}. Pass a new path for --out.`
      );
    }
    throw error;
  }

  const reportsDir = path.join(outDir, "reports");
  fs.mkdirSync(reportsDir, { mode: 0o700 });

  return { outDir, reportsDir };
}

function writePrivateNewFile(filePath, content) {
  fs.writeFileSync(filePath, content, { flag: "wx", mode: 0o600 });
}

export function runReplay(options) {
  const checkoutDir = path.resolve(options.checkout);
  const { outDir, reportsDir } = prepareOutputDir(options.out, checkoutDir);

  const turboBin = resolveTurboBinary(options, checkoutDir);
  const tipWeights = options.inventory
    ? loadTipInventory(path.resolve(options.inventory))
    : null;

  const revList = runCommand("git", [
    "-C",
    checkoutDir,
    "rev-list",
    "--first-parent",
    "-n",
    String(options.count + 1),
    options.rev
  ])
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean);

  if (revList.length < options.count + 1) {
    throw new Error(
      `Insufficient first-parent history at ${options.rev}: requested ${options.count} diffs (need ${options.count + 1} commits), found ${revList.length}.`
    );
  }
  const tipSha = revList[0];

  const worktree = fs.mkdtempSync(
    path.join(os.tmpdir(), "rust-selection-replay-")
  );
  // Remove empty mkdtemp dir so `git worktree add` creates it cleanly.
  fs.rmSync(worktree, { recursive: true, force: true });

  let createdWorktree = false;
  try {
    runCommand("git", [
      "-C",
      checkoutDir,
      "worktree",
      "add",
      "--detach",
      worktree,
      tipSha
    ]);
    createdWorktree = true;

    const toolchain = inspectWorktreeToolchain(worktree);
    assertCleanTree(worktree, tipSha);

    const turboJsonPath = path.join(worktree, "turbo.json");
    if (fs.existsSync(turboJsonPath)) {
      const turboJson = fs.readFileSync(turboJsonPath, "utf8");
      if (turboJson.includes('"experimentalSetup"')) {
        runCommand(turboBin, ["setup", "--tools-only", "--frozen"], {
          cwd: worktree,
          env: { ...process.env, TURBO_TELEMETRY_DISABLED: "1" }
        });
        assertCleanTree(worktree, tipSha);
      }
    }

    const tipCargoToml = fs.readFileSync(
      path.join(worktree, "Cargo.toml"),
      "utf8"
    );
    const tipConfig = parseWorkspaceTestConfig(tipCargoToml);
    const packageName = options.packageName ?? tipConfig.workspaceName;
    if (!packageName) {
      throw new Error(
        "MissingWorkspaceName: Cargo.toml has no [workspace.metadata].name and --package was not supplied. Refusing to fall back to an empty Packages::default()."
      );
    }

    let splitTasksAtTip = null;
    if (options.checkSplitTasks) {
      try {
        splitTasksAtTip = runSplitTaskCheck(
          turboBin,
          worktree,
          packageName,
          revList[1],
          tipSha
        );
      } catch (error) {
        splitTasksAtTip = { error: error.message };
      }
    }

    const rows = [];
    for (let index = 0; index < options.count; index++) {
      const sha = revList[index];
      const parent = revList[index + 1];

      if (index > 0) {
        const prevSha = revList[index - 1];
        const patch = runCommand(
          "git",
          [
            "-C",
            checkoutDir,
            "diff",
            "--binary",
            "--full-index",
            "--no-renames",
            prevSha,
            sha
          ],
          { encoding: "buffer" }
        );
        if (patch.length > 0) {
          runCommand(
            "git",
            ["-C", worktree, "apply", "--index", "--whitespace=nowarn"],
            { input: patch, encoding: "buffer" }
          );
        }
        runCommand("git", ["-C", worktree, "update-ref", "--no-deref", "HEAD", sha]);
        assertCleanTree(worktree, sha);
      }

      const subject = runCommand("git", [
        "-C",
        checkoutDir,
        "show",
        "-s",
        "--format=%s",
        sha
      ]).trim();
      const changedFiles = readChangedFiles(checkoutDir, parent, sha);
      const touchesRust = changedFiles.some((f) => f.endsWith(".rs"));
      const touchesCargoLock = changedFiles.some(
        (f) => path.basename(f) === "Cargo.lock"
      );
      const touchesCargoToml = changedFiles.some(
        (f) => path.basename(f) === "Cargo.toml"
      );

      const cargoTomlText = fs.readFileSync(
        path.join(worktree, "Cargo.toml"),
        "utf8"
      );
      const wsConfig = parseWorkspaceTestConfig(cargoTomlText);
      const { memberNames, memberIds, pkgNamesById, memberDirByName } =
        loadCargoMetadata(worktree);
      const configuredExclusions = expandExcludedPackages(
        memberNames,
        wsConfig.excludePatterns
      );
      const eligiblePackages = memberNames.filter(
        (name) => !configuredExclusions.includes(name)
      );

      // Step 1: Full workspace unit graph (with configured exclusions). Running
      // without --offline unless requested seeds $CARGO_HOME for older Cargo.lock
      // snapshots before turbo's --offline TestPlan::load runs.
      const configuredExcludeArgs = configuredExclusions.flatMap((crate) => [
        "--exclude",
        crate
      ]);
      const fullGraph = loadUnitGraph(worktree, configuredExcludeArgs, {
        offline: options.offline
      });
      const fullInv = extractUnitGraphInventory(
        fullGraph,
        worktree,
        pkgNamesById
      );

      // Step 2: Real production CLI entry point (`turbo run test --dry=json`)
      // with opt-in read-only Cargo selection report.
      if (!/^[0-9a-f]{40,64}$/i.test(sha)) {
        throw new Error(`Unexpected commit SHA format: ${sha}`);
      }
      const reportFile = path.join(reportsDir, `${sha}.report.jsonl`);
      const cliEnv = buildSnapshotCliEnv(process.env, {
        parentSha: parent,
        sha,
        reportFile
      });
      const { stdout: dryStdout, stderr: dryStderr } = runCommandWithStderr(
        turboBin,
        ["run", "test", `--filter=${packageName}`, "--dry=json"],
        { cwd: worktree, env: cliEnv }
      );
      const dryRun = JSON.parse(dryStdout);
      const taskId = `${packageName}#test`;
      const cliTask = (dryRun.tasks ?? []).find((t) => t.taskId === taskId);
      if (!cliTask) {
        throw new Error(
          `Production dry run at ${sha.slice(0, 10)} did not contain task ${taskId}.`
        );
      }
      if (!fs.existsSync(reportFile)) {
        throw new Error(
          `Opt-in Cargo selection report was not written at ${sha.slice(0, 10)} (${reportFile}).`
        );
      }
      const selectionReport = selectWorkspaceSelectionReport(
        fs.readFileSync(reportFile, "utf8"),
        { memberIds, memberNames, reportPath: reportFile }
      );
      const cliNotes = dryStderr
        .split(/\r?\n/)
        .map((line) => line.trim())
        .filter((line) => line.startsWith("affected tests:"));
      const { mode: commandMode, parsedCommand } = classifyCliTaskCommand(
        cliTask.command ?? "",
        cliNotes,
        configuredExclusions,
        eligiblePackages,
        taskId
      );
      const skippedWholeTask = commandMode === "skipped";
      const configuredSet = new Set(configuredExclusions);
      const narrowedExclusions = parsedCommand.excluded.filter(
        (crate) => !configuredSet.has(crate)
      );
      const selectedPackages = skippedWholeTask
        ? []
        : eligiblePackages.filter(
            (name) => !parsedCommand.excluded.includes(name)
          );

      const { commandTargets, binaryOnlyTargets } = skippedWholeTask
        ? { commandTargets: [], binaryOnlyTargets: [] }
        : extractCommandTargets(
            fullInv.targets,
            parsedCommand,
            selectionReport
          );

      // Step 3: Additional readers via `turbo trace why --summary`.
      let additionalReaders = null;
      if (options.additionalReaders) {
        const whyStdout = runCommand(
          turboBin,
          [
            "trace",
            "why",
            "--summary",
            "--tests",
            "cargo-test",
            "--base",
            parent,
            "--head",
            sha,
            "--json"
          ],
          {
            cwd: worktree,
            env: buildSnapshotCliEnv(process.env, {
              parentSha: parent,
              sha,
              extraEnv: { TURBO_EXPERIMENTAL_TRACE: "1" }
            })
          }
        );
        const whyDoc = JSON.parse(whyStdout);
        const constructs = whyDoc.constructs ?? [];
        additionalReaders = {
          construct_count: constructs.length,
          selected_tests: whyDoc.selected ?? null,
          no_change_tests: constructs.reduce(
            (acc, item) => acc + (item.noChange ?? 0),
            0
          ),
          top_constructs: constructs.slice(0, 10).map((item) => ({
            class: item.class ?? null,
            reason: item.reason ?? null,
            link: item.link ?? null,
            construct: item.construct ?? null,
            tests: item.tests ?? 0,
            alsoSelected: item.alsoSelected ?? 0,
            noChange: item.noChange ?? 0
          }))
        };
      }

      // Step 4: Separate compilation analysis via narrowed Cargo unit graph.
      let compilation = null;
      if (options.checkCompilation) {
        if (skippedWholeTask) {
          compilation = {
            full_compile_units: fullInv.unitCount,
            narrowed_compile_units: 0,
            retained_root_count: 0,
            retained_root_feature_drift: 0,
            transitive_feature_lost_roots: 0,
            transitive_feature_gained_roots: 0,
            missing_dep_roots: 0,
            extra_dep_roots: 0,
            feature_changed: false,
            sample_lost_features: [],
            sample_gained_features: []
          };
        } else {
          const hasNarrowing =
            narrowedExclusions.length > 0 ||
            parsedCommand.libOnly ||
            parsedCommand.docOnly ||
            parsedCommand.tests.length > 0 ||
            parsedCommand.features.length > 0;
          if (!hasNarrowing) {
            compilation = {
              full_compile_units: fullInv.unitCount,
              narrowed_compile_units: fullInv.unitCount,
              retained_root_count: fullInv.targets.size,
              retained_root_feature_drift: 0,
              transitive_feature_lost_roots: 0,
              transitive_feature_gained_roots: 0,
              missing_dep_roots: 0,
              extra_dep_roots: 0,
              feature_changed: false,
              sample_lost_features: [],
              sample_gained_features: []
            };
          } else {
            const narrowedCargoArgs = parsedCommand.cargoArgs.slice(2).filter(
              (token) => token !== "--workspace" && token !== "--locked"
            );
            const narrowedGraph = loadUnitGraph(worktree, narrowedCargoArgs, {
              offline: true
            });
            compilation = compareCompilationGraphs(
              fullGraph,
              narrowedGraph,
              worktree,
              pkgNamesById
            );
          }
        }
      }

      const directReasons = directReasonSummary(
        fullInv.targets,
        selectionReport,
        tipWeights
      );

      // Direct edited-root and edited-owner safety checks.
      const changedSet = new Set(changedFiles);
      const selectedTargetPaths = new Set(
        commandTargets.map((target) => target.src_path)
      );
      const directEditedRoots = [...fullInv.targets.values()]
        .filter((target) => changedSet.has(target.src_path))
        .map((target) => target.key)
        .sort();
      const missedEditedRoots = [...fullInv.targets.values()]
        .filter(
          (target) =>
            changedSet.has(target.src_path) &&
            !selectedTargetPaths.has(target.src_path)
        )
        .map((target) => target.key)
        .sort();
      const missedOwnerCrates = findMissedOwnerCrates({
        eligiblePackages,
        memberDirByName,
        changedFiles,
        targets: fullInv.targets.values(),
        selectedPackages
      });

      const tipWeightedEstimate = tipWeights
        ? {
            full: applyTipCaseWeights([...fullInv.targets.values()], tipWeights),
            command: applyTipCaseWeights(commandTargets, tipWeights),
            binary_only: applyTipCaseWeights(binaryOnlyTargets, tipWeights)
          }
        : null;

      rows.push({
        index: index + 1,
        sha,
        parent,
        subject,
        changed_files_count: changedFiles.length,
        touches_rust: touchesRust,
        touches_cargo_lock: touchesCargoLock,
        touches_cargo_toml: touchesCargoToml,
        command: cliTask.command,
        cli_notes: cliNotes,
        exact: {
          eligible_packages_count: eligiblePackages.length,
          selected_packages_count: selectedPackages.length,
          selected_packages: selectedPackages,
          configured_exclusions: configuredExclusions,
          configured_skip_substrings: wsConfig.skipSubstrings,
          narrowed_exclusions: narrowedExclusions,
          exact_skip_count: parsedCommand.exact ? parsedCommand.skips.length : 0,
          exact_skips: parsedCommand.exact ? parsedCommand.skips : [],
          full_targets_count: fullInv.targets.size,
          command_targets_count: commandTargets.length,
          binary_only_targets_count: binaryOnlyTargets.length,
          full_harnesses_count: [...fullInv.targets.values()].filter(
            (t) => t.kind !== "doctest"
          ).length,
          command_harnesses_count: commandTargets.filter(
            (t) => t.kind !== "doctest"
          ).length,
          binary_only_harnesses_count: binaryOnlyTargets.filter(
            (t) => t.kind !== "doctest"
          ).length,
          full_doctests_count: [...fullInv.targets.values()].filter(
            (t) => t.kind === "doctest"
          ).length,
          command_doctests_count: commandTargets.filter(
            (t) => t.kind === "doctest"
          ).length,
          selected_target_ids: commandTargets.map((t) => t.key),
          binary_only_target_ids: binaryOnlyTargets.map((t) => t.key)
        },
        tip_weighted_estimate: tipWeightedEstimate,
        direct_reasons: {
          by_target: directReasons.byTarget,
          by_tip_cases: directReasons.byTipCases,
          selected_roots: (selectionReport.selected_roots ?? []).map((root) => ({
            path: root.path,
            reason: root.reason,
            packages: [...new Set((root.owners ?? []).map((o) => o.package))].sort()
          }))
        },
        additional_readers: additionalReaders,
        fallback: selectionReport.fallback ?? null,
        graph_freshness: selectionReport.graph_freshness ?? {
          mode: "not_reached"
        },
        compilation,
        safety: {
          direct_edited_roots: directEditedRoots,
          missed_edited_roots: missedEditedRoots,
          missed_owner_crates: missedOwnerCrates.sort()
        }
      });
    }

    const meta = {
      checkout: checkoutDir,
      rev: options.rev,
      tip_sha: tipSha,
      oldest_parent_sha: revList[options.count],
      count: options.count,
      package_name: packageName,
      toolchain,
      inventory_path: options.inventory ? path.resolve(options.inventory) : null,
      check_compilation: options.checkCompilation,
      additional_readers: options.additionalReaders
    };

    const summary = summarizeReplay({ meta, rows, splitTasksAtTip });
    writePrivateNewFile(
      path.join(outDir, "rows.jsonl"),
      `${rows.map((r) => JSON.stringify(r)).join("\n")}\n`
    );
    writePrivateNewFile(path.join(outDir, "rows.csv"), formatCsv(rows));
    writePrivateNewFile(
      path.join(outDir, "summary.json"),
      `${JSON.stringify(summary, null, 2)}\n`
    );
    writePrivateNewFile(
      path.join(outDir, "report.md"),
      formatMarkdownReport(summary)
    );

    return summary;
  } finally {
    if (createdWorktree && !options.keepWorktree) {
      try {
        runCommand("git", [
          "-C",
          checkoutDir,
          "worktree",
          "remove",
          "--force",
          worktree
        ]);
      } catch {
        fs.rmSync(worktree, { recursive: true, force: true });
      }
    }
  }
}

function main() {
  const options = parseArgs(process.argv.slice(2));
  if (options.help) {
    process.stdout.write(`${usage()}\n`);
    return;
  }
  const summary = runReplay(options);
  process.stdout.write(
    `Replayed ${summary.meta.count} commits ending at ${summary.meta.tip_sha.slice(0, 10)} -> ${path.resolve(options.out)}\n`
  );
}

if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href
) {
  try {
    main();
  } catch (error) {
    process.stderr.write(`error: ${error.message}\n`);
    process.exit(1);
  }
}
