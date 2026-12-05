import { existsSync, readFileSync, realpathSync, statSync } from "node:fs";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import {
  delimiter,
  dirname,
  isAbsolute,
  join,
  relative,
  resolve,
  sep
} from "node:path";
import type { Assumptions, Selection } from "./selection";

/**
 * Node options that load a module into every process of the runner before
 * anything else: code the selection knows only when the document lists it.
 * A loader (`--loader`, `--experimental-loader`) is not among them: it
 * changes how every module is found and read, which no list of files says,
 * so it keeps every test like any option that is not known to be harmless.
 */
const PRELOADS = ["-r", "--require", "--import"];

/**
 * Node options that change neither which modules a test loads nor how they
 * are resolved. Every other option keeps every test.
 */
const HARMLESS = [
  "--abort-on-uncaught-exception",
  "--enable-source-maps",
  "--experimental-vm-modules",
  "--expose-gc",
  "--inspect",
  "--inspect-brk",
  "--no-deprecation",
  "--no-warnings",
  "--throw-deprecation",
  "--trace-deprecation",
  "--trace-uncaught",
  "--trace-warnings"
];

/** The same, with a value: `--name=value`, or the next word. */
const HARMLESS_WITH_VALUE = [
  "--inspect-port",
  "--max-http-header-size",
  "--max-old-space-size",
  "--max-semi-space-size",
  "--stack-trace-limit",
  "--unhandled-rejections"
];

const real = (path: string): string => {
  try {
    return realpathSync(path);
  } catch {
    return resolve(path);
  }
};

/** `path` as the documents write paths: relative to `root`, with `/`. */
export function inRoot(root: string, path: string): string {
  return relative(real(root), real(path)).split(sep).join("/");
}

/**
 * Whether the module `value` that node preloads from `cwd` is code of an
 * installed third-party package: its real path, after links, is inside a
 * `node_modules` directory. Such code changes only with a lockfile or a
 * manifest, and the selection follows those. A package of the workspace
 * that is linked into `node_modules` has its real path in the workspace,
 * and is not one.
 *
 * A package is looked for as node does, in the `node_modules` of `cwd` and
 * of the directories above it. Every directory of its name on that way must
 * be an installed one, and so must those in the directories of `NODE_PATH`,
 * where node looks last: which of them node takes can depend on the file
 * that is asked for.
 */
export function installed(value: string, cwd: string): boolean {
  const inside = (path: string): boolean => {
    try {
      return realpathSync(path).split(sep).includes("node_modules");
    } catch {
      return false;
    }
  };
  if (/^\.{0,2}[\\/]/.test(value) || isAbsolute(value)) {
    return inside(isAbsolute(value) ? value : join(cwd, value));
  }
  if (value.includes(":")) {
    return false;
  }
  const parts = value.split("/");
  const name = value.startsWith("@") ? parts.slice(0, 2).join("/") : parts[0];
  const found = (process.env.NODE_PATH ?? "")
    .split(delimiter)
    .filter((dir) => dir !== "")
    .map((dir) => join(dir, name))
    .filter((candidate) => existsSync(candidate));
  for (let dir = resolve(cwd); ; dir = dirname(dir)) {
    const candidate = join(dir, "node_modules", name);
    if (existsSync(candidate)) {
      found.push(candidate);
    }
    if (dirname(dir) === dir) {
      break;
    }
  }
  return found.length > 0 && found.every(inside);
}

const DEPENDENCY_FIELDS = [
  "dependencies",
  "devDependencies",
  "optionalDependencies",
  "peerDependencies"
];

/**
 * Whether `spec`, what a manifest asks for as a dependency, is answered by
 * a registry: a version, a range or a tag, an `npm:` alias, a `catalog:`
 * entry. Anything else can be a directory of the repository that the
 * package manager copies into `node_modules` (`file:`, `link:`, `portal:`,
 * `workspace:`, a path), or code from elsewhere.
 */
export function fromRegistry(spec: unknown): boolean {
  if (typeof spec !== "string") {
    return false;
  }
  if (spec.startsWith("catalog:")) {
    return true;
  }
  // `npm:name@range`: the range, of a package of the registry.
  const at = spec.lastIndexOf("@");
  const range = spec.startsWith("npm:")
    ? at > 4
      ? spec.slice(at + 1)
      : ""
    : spec;
  return /^[\w.^~<>=*| -]*$/.test(range);
}

