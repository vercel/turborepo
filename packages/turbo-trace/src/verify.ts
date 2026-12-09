import {
  closeSync,
  existsSync,
  openSync,
  readFileSync,
  readSync,
  readdirSync,
  realpathSync,
  statSync
} from "node:fs";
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

const isPath = (value: string): boolean =>
  /^\.{0,2}[\\/]/.test(value) || isAbsolute(value);

/** The name of the package that the request `value` asks for. */
const packageOf = (value: string): string => {
  const parts = value.split("/");
  return value.startsWith("@") ? parts.slice(0, 2).join("/") : parts[0];
};

/** A package in a `node_modules` directory. */
export interface Installed {
  /** Its directory. */
  dir: string;
  /** The name it is installed under: what a request for it starts with. */
  name: string;
  /** The directory that holds the outermost `node_modules` of its path. */
  top: string;
  /** The directory of pnpm's store that holds it (`name@version`), if one does. */
  store?: string;
}

/**
 * The installed package that holds the real path `path`: the package below
 * the innermost `node_modules` directory of the path. `undefined` for a path
 * that is in no `node_modules` directory, which is a file of the repository
 * or of the machine.
 */
export function installedPackage(path: string): Installed | undefined {
  const parts = path.split(sep);
  const last = parts.lastIndexOf("node_modules");
  if (last === -1) {
    return undefined;
  }
  const length = parts[last + 1]?.startsWith("@") ? 2 : 1;
  const name = parts.slice(last + 1, last + 1 + length);
  if (name.length !== length || name.some((part) => part === "")) {
    return undefined;
  }
  return {
    dir: parts.slice(0, last + 1 + length).join(sep),
    name: name.join("/"),
    top: parts.slice(0, parts.indexOf("node_modules")).join(sep) || sep,
    store: parts[last - 2] === ".pnpm" ? parts[last - 1] : undefined
  };
}

/** A lockfile entry of a package: its version, and whether a registry answers for it. */
interface Locked {
  version: string;
  registry: boolean;
}

const VERSION = /^\d+\.\d+\.\d+[0-9A-Za-z.+-]*$/;

