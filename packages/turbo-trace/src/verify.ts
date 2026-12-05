import { existsSync, realpathSync } from "node:fs";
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
 */
const PRELOADS = [
  "-r",
  "--require",
  "--import",
  "--loader",
  "--experimental-loader"
];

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

/**
 * Why the options node runs with (`options`: `process.execArgv` and the
 * words of `NODE_OPTIONS`) are not those of the run the selection was made
 * for, if they are not: a preloaded module that is neither of an installed
 * package ([`installed`]) nor listed in `preloads`, or an option that is not
 * known to be harmless.
 */
export function nodeOptions(
  options: string[],
  preloads: string[],
  root: string,
  cwd: string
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
      const module = /^\.{0,2}[\\/]/.test(value)
        ? inRoot(root, isAbsolute(value) ? value : join(cwd, value))
        : value;
      if (!installed(value, cwd) && !preloads.includes(module)) {
        return `node preloads ${value}, which the selection does not account for`;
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
  runner: string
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
    process.cwd()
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