/** Whether an entry below `value` whose key names `name` is not from a registry. */
function overridden(value: unknown, name: string, named = false): boolean {
  if (typeof value === "string") {
    return named && !fromRegistry(value);
  }
  if (typeof value !== "object" || value === null) {
    return false;
  }
  return Object.entries(value).some(([key, inner]) =>
    overridden(inner, name, named || key.includes(name))
  );
}

/**
 * Whether the package `name`, preloaded from `cwd`, is one a registry
 * answers for, by the manifests of `cwd` and of the directories above it:
 * the nearest one that declares the package asks for it by a version, and
 * none of them overrides it with something else. `false` when no manifest
 * declares it, or one cannot be read.
 */
export function declaredFromRegistry(name: string, cwd: string): boolean {
  let declared: boolean | undefined;
  for (let dir = resolve(cwd); ; dir = dirname(dir)) {
    const path = join(dir, "package.json");
    if (existsSync(path)) {
      let manifest: Record<string, unknown>;
      try {
        manifest = JSON.parse(readFileSync(path, "utf8")) ?? {};
      } catch {
        return false;
      }
      const overrides = [
        manifest.overrides,
        manifest.resolutions,
        (manifest.pnpm as Record<string, unknown> | undefined)?.overrides
      ];
      if (overrides.some((value) => overridden(value, name))) {
        return false;
      }
      for (const field of DEPENDENCY_FIELDS) {
        const spec = (manifest[field] as Record<string, unknown> | undefined)?.[
          name
        ];
        if (spec !== undefined && declared === undefined) {
          declared = fromRegistry(spec);
        }
      }
      if (declared === false) {
        return false;
      }
    }
    if (dirname(dir) === dir) {
      return declared === true;
    }
  }
}

const isPath = (value: string): boolean =>
  /^\.{0,2}[\\/]/.test(value) || isAbsolute(value);

/** The name of the package that the request `value` asks for. */
const packageOf = (value: string): string => {
  const parts = value.split("/");
  return value.startsWith("@") ? parts.slice(0, 2).join("/") : parts[0];
};

/**
 * Why the options node runs with (`options`: `process.execArgv` and the
 * words of `NODE_OPTIONS`) are not those of the run the selection was made
 * for, if they are not: an option that is not known to be harmless, or a
 * preloaded module that is neither
 *
 * - a file of the repository that the document lists (`preloads`: the
 *   selection takes it as an input of every test), nor
 * - a module of a package in `vouched` (the user says that it reads nothing
 *   of the repository that a test depends on) which is installed
 *   ([`installed`]) from a registry ([`declaredFromRegistry`]).
 */
export function nodeOptions(
  options: string[],
  preloads: string[],
  root: string,
  cwd: string,
  vouched: string[] = []
): string | undefined {
  for (let index = 0; index < options.length; index += 1) {
    const option = options[index];
    const equals = option.indexOf("=");
    const name = equals === -1 ? option : option.slice(0, equals);
    const attached = equals === -1 ? undefined : option.slice(equals + 1);
    if (PRELOADS.includes(name)) {
      const value = attached ?? options[(index += 1)];
      if (value === undefined) {
        return `node runs with ${name} and no module`;
      }
      if (isPath(value)) {
        let file = isAbsolute(value) ? value : join(cwd, value);
        try {
          file = createRequire(join(cwd, "package.json")).resolve(file);
        } catch {
          // Not a module node finds: as it is written.
        }
        if (!preloads.includes(inRoot(root, file))) {
          return `node preloads ${value}, which the selection does not account for`;
        }
      } else if (!vouched.includes(packageOf(value))) {
        return `node preloads ${value}, which the selection does not account for (the \`preloads\` option of the plugin can vouch for an installed package)`;
      } else if (
        !installed(value, cwd) ||
        !declaredFromRegistry(packageOf(value), cwd)
      ) {
        return `node preloads ${value}, which is not a package installed from a registry`;
      }
    } else if (HARMLESS_WITH_VALUE.includes(name)) {
      if (attached === undefined) {
        index += 1;
      }
    } else if (!HARMLESS.includes(name)) {
      return `node runs with ${option}, which the selection does not account for`;
    }
  }
  return undefined;
}