const unquoted = (text: string): string => text.replace(/^(['"])(.*)\1$/, "$2");

/**
 * The documents of a `pnpm-lock.yaml`, as pnpm itself tells them apart
 * (`lockfile/fs` of pnpm 11: `extractEnvDocument`, `extractMainDocument`).
 *
 * The file is one YAML document, or two: when it starts with a line `---`,
 * the first document is the lockfile of pnpm's own tooling (the package
 * manager of `packageManager` and the `configDependencies`, which are not
 * installed among the packages of the workspace) and what follows the next
 * line `---` is the lockfile of the workspace. `main` is the lockfile of
 * the workspace: what `node_modules` was installed from.
 */
export function pnpmDocuments(text: string): {
  main: string;
  environment?: string;
} {
  const content = text.replace(/^\uFEFF/, "").replace(/\r\n/g, "\n");
  if (!content.startsWith("---\n")) {
    return { main: content };
  }
  const separator = content.indexOf("\n---\n", 3);
  return separator === -1
    ? { main: "", environment: content.slice(4) }
    : {
        main: content.slice(separator + 5),
        environment: content.slice(4, separator)
      };
}

/**
 * The entries of the package `name` below `packages:` of one document of a
 * `pnpm-lock.yaml` ([`pnpmDocuments`]). An entry is a registry one when its
 * key is the name and a version, and its `resolution` has an `integrity`
 * and names neither a directory nor a file.
 */
export function pnpmLocked(text: string, name: string): Locked[] {
  const lines = text.split(/\r?\n/);
  const entries: Locked[] = [];
  let index = lines.indexOf("packages:");
  if (index === -1) {
    return entries;
  }
  for (index += 1; index < lines.length; index += 1) {
    const line = lines[index];
    if (/^\S/.test(line)) {
      break;
    }
    const header = /^ {2}(\S.*):\s*$/.exec(line);
    if (!header) {
      continue;
    }
    // `name@1.0.0`, `/name@1.0.0(peer@2.0.0)`, `/name/1.0.0_peer@2.0.0`.
    const key = unquoted(header[1]).replace(/^\//, "");
    if (!key.startsWith(`${name}@`) && !key.startsWith(`${name}/`)) {
      continue;
    }
    const rest = key.slice(name.length + 1);
    const version = rest.split(/[(_]/)[0];
    let resolution = "";
    for (let inner = index + 1; inner < lines.length; inner += 1) {
      if (!/^ {3,}\S/.test(lines[inner]) && lines[inner].trim() !== "") {
        break;
      }
      const start = /^( +)resolution:(.*)$/.exec(lines[inner]);
      if (!start) {
        continue;
      }
      resolution = start[2];
      for (let more = inner + 1; more < lines.length; more += 1) {
        const indent = /^( *)\S/.exec(lines[more])?.[1].length ?? 0;
        if (indent <= start[1].length) {
          break;
        }
        resolution += `\n${lines[more]}`;
      }
      break;
    }
    entries.push({
      version,
      registry:
        VERSION.test(version) &&
        /\bintegrity:/.test(resolution) &&
        !/\b(directory|type):/.test(resolution) &&
        !/\btarball:\s*['"]?file:/.test(resolution)
    });
  }
  return entries;
}

/**
 * The entries of the package `name` in a `yarn.lock`, of yarn 1 or later.
 * A registry one is `resolved` from a URL (yarn 1) or has the `resolution`
 * `name@npm:version`.
 */
export function yarnLocked(text: string, name: string): Locked[] {
  const entries: Locked[] = [];
  for (const block of text.split(/\r?\n(?=\S)/)) {
    const [header, ...body] = block.split(/\r?\n/);
    const specs = header
      .replace(/:\s*$/, "")
      .split(",")
      .map((spec) => unquoted(spec.trim()));
    if (!specs.some((spec) => spec.startsWith(`${name}@`))) {
      continue;
    }
    const field = (key: string): string | undefined => {
      const line = body.find((text) =>
        new RegExp(`^\\s+${key}:?\\s`).test(text)
      );
      return line === undefined
        ? undefined
        : unquoted(line.replace(new RegExp(`^\\s+${key}:?\\s+`), "").trim());
    };
    const version = field("version") ?? "";
    const resolution = field("resolution");
    entries.push({
      version,
      registry:
        VERSION.test(version) &&
        (resolution === undefined
          ? /^https?:\/\//.test(field("resolved") ?? "")
          : resolution === `${name}@npm:${version}`)
    });
  }
  return entries;
}

/** The most lockfile entries a walk of dependencies looks at. */
const CLOSURE_LIMIT = 20000;

/**
 * A dependency that the lockfile does not have from a registry by the way
 * it is written: a directory or a file of the repository (`link:`, `file:`,
 * `workspace:`, `portal:`), a patched package, a git repository, the URL
 * of an archive.
 */
const REDIRECTED =
  /^(?:link|file|workspace|portal|patch|exec|git|github|gitlab|bitbucket|gist|https?|ssh|git\+[a-z]+):|patch_hash|^[\w.-]+\/[\w.-]+(?:#|$)|:\/\//;

/** An entry of `packages:` or `snapshots:` of a `pnpm-lock.yaml`. */
interface PnpmEntry {
  /** The text of `resolution`. */
  resolution?: string;
  /** `dependencies` and `optionalDependencies`: name and what it is locked to. */
  dependencies: [string, string][];
}

/**
 * The entries of the top-level block `section:` (`packages`, `snapshots`)
 * of one document of a `pnpm-lock.yaml`, by key without a leading `/`.
 */
export function pnpmEntries(
  text: string,
  section: string
): Map<string, PnpmEntry> {
  const lines = text.split(/\r?\n/);
  const entries = new Map<string, PnpmEntry>();
  let index = lines.indexOf(`${section}:`);
  if (index === -1) {
    return entries;
  }
  let entry: PnpmEntry | undefined;
  // The block of the entry that the lines are in, and its indentation.
  let block: { name: string; indent: number } | undefined;
  for (index += 1; index < lines.length; index += 1) {
    const line = lines[index];
    if (/^\S/.test(line)) {
      break;
    }
    if (line.trim() === "") {
      continue;
    }
    const header = /^ {2}(\S.*?):\s*(\{\s*\})?\s*$/.exec(line);
    if (header) {
      entry = { dependencies: [] };
      block = undefined;
      entries.set(unquoted(header[1]).replace(/^\//, ""), entry);
      continue;
    }
    if (!entry) {
      continue;
    }
    const indent = /^ */.exec(line)?.[0].length ?? 0;
    if (block && indent > block.indent) {
      if (block.name === "resolution") {
        entry.resolution += `\n${line}`;
      } else {
        const pair = /^ +(?:(['"])(.+?)\1|([^\s'":][^:]*?)):\s+(.*?)\s*$/.exec(
          line
        );
        // A line that is not a name and a value: a dependency that cannot
        // be looked up.
        entry.dependencies.push(
          pair ? [pair[2] ?? pair[3], unquoted(pair[4])] : [line.trim(), ""]
        );
      }
      continue;
    }
    block = undefined;
    const start =
      /^ +(resolution|dependencies|optionalDependencies):(.*)$/.exec(line);
    if (!start) {
      continue;
    }
    if (start[1] === "resolution") {
      entry.resolution = start[2];
      block = { name: start[1], indent };
    } else if (start[2].trim() === "") {
      block = { name: start[1], indent };
    } else if (!/^\s*\{\s*\}\s*$/.test(start[2])) {
      // Dependencies written in one line: not what pnpm writes.
      entry.dependencies.push([start[2].trim(), ""]);
    }
  }
  return entries;
}

/** Whether the `resolution` of an entry of pnpm's lockfile is a registry's. */
const pnpmRegistry = (resolution: string | undefined): boolean =>
  resolution !== undefined &&
  /\bintegrity:/.test(resolution) &&
  !/\b(directory|type):/.test(resolution) &&
  !/\btarball:\s*['"]?file:/.test(resolution);

/**
 * The name and the version of the key of an entry of pnpm's lockfile:
 * `name@1.0.0`, `name@1.0.0(peer@2.0.0)`, `@scope/name@1.0.0`, and
 * `name/1.0.0_peer@2.0.0` of the first lockfiles.
 */
function pnpmKey(key: string): { name: string; version: string } | undefined {
  const old = /^((?:@[^/@]+\/)?[^/@]+)\/(\d[^_/(]*)(?:[_(].*)?$/.exec(key);
  if (old) {
    return { name: old[1], version: old[2] };
  }
  const plain = key.split("(")[0];
  const at = plain.lastIndexOf("@");
  return at > 0
    ? { name: plain.slice(0, at), version: plain.slice(at + 1) }
    : undefined;
}

/**
 * The names of the packages that the copies of `names` at `version` depend
 * on, at any depth, by the workspace's document `text` of a
 * `pnpm-lock.yaml`: `undefined` when one of them is not an entry of a
 * registry.
 *
 * A package runs the code of what it depends on, and an override can put a
 * directory of the repository in the place of any of them (`link:`,
 * `file:`), patch one, or take one from a git repository or the URL of an
 * archive. Such a dependency is written where it is used: in the
 * `dependencies` of an entry (of `snapshots`, or of `packages` before
 * lockfile version 9). One that is not found, and a walk of more than
 * [`CLOSURE_LIMIT`] entries, are refused too.
 */
export function pnpmClosure(
  text: string,
  names: string[],
  version: string
): string[] | undefined {
  const packages = pnpmEntries(text, "packages");
  const snapshots = text.split(/\r?\n/).includes("snapshots:")
    ? pnpmEntries(text, "snapshots")
    : packages;
  const start = [...snapshots.keys()].filter((key) => {
    const parsed = pnpmKey(key);
    return (
      parsed !== undefined &&
      names.includes(parsed.name) &&
      parsed.version === version
    );
  });
  if (start.length === 0) {
    return undefined;
  }
  const seen = new Set<string>(start);
  const found = new Set<string>();
  const queue = [...start];
  for (let key = queue.pop(); key !== undefined; key = queue.pop()) {
    for (const [name, locked] of snapshots.get(key)?.dependencies ?? []) {
      if (locked === "" || REDIRECTED.test(locked)) {
        return undefined;
      }
      // `1.0.0(peer@2.0.0)` of the name; another package under the name
      // (`other@1.0.0`, `/other@1.0.0`, `/other/1.0.0`).
      const next = [
        `${name}@${locked}`,
        `${name}/${locked}`,
        locked.replace(/^\//, "")
      ].find((candidate) => snapshots.has(candidate));
      const parsed = next === undefined ? undefined : pnpmKey(next);
      if (next === undefined || parsed === undefined) {
        return undefined;
      }
      const resolution = (
        packages.get(next) ?? packages.get(next.split("(")[0])
      )?.resolution;
      if (
        next.includes("patch_hash") ||
        !VERSION.test(parsed.version) ||
        !pnpmRegistry(resolution)
      ) {
        return undefined;
      }
      found.add(name);
      found.add(parsed.name);
      if (!seen.has(next)) {
        seen.add(next);
        queue.push(next);
        if (seen.size > CLOSURE_LIMIT) {
          return undefined;
        }
      }
    }
  }
  return [...found];
}

/** Whether an entry of `packages` of npm's lockfile is a registry's. */
const npmRegistry = (entry: Record<string, unknown> | undefined): boolean =>
  typeof entry?.integrity === "string" &&
  entry.link !== true &&
  (entry.resolved === undefined || /^https?:\/\//.test(String(entry.resolved)));

/** The path `path` of a lockfile and each directory above it, the root (`""`) last. */
function above(path: string): string[] {
  const dirs = [path];
  for (let dir = path; dir.includes("/");) {
    dir = dir.slice(0, dir.lastIndexOf("/"));
    dirs.push(dir);
  }
  return path === "" ? dirs : [...dirs, ""];
}

/**
 * The same for the package at `path` (`node_modules/name`) of `packages`
 * of npm's lockfile: each dependency is the entry that node finds from the
 * package's directory, in a `node_modules` of it or of a directory above.
 * A link (to a package of the workspace, to a `file:` directory), an entry
 * without the checksum of a registry, a git repository, a dependency that
 * is asked for by a path or a URL and one without an entry are refused. An optional or a peer dependency that has
 * no entry is not installed.
 */
export function npmClosure(
  packages: Record<string, Record<string, unknown> | undefined>,
  path: string
): string[] | undefined {
  const seen = new Set<string>([path]);
  const found = new Set<string>();
  const queue = [path];
  for (let at = queue.pop(); at !== undefined; at = queue.pop()) {
    const entry = packages[at] ?? {};
    for (const [key, needed] of [
      ["dependencies", true],
      ["optionalDependencies", false],
      ["peerDependencies", false]
    ] as const) {
      const listed = entry[key];
      for (const [name, range] of typeof listed === "object" && listed !== null
        ? Object.entries(listed)
        : []) {
        if (typeof range === "string" && REDIRECTED.test(range)) {
          return undefined;
        }
        const next = above(at)
          .map((dir) => `${dir === "" ? "" : `${dir}/`}node_modules/${name}`)
          .find((candidate) => packages[candidate] !== undefined);
        if (next === undefined) {
          if (needed) {
            return undefined;
          }
          continue;
        }
        // A package that came inside the archive of another is that one's.
        if (packages[next]?.inBundle !== true && !npmRegistry(packages[next])) {
          return undefined;
        }
        found.add(name);
        if (!seen.has(next)) {
          seen.add(next);
          queue.push(next);
          if (seen.size > CLOSURE_LIMIT) {
            return undefined;
          }
        }
      }
    }
  }
  return [...found];
}

/** An entry of a `yarn.lock`: what it is asked for by, and what it says. */
interface YarnEntry {
  specs: string[];
  name: string;
  version: string;
  registry: boolean;
  /** `dependencies` and `optionalDependencies`: name and range. */
  dependencies: [string, string][];
}

/** The name of the package that the request `spec` (`name@^1.0.0`) of a `yarn.lock` asks for. */
const yarnName = (spec: string): string =>
  /^(@?[^@]+)@/.exec(spec)?.[1] ?? spec;

/** The entries of a `yarn.lock`, of yarn 1 or later. */
export function yarnEntries(text: string): YarnEntry[] {
  const entries: YarnEntry[] = [];
  for (const block of text.split(/\r?\n(?=\S)/)) {
    const [header, ...body] = block.split(/\r?\n/);
    if (!/:\s*$/.test(header) || header.startsWith("#")) {
      continue;
    }
    const specs = header
      .replace(/:\s*$/, "")
      .replace(/^(['"])([^'"]*)\1$/, "$2")
      .split(",")
      .map((spec) => unquoted(spec.trim()));
    const fields = new Map<string, string>();
    const dependencies: [string, string][] = [];
    let inside: string | undefined;
    for (const line of body) {
      const pair = /^( +)(?:(['"])(.+?)\2|([^\s'":]+)):?(?:\s+(.*?))?\s*$/.exec(
        line
      );
      if (!pair) {
        continue;
      }
      const key = pair[3] ?? pair[4];
      const value = unquoted(pair[5] ?? "");
      if (pair[1].length <= 2) {
        fields.set(key, value);
        inside = value === "" ? key : undefined;
      } else if (
        pair[1].length === 4 &&
        (inside === "dependencies" || inside === "optionalDependencies")
      ) {
        dependencies.push([key, value]);
      }
    }
    const name = yarnName(specs[0]);
    const version = fields.get("version") ?? "";
    const resolution = fields.get("resolution");
    entries.push({
      specs,
      name,
      version,
      registry:
        VERSION.test(version) &&
        (resolution === undefined
          ? /^https?:\/\//.test(fields.get("resolved") ?? "")
          : resolution === `${name}@npm:${version}`),
      dependencies
    });
  }
  return entries;
}

/**
 * The same for a `yarn.lock`: a dependency is the entry that is asked for
 * by its name and its range (`name@^1.0.0`, `name@npm:^1.0.0`). Yarn writes
 * a dependency that `resolutions` redirect under what it is redirected to
 * (`name@link:./vendor/name`, `name@patch:...`), so its range has no entry:
 * refused, as is every package of the walk that has an entry which is not
 * a registry's.
 */
export function yarnClosure(
  text: string,
  names: string[],
  version: string
): string[] | undefined {
  const entries = yarnEntries(text);
  const bySpec = new Map<string, YarnEntry>();
  for (const entry of entries) {
    for (const spec of entry.specs) {
      bySpec.set(spec, entry);
    }
  }
  const start = entries.filter(
    (entry) => names.includes(entry.name) && entry.version === version
  );
  if (start.length === 0) {
    return undefined;
  }
  const seen = new Set<YarnEntry>(start);
  const found = new Set<string>();
  const queue = [...start];
  for (let entry = queue.pop(); entry !== undefined; entry = queue.pop()) {
    for (const [name, range] of entry.dependencies) {
      if (REDIRECTED.test(range)) {
        return undefined;
      }
      const next =
        bySpec.get(`${name}@${range}`) ?? bySpec.get(`${name}@npm:${range}`);
      if (!next?.registry) {
        return undefined;
      }
      found.add(name);
      found.add(next.name);
      if (!seen.has(next)) {
        seen.add(next);
        queue.push(next);
        if (seen.size > CLOSURE_LIMIT) {
          return undefined;
        }
      }
    }
  }
  return entries.some((entry) => found.has(entry.name) && !entry.registry)
    ? undefined
    : [...found];
}

/**
 * The keys of the top-level block `key:` of a YAML file as pnpm writes and
 * reads it (`patchedDependencies` of a lockfile or of
 * `pnpm-workspace.yaml`): the names at the first level of the block.
 */
function yamlBlockKeys(text: string, key: string): string[] {
  const lines = text.split(/\r?\n/);
  const start = lines.findIndex((line) =>
    new RegExp(`^(['"]?)${key}\\1:`).test(line)
  );
  const keys: string[] = [];
  if (start === -1) {
    return keys;
  }
  // A block written in one line (`{ name@1.0.0: file.patch }`).
  for (const match of lines[start].matchAll(
    /[{,]\s*(['"]?)([^'",:{}]+)\1\s*:/g
  )) {
    keys.push(match[2].trim());
  }
  let indent: number | undefined;
  for (let index = start + 1; index < lines.length; index += 1) {
    const line = lines[index];
    if (line.trim() === "" || /^\s*#/.test(line)) {
      continue;
    }
    const width = /^ */.exec(line)?.[0].length ?? 0;
    if (width === 0) {
      break;
    }
    indent ??= width;
    const entry = /^ +(?:(['"])(.+?)\1|([^\s'"][^:]*?))\s*:(\s|$)/.exec(line);
    if (width === indent && entry) {
      keys.push(entry[2] ?? entry[3]);
    }
  }
  return keys;
}

/** Whether `key` of a `patchedDependencies` names the package `name`: alone, or with a version or a range. */
const patchKeyOf = (key: string, name: string): boolean =>
  key === name || key.startsWith(`${name}@`);

/**
 * Whether the package manager, or `patch-package`, changes the installed
 * package `names` with a patch: a file of the repository that the lockfile's
 * entry of the package does not show. The code that runs is then the
 * registry's with the patch applied, and it changes when the patch does.
 *
 * - pnpm: `patchedDependencies` in each place pnpm reads it (the lockfile,
 *   `pnpm-workspace.yaml`, `pnpm` of the root `package.json`), a directory of
 *   the store or a key of the lockfile with a `patch_hash`;
 * - `patch-package`: a file `patches/<name>+<version>.patch` (also
 *   `<parent>++<name>+<version>.patch`) in a directory `patches` of the
 *   lockfile's directory, of `from`, or of a directory between them.
 *
 * Yarn writes a patched package as an entry of the protocol `patch:`, which
 * is no registry entry ([`yarnLocked`]).
 */
export function patched(
  installed: Installed,
  names: string[],
  dir: string,
  from: string[]
): boolean {
  const read = (file: string): string | undefined => {
    try {
      return readFileSync(join(dir, file), "utf8");
    } catch {
      return undefined;
    }
  };
  if (installed.store?.includes("patch_hash")) {
    return true;
  }
  const lock = read("pnpm-lock.yaml");
  if (lock !== undefined) {
    // `name@1.0.0(patch_hash=...)` among the snapshots, `/name@1.0.0_patch_hash=...`.
    const mentioned = lock.split(/\r?\n/).some((line) => {
      const key = unquoted(line.trim().replace(/:.*$/, "")).replace(/^\//, "");
      return (
        line.includes("patch_hash") &&
        names.some(
          (name) => key.startsWith(`${name}@`) || key.startsWith(`${name}/`)
        )
      );
    });
    if (
      mentioned ||
      yamlBlockKeys(lock, "patchedDependencies").some((key) =>
        names.some((name) => patchKeyOf(key, name))
      )
    ) {
      return true;
    }
  }
  const workspace = read("pnpm-workspace.yaml");
  if (
    workspace !== undefined &&
    yamlBlockKeys(workspace, "patchedDependencies").some((key) =>
      names.some((name) => patchKeyOf(key, name))
    )
  ) {
    return true;
  }
  const manifest = read("package.json");
  if (manifest !== undefined) {
    let keys: string[] = [];
    try {
      const parsed = JSON.parse(manifest);
      keys = Object.keys({
        ...parsed?.pnpm?.patchedDependencies,
        ...parsed?.patchedDependencies
      });
    } catch {
      // Not a manifest a package manager reads.
    }
    if (keys.some((key) => names.some((name) => patchKeyOf(key, name)))) {
      return true;
    }
  }
  // `patch-package` names a patch after the package and its version, with
  // `+` for the `/` of a scope and `++` between a package and one inside it.
  const places = new Set<string>([dir]);
  for (const start of from) {
    for (
      let at = resolve(start);
      at !== dir && at.startsWith(dir) && dirname(at) !== at;
      at = dirname(at)
    ) {
      places.add(at);
    }
  }
  for (const place of places) {
    let files: string[];
    try {
      files = readdirSync(join(place, "patches"));
    } catch {
      continue;
    }
    for (const file of files) {
      if (!file.endsWith(".patch")) {
        continue;
      }
      const last = file.split("++").pop() ?? file;
      if (names.some((name) => last.startsWith(`${name.replace("/", "+")}+`))) {
        return true;
      }
    }
  }
  return false;
}

/**
 * Whether the lockfile of the installation that `installed` is part of says
 * that this copy of the package came from a registry.
 *
 * The lockfile is where every way to redirect a package ends up: a
 * `file:`, `link:` or `workspace:` dependency, `overrides` and
 * `resolutions` of a manifest, `overrides` of `pnpm-workspace.yaml`, a
 * hook of `.pnpmfile.cjs`, a catalog. A copy of a directory of the
 * repository is code that changes with the repository's files, and no
 * registry entry. The lockfile is the one next to the outermost
 * `node_modules` directory of the package's path, or above it. Without a
 * lockfile of pnpm, npm or yarn the answer is `false`.
 *
 * A package that is patched from a file of the repository ([`patched`]) is
 * refused too, with any package manager: its lockfile entry stays a
 * registry one. `from` are the directories the run is made in.
 *
 * The same holds for every package that the package depends on, at any
 * depth ([`pnpmClosure`], [`npmClosure`], [`yarnClosure`]): the package
 * runs their code, and an override can put a directory of the repository
 * in the place of one of them while the entry of the package itself stays
 * a registry one.
 */
export function lockedFromRegistry(
  installed: Installed,
  from: string[] = []
): boolean {
  let manifest: { name?: unknown; version?: unknown };
  try {
    manifest = JSON.parse(
      readFileSync(join(installed.dir, "package.json"), "utf8")
    );
  } catch {
    return false;
  }
  const version = manifest.version;
  if (typeof version !== "string" || !VERSION.test(version)) {
    return false;
  }
  // An alias (`npm:`) is installed under one name and locked under another.
  const names = [
    ...new Set([
      installed.name,
      typeof manifest.name === "string" ? manifest.name : installed.name
    ])
  ];
  const all = (entries: Locked[]): boolean =>
    entries.length > 0 &&
    entries.every((entry) => entry.registry) &&
    entries.some((entry) => entry.version === version);
  for (let dir = installed.top; ; dir = dirname(dir)) {
    const read = (file: string): string | undefined => {
      try {
        return readFileSync(join(dir, file), "utf8");
      } catch {
        return undefined;
      }
    };
    const lockfile = [
      "pnpm-lock.yaml",
      "package-lock.json",
      "npm-shrinkwrap.json",
      "yarn.lock"
    ].some((file) => existsSync(join(dir, file)));
    if (lockfile && patched(installed, names, dir, [installed.top, ...from])) {
      return false;
    }
    // The packages that the package depends on, at any depth: all from a
    // registry (`undefined` otherwise), and none of them patched.
    const unpatched = (closure: string[] | undefined): boolean =>
      closure !== undefined &&
      (closure.length === 0 ||
        !patched({ ...installed, store: undefined }, closure, dir, [
          installed.top,
          ...from
        ]));
    const pnpm = read("pnpm-lock.yaml");
    if (pnpm !== undefined) {
      // A directory of the store is named by what it holds.
      const stored =
        installed.store === undefined ||
        names.some((name) => {
          const prefix = `${name.replace("/", "+")}@${version}`;
          return (
            installed.store?.startsWith(prefix) &&
            /^([_(]|$)/.test(installed.store.slice(prefix.length))
          );
        });
      // The copy is one of the workspace's lockfile. An entry of the name
      // in the lockfile of pnpm's own tooling is no entry of this copy, and
      // one that is no registry entry there is refused all the same.
      const { main, environment } = pnpmDocuments(pnpm);
      return (
        stored &&
        all(names.flatMap((name) => pnpmLocked(main, name))) &&
        names
          .flatMap((name) => pnpmLocked(environment ?? "", name))
          .every((entry) => entry.registry) &&
        unpatched(pnpmClosure(main, names, version))
      );
    }
    const npm = read("package-lock.json") ?? read("npm-shrinkwrap.json");
    if (npm !== undefined) {
      try {
        const packages = JSON.parse(npm).packages;
        const path = relative(dir, installed.dir).split(sep).join("/");
        const entry = packages?.[path];
        return (
          npmRegistry(entry) &&
          entry.version === version &&
          unpatched(npmClosure(packages, path))
        );
      } catch {
        return false;
      }
    }
    const yarn = read("yarn.lock");
    if (yarn !== undefined) {
      return (
        all(names.flatMap((name) => yarnLocked(yarn, name))) &&
        unpatched(yarnClosure(yarn, names, version))
      );
    }
    if (dirname(dir) === dir) {
      return false;
    }
  }
}

/**
 * The places node can take the module `value` from when it is asked for in
 * `cwd`: the file a path names, and for a package every directory of its
 * name in the `node_modules` of `cwd` and of the directories above it, and
 * in those of `NODE_PATH`, where node looks last. Which of them node takes
 * can depend on the file that is asked for, so each counts. `undefined`
 * for a request that names neither (a URL, a builtin).
 */
export function preloadPlaces(
  value: string,
  cwd: string
): string[] | undefined {
  let request = value;
  if (request.startsWith("file:")) {
    try {
      request = fileURLToPath(request);
    } catch {
      return undefined;
    }
  }
  if (isPath(request)) {
    const file = isAbsolute(request) ? request : join(cwd, request);
    try {
      return [createRequire(join(cwd, "package.json")).resolve(file)];
    } catch {
      // Not a module node finds: as it is written.
      return [file];
    }
  }
  if (request.includes(":")) {
    return undefined;
  }
  const name = packageOf(request);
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
  return found.length > 0 ? found : undefined;
}

/**
 * Whether every place node can take the package of the request `value`
 * from is an installed one: its real path, after links, is inside a
 * `node_modules` directory. A package of the workspace that is linked into
 * `node_modules` has its real path in the workspace, and is not one.
 */
export function installed(value: string, cwd: string): boolean {
  const places = preloadPlaces(value, cwd);
  return (
    places !== undefined &&
    places.every((place) => {
      try {
        return installedPackage(realpathSync(place)) !== undefined;
      } catch {
        return false;
      }
    })
  );
}

/**
 * Why the module `value` that node preloads is one the selection does not
 * account for, if it is: by what the request resolves to, it must be
 *
 * - a file of the repository that the document lists (`preloads`: the
 *   selection takes it as an input of every test), or
 * - a file of an installed package (in a `node_modules` directory of any
 *   layout, also when a program hands node its absolute path) that is in
 *   `vouched` (the user says that it reads nothing of the repository that a
 *   test depends on) and that the lockfile shows as installed from a
 *   registry ([`lockedFromRegistry`]).
 */
export function preloadDiffers(
  value: string,
  preloads: string[],
  root: string,
  cwd: string,
  vouched: string[]
): string | undefined {
  const unknown = `node preloads ${value}, which the selection does not account for`;
  const places = preloadPlaces(value, cwd);
  if (!places) {
    return unknown;
  }
  for (const place of places) {
    const path = real(place);
    const found = installedPackage(path);
    if (!found) {
      if (preloads.includes(inRoot(root, path))) {
        continue;
      }
      // A package that is a directory of the repository, or of the machine.
      return isPath(value) || value.startsWith("file:")
        ? unknown
        : `node preloads ${value}, which is not a package installed from a registry`;
    }
    if (!vouched.includes(found.name)) {
      return `${unknown} (the \`preloads\` option of the plugin can vouch for the installed package ${found.name})`;
    }
    if (!lockedFromRegistry(found, [cwd])) {
      return `node preloads ${value}, which is not a package installed from a registry`;
    }
  }
  return undefined;
}

/**
 * Why the options node runs with (`options`: `process.execArgv` and the
 * words of `NODE_OPTIONS`) are not those of the run the selection was made
 * for, if they are not: an option that is not known to be harmless, or a
 * preloaded module that the selection does not account for
 * ([`preloadDiffers`]).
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
      const why = preloadDiffers(value, preloads, root, cwd, vouched);
      if (why !== undefined) {
        return why;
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

/**
 * The directory of the repository that `NODE_PATH` makes node, and the
 * runners, look for modules in, if there is one: a module found there by
 * its bare name is one the selection does not follow. A directory of
 * installed packages (the store directories that pnpm's binaries put in
 * the variable) is none.
 */
export function nodePathInRepository(
  root: string,
  cwd: string
): string | undefined {
  for (const entry of (process.env.NODE_PATH ?? "").split(delimiter)) {
    if (entry === "" || !existsSync(resolve(cwd, entry))) {
      continue;
    }
    const inside = relative(real(root), real(resolve(cwd, entry)));
    if (
      !inside.startsWith("..") &&
      !isAbsolute(inside) &&
      !inside.split(sep).includes("node_modules")
    ) {
      return inside.split(sep).join("/") || ".";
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
  const lookedIn = nodePathInRepository(selection.root, process.cwd());
  if (lookedIn !== undefined) {
    return {
      why: `NODE_PATH names ${lookedIn}, a directory of the repository that the selection does not look for modules in`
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
  /** The directory of the task's package (`Assumptions.cwd`). */
  package?: string;
  /** `Assumptions.changed`: the changed files of that package, if said. */
  changed?: readonly string[];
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
    directories: new Set(assumptions.directories),
    package: assumptions.cwd,
    changed: assumptions.changed
  };
}

/** Characters with which a string is a pattern, or a template of a path. */
const PATTERN = /[$*?()[\]{}|^+\\]/;

/** Jest's word for the root directory of a project. */
const ROOT_DIR = "<rootDir>";

/**
 * A word at the start of a path that a tool puts a directory in the place
 * of: `<projectRoot>/macros`, `{workspaceRoot}/macros`, `${root}/macros`.
 */
const PLACEHOLDER = /^(?:<[\w.-]+>|\$?\{[\w.-]+\})(?=[\\/])/;

/**
 * What the string `text` of a resolved configuration can be the path of:
 * itself, and what it is with a directory in the place of a word that
 * stands for one.
 *
 * Jest replaces `<rootDir>` in the keys it knows to hold paths, and hands
 * every other string through as it is written: the options of a
 * transformer, of a test environment, `globals`. The code that gets such a
 * string replaces the word itself (ts-jest does for `tsconfig`), so
 * `<rootDir>/macros` names the directory `macros` of the project. The word
 * counts anywhere in a string. Another word in brackets or braces counts
 * at the start of a path: which directory its reader puts there is not
 * known, so it stands for each directory a path can be taken from
 * (`bases`), the package of the task and the root of the repository.
 */
export function spellings(text: string, reading: Reading): string[] {
  const all = [text];
  const add = (value: string) => {
    if (!all.includes(value)) {
      all.push(value);
    }
  };
  const at = text.indexOf(ROOT_DIR);
  const placeholder = PLACEHOLDER.exec(text)?.[0];
  if (at === -1 && placeholder === undefined) {
    return all;
  }
  const directories = [
    ...reading.bases,
    ...(reading.package === undefined
      ? []
      : [join(reading.root, reading.package)]),
    reading.root
  ];
  for (const directory of directories) {
    if (at !== -1) {
      // The word after something else (`--config=<rootDir>/a.json`): the
      // path starts at the word.
      add(text.slice(at).split(ROOT_DIR).join(directory));
    }
    if (placeholder !== undefined) {
      add(directory + text.slice(placeholder.length));
    }
  }
  return all;
}

/**
 * The files and directories of the repository that the string `text` of a
 * resolved configuration names, as real paths relative to the root: `text`
 * as a path (a `file:` URL is one), absolute or from each of `bases`, in
 * each of its [`spellings`]. A pattern or template that is no path names
 * the directory in front of its first special character (`/repo/src/$1`,
 * the target of an alias, names `/repo/src`). Installed code (a
 * `node_modules` directory in the real path) and paths outside the
 * repository are not named: they are not what a change of the repository's
 * files changes.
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
  const named: { path: string; directory: boolean }[] = [];
  for (const spelling of spellings(value, reading)) {
    for (const one of namedBy(spelling, reading)) {
      if (!named.some(({ path }) => path === one.path)) {
        named.push(one);
      }
    }
  }
  return named;
}

/** [`namedPaths`] of one spelling of a string. */
function namedBy(
  value: string,
  reading: Reading
): { path: string; directory: boolean }[] {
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
  const walk = (value: unknown): string | undefined =>
    eachString(value, (text) => {
      const missed = namedPaths(text, reading).find(
        ({ path, directory }) =>
          !(directory ? reading.directories : reading.inputs).has(path)
      );
      return missed ? missed.path || "." : undefined;
    });
  for (const key of Object.keys(config).sort()) {
    if (exempt.has(key)) {
      continue;
    }
    const path = walk(config[key]);
    if (path !== undefined) {
      return { key, path };
    }
  }
  return undefined;
}

/**
 * The first of the modules `modules` (reporters, a results processor: as
 * strings, or as the first item of a list with options) that is a file or
 * a directory of the repository which the selection did not read:
 * `undefined` when there is none. The runner loads such a module into its
 * own process, where it can fail the run for a test's result, and a name
 * the runner knows (`default`) or an installed package is neither; a
 * package of the workspace, which the runner finds through its link in
 * `node_modules`, is a file of the repository. The options of a module are
 * not looked at: they say where it writes.
 */
export function unreadModule(
  modules: unknown,
  reading: Reading
): string | undefined {
  for (const item of Array.isArray(modules) ? modules : [modules]) {
    const module = Array.isArray(item) ? item[0] : item;
    if (typeof module !== "string") {
      continue;
    }
    const paths = namedPaths(module, reading);
    const missed = paths.find(
      ({ path, directory }) => directory || !reading.inputs.has(path)
    );
    if (missed) {
      return missed.path || ".";
    }
    const linked = paths.length === 0 ? linkedModule(module, reading) : [];
    if (linked.length > 0) {
      return linked[0];
    }
  }
  return undefined;
}

/**
 * The files of the repository that the runner takes for the package
 * request `request` (`@repo/reporter`, `tools/reporter`) and that the
 * selection did not read: a package of the workspace is linked into
 * `node_modules`, and its real path is in the repository. Each place node
 * can take the package from counts, from each of `bases`. The file is the
 * one node resolves the request to; a request node does not resolve is
 * named by the directory of its package. Nothing for a path, for a URL and
 * for an installed package.
 */
function linkedModule(request: string, reading: Reading): string[] {
  if (isPath(request) || request.includes(":") || request.startsWith("<")) {
    return [];
  }
  const missed: string[] = [];
  for (const base of reading.bases) {
    for (const place of preloadPlaces(request, base) ?? []) {
      const directory = real(place);
      const inside = relative(reading.root, directory);
      if (
        inside.startsWith("..") ||
        isAbsolute(inside) ||
        inside.split(sep).includes("node_modules")
      ) {
        continue;
      }
      let file = inside.split(sep).join("/") || ".";
      try {
        file = inRoot(
          reading.root,
          createRequire(join(base, "package.json")).resolve(request)
        );
      } catch {
        // Not a module node finds: the package itself.
      }
      if (!reading.inputs.has(file) && !missed.includes(file)) {
        missed.push(file);
      }
    }
  }
  return missed;
}

/** Every string below `value`, at any depth: `visit` returns what ends the walk. */
export function eachString<T>(
  value: unknown,
  visit: (text: string) => T | undefined,
  seen = new Set<unknown>(),
  depth = 0
): T | undefined {
  if (typeof value === "string") {
    return visit(value);
  }
  if (
    typeof value !== "object" ||
    value === null ||
    seen.has(value) ||
    value instanceof RegExp ||
    value instanceof Date
  ) {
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
    const found = eachString(item, visit, seen, depth + 1);
    if (found !== undefined) {
      return found;
    }
  }
  return undefined;
}

/**
 * The modules that `text` imports when it is code (`import "x"`,
 * `import a from "x"`, `require("x")`, `import("x")`): `undefined` for a
 * string that holds no import, and an empty list for one whose import
 * names no module that can be read.
 */
export function codeImports(text: string): string[] | undefined {
  if (!/\b(?:import|require)\s*[("'`{*]|\bfrom\s*["'`]/.test(text)) {
    return undefined;
  }
  return [
    ...text.matchAll(
      /(?:\bfrom|\bimport|\brequire\s*\()\s*\(?\s*(["'`])([^"'`\n]+)\1/g
    )
  ].map((match) => match[2]);
}

/**
 * The module that code in a string of the configuration `config` imports
 * and that is not a module of an installed package, if there is one, with
 * the key the string is below. A runner that puts such code in front of
 * every file (`esbuild.jsxInject`) makes the module an input of every
 * test, and the selection does not read code in strings.
 */
export function importedByStrings(
  config: Record<string, unknown>,
  cwd: string
): { key: string; module: string } | undefined {
  for (const key of Object.keys(config).sort()) {
    const module = eachString(config[key], (text) => {
      const modules = codeImports(text);
      if (!modules) {
        return undefined;
      }
      if (modules.length === 0) {
        return "a module that cannot be read";
      }
      return modules.find(
        (name) =>
          !name.startsWith("node:") && (isPath(name) || !installed(name, cwd))
      );
    });
    if (module !== undefined) {
      return { key, module };
    }
  }
  return undefined;
}

/**
 * Whether the start of the file `path` holds one of `tags` (a comment that
 * names a test environment for the file). A file that cannot be read may.
 */
export function startHolds(path: string, tags: string[]): boolean {
  const start = new Uint8Array(4096);
  try {
    const file = openSync(path, "r");
    try {
      const length = readSync(file, start, 0, start.length, 0);
      const text = new TextDecoder().decode(start.subarray(0, length));
      return tags.some((tag) => text.includes(tag));
    } finally {
      closeSync(file);
    }
  } catch {
    return true;
  }
}

/** Condition names of `exports` that every run and the selection take alike. */
const AGREED_CONDITIONS = new Set(["default", "import", "require", "types"]);

/**
 * Why the conditions a run resolves `exports` and `imports` of packages
 * with can give another file of the repository than the selection read, if
 * they can.
 *
 * The selection resolves with one set (`conditions` of the document). Only
 * a condition that a manifest of the repository names (`conditionNames`)
 * can make a difference, and of those only the ones that are not taken
 * alike everywhere. A selection that followed every condition branch of
 * the repository's packages (`conditions: "all"`) differs from no run. Each of them must be in force in the run exactly when
 * it is in the selection's set: `active` are the conditions of the run,
 * `undefined` when they cannot be told.
 */
export function conditionsDiffer(
  assumptions: Assumptions,
  active: ReadonlySet<string> | undefined
): string | undefined {
  // Every branch was followed: no condition gives a file that was not.
  if (assumptions.conditions === "all") {
    return undefined;
  }
  const read = new Set(assumptions.conditions);
  for (const name of assumptions.conditionNames) {
    if (AGREED_CONDITIONS.has(name)) {
      continue;
    }
    const about = `a package of the repository has the condition \`${name}\` in its \`exports\``;
    if (!active) {
      return `${about}, and the conditions of this run cannot be told`;
    }
    if (active.has(name) !== read.has(name)) {
      return `${about}, which this run resolves ${active.has(name) ? "with" : "without"}, unlike the selection`;
    }
  }
  return undefined;
}