/** The words of `NODE_OPTIONS`, or `undefined` when they cannot be told apart. */
export function words(value: string | undefined): string[] | undefined {
  if (value === undefined || value.trim() === "") {
    return [];
  }
  return /["'\\]/.test(value) ? undefined : value.trim().split(/\s+/);
}

/**
 * Why this process is not the run the selection was made for, if it is not:
 * what can be said before the runner's configuration is looked at.
 */
export function processDiffers(
  selection: Selection,
  runner: string,
  vouched: string[] = []
): { assumptions: Assumptions; why?: undefined } | { why: string } {
  const assumptions = selection.assumptions;
  if (!assumptions) {
    return { why: `the selection says nothing of a run of ${runner}` };
  }
  const cwd = inRoot(selection.root, process.cwd());
  if (cwd !== assumptions.cwd.replace(/^\.$/, "")) {
    return {
      why: `the selection was made for a run in ${assumptions.cwd || "."}, and this one is in ${cwd || "."}`
    };
  }
  const fromEnv = words(process.env.NODE_OPTIONS);
  if (!fromEnv) {
    return { why: "NODE_OPTIONS cannot be read" };
  }
  const why = nodeOptions(
    [...process.execArgv, ...fromEnv],
    assumptions.preloads,
    selection.root,
    process.cwd(),
    vouched
  );
  return why ? { why } : { assumptions };
}

/**
 * A value in a form that compares by content: keys sorted, a function by
 * its source, a regular expression by its text. Throws for a value that is
 * nested too deep to compare.
 */
export function canonical(value: unknown, above: unknown[] = []): unknown {
  if (typeof value === "function") {
    return `[function] ${value}`;
  }
  if (typeof value === "bigint" || typeof value === "symbol") {
    return String(value);
  }
  if (typeof value !== "object" || value === null) {
    return value;
  }
  if (
    value instanceof RegExp ||
    value instanceof URL ||
    value instanceof Date
  ) {
    return `[${value.constructor.name}] ${String(value)}`;
  }
  if (above.includes(value)) {
    return "[circular]";
  }
  if (above.length > 16) {
    throw new Error("a value is nested too deep to compare");
  }
  const inner = [...above, value];
  if (Array.isArray(value)) {
    return value.map((item) => canonical(item, inner));
  }
  if (value instanceof Map || value instanceof Set) {
    return [...value].map((item) => canonical(item, inner));
  }
  const object = value as Record<string, unknown>;
  return Object.fromEntries(
    Object.keys(object)
      .sort()
      .filter((key) => object[key] !== undefined)
      .map((key) => [key, canonical(object[key], inner)])
  );
}

export const same = (a: unknown, b: unknown): boolean =>
  JSON.stringify(canonical(a)) === JSON.stringify(canonical(b));

/**
 * The keys, in order, whose values differ between `expected` and `actual`,
 * among all keys of both but `ignored`.
 */
export function differingKeys(
  expected: object,
  actual: object,
  ignored: ReadonlySet<string>
): string[] {
  const a = expected as Record<string, unknown>;
  const b = actual as Record<string, unknown>;
  return [...new Set([...Object.keys(a), ...Object.keys(b)])]
    .sort()
    .filter((key) => !ignored.has(key) && !same(a[key], b[key]));
}

/** `keys` as a message names them: the first three, and how many more. */
export function named(keys: string[]): string {
  const more = keys.length > 3 ? ` and ${keys.length - 3} more` : "";
  return `${keys
    .slice(0, 3)
    .map((key) => `\`${key}\``)
    .join(", ")}${more}`;
}

/** The value at `path` (`resolve.alias`) of `object`. */
export function at(object: unknown, path: string): unknown {
  return path
    .split(".")
    .reduce<unknown>(
      (value, key) =>
        typeof value === "object" && value !== null
          ? (value as Record<string, unknown>)[key]
          : undefined,
      object
    );
}

/** What the document says the selection read of a run's configuration. */
export interface Reading {
  /** The repository root. */
  root: string;
  /** The directories a path that is not absolute is taken from. */
  bases: string[];
  /** The files of `Assumptions.inputs`. */
  inputs: ReadonlySet<string>;
  /** The directories of `Assumptions.directories`. */
  directories: ReadonlySet<string>;
}

/** The reading of the run of `assumptions`, with `bases` for relative paths. */
export function readingOf(
  selection: Selection,
  assumptions: Assumptions,
  bases: string[]
): Reading {
  return {
    root: real(selection.root),
    bases: [...new Set(bases.map((base) => resolve(base)))],
    inputs: new Set(assumptions.inputs),
    directories: new Set(assumptions.directories)
  };
}

/** Characters with which a string is a pattern, or a template of a path. */
const PATTERN = /[$*?()[\]{}|^+\\]/;

/**
 * The files and directories of the repository that the string `text` of a
 * resolved configuration names, as real paths relative to the root: `text`
 * as a path (a `file:` URL is one), absolute or from each of `bases`. A
 * pattern or template that is no path names the directory in front of its
 * first special character (`/repo/src/$1`, the target of an alias, names
 * `/repo/src`). Installed code (a `node_modules` directory in the real
 * path) and paths outside the repository are not named: they are not what
 * a change of the repository's files changes.
 */
export function namedPaths(
  text: string,
  reading: Reading
): { path: string; directory: boolean }[] {
  let value = text;
  if (value.startsWith("file://")) {
    try {
      value = fileURLToPath(value);
    } catch {
      return [];
    }
  }
  if (value === "" || value.length > 4096 || /[\0\n]/.test(value)) {
    return [];
  }
  const existing = (path: string): string[] =>
    (isAbsolute(path)
      ? [path]
      : reading.bases.map((base) => resolve(base, path))
    ).filter((candidate) => existsSync(candidate));
  let found = existing(value);
  if (found.length === 0) {
    const special = value.search(PATTERN);
    const cut = special === -1 ? -1 : value.lastIndexOf("/", special);
    if (cut > 0) {
      found = existing(value.slice(0, cut));
    }
  }
  // A word without a separator (`test`, `node`, `forks`) is the name of a
  // mode, an environment or a pool far more often than a path: it names a
  // file that is there, and no directory. (Jest's `moduleDirectories`, whose
  // words are directories, have a rule of their own.)
  const word = !isAbsolute(value) && !/^\.|[\\/]/.test(value);
  const named: { path: string; directory: boolean }[] = [];
  for (const candidate of found) {
    const path = real(candidate);
    const inside = relative(reading.root, path);
    if (
      inside.startsWith("..") ||
      isAbsolute(inside) ||
      inside.split(sep).includes("node_modules")
    ) {
      continue;
    }
    let directory = false;
    try {
      directory = statSync(path).isDirectory();
    } catch {
      continue;
    }
    if (directory && word) {
      continue;
    }
    named.push({ path: inside.split(sep).join("/"), directory });
  }
  return named;
}

/**
 * The first value of the resolved configuration `config` that names a file
 * or a directory of the repository which the selection did not read from
 * the configuration, with the key it is below: `undefined` when there is
 * none. Every string at any depth of every key but `exempt` is looked at.
 *
 * The selection is made from what `turbo trace` reads of a configuration
 * file without running it. This is the check of that reading against what
 * the runner really resolved: a setup file whose path is computed, a
 * directory that modules are found in, anything the reading missed, keeps
 * every test.
 */
export function unread(
  config: Record<string, unknown>,
  exempt: ReadonlySet<string>,
  reading: Reading
): { key: string; path: string } | undefined {
  const seen = new Set<unknown>();
  const walk = (value: unknown, depth: number): string | undefined => {
    if (typeof value === "string") {
      const missed = namedPaths(value, reading).find(
        ({ path, directory }) =>
          !(directory ? reading.directories : reading.inputs).has(path)
      );
      return missed ? missed.path || "." : undefined;
    }
    if (typeof value !== "object" || value === null || seen.has(value)) {
      return undefined;
    }
    if (value instanceof RegExp || value instanceof Date) {
      return undefined;
    }
    if (depth > 16) {
      throw new Error("a value is nested too deep to look at");
    }
    seen.add(value);
    const inner =
      value instanceof URL
        ? [value.href]
        : Array.isArray(value)
          ? value
          : value instanceof Map
            ? [...value.keys(), ...value.values()]
            : value instanceof Set
              ? [...value]
              : Object.values(value);
    for (const item of inner) {
      const path = walk(item, depth + 1);
      if (path !== undefined) {
        return path;
      }
    }
    return undefined;
  };
  for (const key of Object.keys(config).sort()) {
    if (exempt.has(key)) {
      continue;
    }
    const path = walk(config[key], 0);
    if (path !== undefined) {
      return { key, path };
    }
  }
  return undefined;
}
