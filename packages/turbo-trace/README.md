# `@turbo/trace`

Plugins for jest and vitest that run only the test files [`turbo trace`](https://turborepo.dev/docs/reference/trace) selects. A repository adds one line to a runner configuration and writes no other code.

`turbo trace` is experimental, and so is this package.

## Usage

```bash
pnpm add @turbo/trace --save-dev
```

**Jest** (27 to 30): wrap the configuration.

```js
// jest.config.js
const { withTurboTrace } = require("@turbo/trace/jest");

module.exports = withTurboTrace({
  // The configuration you have.
});
```

**Vitest** (0.34 to 5) and vite-plus: add the plugin.

```ts
// vitest.config.ts
import { turboTrace } from "@turbo/trace/vitest";
import { defineConfig } from "vitest/config";

export default defineConfig({
  plugins: [turboTrace()]
});
```

With the plugin in the configuration, [`turbo run`](https://turborepo.dev/docs/reference/trace#jest-and-vitest) hands each jest and vitest task the test files your changes can affect: there is nothing else to set up. `turbo run` also says which run of the runner it selected them for, and the plugin drops a test file only [in that run](#the-run-a-selection-was-made-for).

To wire a selection yourself instead, write it once, in a file named after its content, and name that file in the environment of the test runs:

```bash
turbo trace affected --for-runners > selection.json
export TURBO_TRACE_SELECTION="$PWD/selection-$(git hash-object selection.json).json"
mv selection.json "$TURBO_TRACE_SELECTION"
turbo run test
```

```jsonc
// turbo.json
{
  "tasks": {
    "test": {
      "env": ["TURBO_TRACE_SELECTION"]
    }
  }
}
```

Both parts matter for the cache of `turbo run`:

- [`env`](https://turborepo.dev/docs/reference/configuration#env) makes the value of the variable part of the task's cache key, so a filtered run and a full run do not share a result. Without it, a full run reuses the result of a filtered one.
- The value is a path, and the cache key does not see the content of the file. A selection that is rewritten at the same path would reuse the result of a run that skipped other tests. A name that holds the hash of the content changes whenever the selection does.

Add `selection*.json` to `.gitignore`.

Without `TURBO_TRACE_SELECTION`, both plugins do nothing: the configuration is returned as it is, and nothing is printed.

Use a `turbo` that has `turbo trace affected --for-runners`. It reads a configuration with these plugins as the configuration without them. An older `turbo` cannot read a wrapped jest configuration, and selects every test of its package.

## Which tests run

A plugin drops a test file only when the selection lists it in `unselected` and it is below none of the `runWhole` directories. Everything else runs:

- the selected files;
- files the selection does not know, such as a test file that was added after the selection was written;
- every file, when the selection says `runAll`;
- every file, when `runWhole` holds an empty string: a task of the root package starts tests that `turbo trace` does not map to files (a root script that runs mocha, for example), and the root package's directory holds every file;
- every file, when the selection has no `runWhole` list for the plugin's runner (a document of version 2 or 3 has a list for each runner);
- every file, with one line that says why, when the selection was made for another run than the one the plugin is in (see below);
- every file, with one warning line, when the selection cannot be read, is not a document of version 1, 2 or 3, or belongs to another checkout.

The paths of the selection are relative to the repository root. The plugins take the outermost directory around the working directory that holds a file of the selection as that root.

Each call with a selection prints one line, `turbo trace: running 12 of 160 test files`, to stderr. With `TURBO_TRACE_REPORT=<file>`, it also appends one line of JSON to that file:

```json
{ "runner": "jest", "root": "packages/app", "ran": 12, "total": 160 }
```

`root` is the directory the runner works in, relative to the repository root (`.` is the root itself). `total` counts the test files the runner found and `ran` those that are left. Vitest before 3.1 counts the files of the selection below `root` instead.

## The run a selection was made for

`turbo trace` selects the tests of a package for one run of its runner: the runner, started in the package's directory, with the configuration file it finds there, and nothing else. A selection that `turbo run` writes for a task (version 3) names that run in `assumptions`:

```json
{
  "version": 3,
  "runAll": false,
  "runWhole": { "jest": [] },
  "files": ["packages/app/test/total.test.js"],
  "unselected": ["packages/app/test/greet.test.js"],
  "total": 2,
  "assumptions": {
    "jest": {
      "cwd": "packages/app",
      "config": "packages/app/jest.config.js",
      "preloads": [],
      "inputs": ["packages/app/jest.config.js", "packages/app/test/setup.js"],
      "directories": ["packages/app"],
      "conditions": "all",
      "conditionNames": [],
      "mainFields": ["browser", "module", "jsnext:main", "jsnext", "main"],
      "changed": ["packages/app/src/total.js"]
    }
  }
}
```

A script can start another run without saying so in a way anybody could read from its text: `jest -c other.config.js`, `jest --setupFilesAfterEnv ./setup.js`, a wrapper that sets `NODE_OPTIONS=--require ./instrument.js`, `turbo run test -- --config other.js`. So the plugin looks at the run itself, inside the runner, once the runner has resolved its configuration. It asks the runner to resolve the configuration file of the document alone, and compares:

- the working directory with `cwd`;
- every value of the resolved configuration that can change what a test file loads with the value the file alone gives: the configuration file itself, root directories, setup files, global setup and teardown, the test environment, transforms, aliases and other resolution settings, and any value the plugin does not know. The patterns that say which files are tests are compared too (`testMatch`, `testRegex`, `testPathIgnorePatterns`, `include`). Reporters, coverage, workers, timeouts, and what only leaves test files out (a path on the command line, a shard, vitest's `exclude`) are not;
- every string of the resolved configuration that is a file or a directory of the repository, outside `node_modules`, with `inputs` and `directories`: what `turbo trace` read from the configuration file without running it (the configuration file, setup files, the test environment, transforms, snapshot serializers, the roots, the directories that aliases lead into). A file must be in `inputs` and a directory in `directories`. So a path that only running the configuration gives (setup files listed from a directory, named by an environment variable, merged in from a base) keeps every test file. Jest's `modulePaths` in the repository, `moduleDirectories` other than `node_modules`, and a `NODE_PATH` with a directory of the repository always do: `turbo trace` does not resolve imports through them. A reporter or results processor that is a file of the repository runs in the runner and can fail the run for a result, so it must be in `inputs` like any file: it is when the configuration names it by a path `turbo trace` reads, or when a binary of a workspace package that starts the runner names it (see below). A reporter that is named as a package of your workspace (`@repo/reporter`) is such a file: the runner finds it through its link in `node_modules`. For vitest, vite's own resolved configuration is looked at the same way, and a string there that holds code with an import (`esbuild.jsxInject`) must import installed packages only. Not looked at: where the run is (`rootDir`, `root`), the patterns of test files, what the runner itself writes, the options of a reporter, what vite builds and serves outside a test run, and the two cases below (the options of a transformer the selection read, the directory of the run in `testEnvironmentOptions`);
- the conditions of `exports` and `imports`: nothing, when the document says `"conditions": "all"`, as the documents of `turbo run` do. `turbo trace` then follows the file behind every condition branch of the `exports` and `imports` of your workspace's packages, so a run takes no file of the repository that the selection did not follow, whatever its conditions are (`browser` under jsdom, `customExportConditions`, vite's `resolve.conditions`). The conditions of installed packages do not matter: their files change with the lockfile. A document that lists `conditions` instead is compared: when a condition of `conditionNames`, other than `default`, `import`, `require` and `types`, is in force in the run and not in `conditions`, or the other way round, every test file is kept;
- the fields by which a package without `exports` is entered: `turbo trace` follows the file behind each field of `mainFields` (`main`, which node, jest and vitest go by, and `browser`, `module`, `jsnext:main` and `jsnext`, which a vite configuration can put in front of it, as vitest 4.1 does with `module` for the files it compiles itself), and what a `browser` object puts in the place of a file, for the packages of your workspace and for a directory inside one that has a `package.json` of its own (`@repo/math/fast`). When vite's `resolve.mainFields`, `ssr.resolve.mainFields` or the list of one of its environments names another field (`source`, `svelte`), every test file is kept. A document without `mainFields` went by `main` alone;
- ts-jest: it reports the type errors of every file it compiles, and those depend on every file your `tsconfig.json` includes, which `turbo trace` does not follow. Every test file is kept unless ts-jest only transpiles (`diagnostics: false`, `isolatedModules: true`, or `isolatedModules` in the tsconfig with ts-jest 29.1 and later). Check types in a task of its own;
- the options of `node` (`process.execArgv`, `NODE_OPTIONS`): a preloaded module (`--require`, `--import`) must be a file in `preloads` (a file of the repository that `turbo trace` takes as an input of every test), or of an installed package that you vouch for (see below). Any other option must be one of a short list that loads nothing (`--max-old-space-size`, `--experimental-vm-modules`, `--no-warnings`, `--inspect`); a loader (`--loader`) and `--conditions` are not on it;
- coverage: when it is measured and a threshold is set (`coverageThreshold`; `coverage.thresholds` of vitest), every test file is kept, because fewer test files cover less code.

When anything differs, or cannot be compared, the plugin keeps every test file and prints one line:

```txt
turbo trace: jest resolved another `setupFilesAfterEnv` than packages/app/jest.config.js alone gives: running every test
```

Where the runner does not show a plugin its resolved configuration, every test file is kept for such a document:

| Runner               | Version 3 documents                                                                                                |
| -------------------- | ------------------------------------------------------------------------------------------------------------------ |
| jest 30              | Applied.                                                                                                           |
| jest 27 to 29        | Applied when jest's own binary started the run and the configuration has no `projects`. Otherwise every test runs. |
| vitest 3.1 and later | Applied.                                                                                                           |
| vitest before 3.1    | Every test runs.                                                                                                   |

Jest before 30 does not show a plugin its global configuration (coverage, thresholds, reporters). The plugin then reads the configuration file and the words of jest's command line, which are the whole run only when the process is `bin/jest.js` of the installed `jest`. A program that starts jest itself (`require("jest").run([...])`) can add options that nobody sees, so every test file is kept there.

A selection you write yourself with `turbo trace affected --for-runners` (version 2) names no run. The plugins apply it as it is: which runs read it is yours to decide. Nothing checks there what `turbo trace` read of the configuration.

### Preloaded packages

A module of an installed package that is preloaded into the runner (`NODE_OPTIONS="--import some-agent/register"`) keeps every test file: the package can read any file of your repository, and nothing says which. When you know that it reads nothing a test depends on, vouch for it:

```js
module.exports = withTurboTrace(config, { preloads: ["some-agent"] });
```

```ts
export default defineConfig({
  plugins: [turboTrace({ preloads: ["some-agent"] })]
});
```

The plugin goes by what the preloaded module resolves to, however it is named: `some-agent/register`, or the absolute path that a wrapper of another package resolved it to. The file's real path, after links, must be inside `node_modules/some-agent`, in any layout (also a directory of pnpm's store).

A package you vouch for is still refused when the lockfile does not show it as installed from a registry. The lockfile is where every way to redirect a package ends up: a `file:`, `link:` or `workspace:` dependency, `overrides` and `resolutions`, the `overrides` of `pnpm-workspace.yaml`, a hook of `.pnpmfile.cjs`. A package manager can copy a directory of your repository into `node_modules` in each of these ways. The plugin reads `pnpm-lock.yaml`, `package-lock.json` or `yarn.lock` next to the outermost `node_modules` directory of the package, or above it. Without one of them, no package is accepted. A `pnpm-lock.yaml` can hold two YAML documents (pnpm 12 writes it so): when it starts with a line `---`, the first is the lockfile of pnpm's own tooling (the package manager of `packageManager`, the `configDependencies`) and the second, after the next `---`, is the lockfile of your workspace. The package is looked up in the workspace's document; an entry of its name in the other one that is no registry entry refuses it too.

The same is asked of every package that the package depends on, at any depth. The preloaded module runs their code, and an override can put a directory of your repository in the place of one of them (`overrides: { "buffer-from": "link:./vendor/buffer-from" }`) while the entry of the package you vouch for stays a registry one. The plugin follows the dependencies in the lockfile: the `dependencies` and `optionalDependencies` of an entry of pnpm (of `snapshots`, or of `packages` before lockfile version 9) and of yarn, and for npm the entry node finds for each name of `dependencies`, `optionalDependencies` and `peerDependencies` from the package's directory. The package is refused when one of them is a `link:`, `file:`, `workspace:` or `portal:` entry, is patched (as below), is asked for from a git repository or by the URL of an archive, has no entry in the lockfile, or when there are more than 20,000 of them.

A package that is patched is refused as well, with any package manager. A patch is a file of your repository, the code that runs is the registry's with the patch applied, and the entry of the package in the lockfile stays a registry one. The plugin takes a package as patched when:

- pnpm lists it in `patchedDependencies`, in any place pnpm reads that from (the lockfile, `pnpm-workspace.yaml`, `pnpm` in the root `package.json`), with a version, a range or the name alone; or its directory in pnpm's store, or a key of the lockfile, carries a `patch_hash`;
- yarn resolved it with the `patch:` protocol (it is then no registry entry of `yarn.lock`);
- a file `patches/<name>+<version>.patch` of [`patch-package`](https://github.com/ds300/patch-package) exists (`@scope+name+<version>.patch`, `<parent>++<name>+<version>.patch`), in the directory of the lockfile, in the package of the run, or in a directory between them. A patch directory of another name (`--patch-dir`) is not found: do not vouch for a package that you patch that way.

### What the options of a transformer and of a test environment name

Two kinds of strings in a resolved jest configuration are directories that no module is loaded through, and they are not looked at:

- **The options of a transformer that the selection read.** A configuration built through a framework's factory can hand a transformer of your repository the framework's options (`transform: { "^.+\\.(t|j)sx?$": ["<rootDir>/tools/jest-transformer.js", { pagesDir: "/repo/apps/web/pages", ... }] }`). The options are values handed to the transformer's code, and jest loads nothing through them, but that code can read the files of a directory they name, and nothing in the code says so. The rule, when the transformer module itself is a file of the repository in `inputs`: a directory that only its options name is accepted when

  - it is inside the package of the task (`cwd`), and
  - no file at or below it differs from the base of your changes, and no changed path holds it. The document lists the changed files of the task's own package in `changed`, deleted and new files too. Whatever the transformer reads in that directory is then what it read before your change.

  When a file at or below the directory changed, every test file is kept, and the line names the directory:

  ```txt
  turbo trace: the options of the transformer apps/web/tools/jest-transformer.js name the directory apps/web/pages, and apps/web/pages/index.js below it changed: running every test
  ```

  So an application whose transformer is told its own `pages` directory is narrowed for a change outside that directory, and runs every test for a change of a page. A directory outside the package (another package, the root of the repository) is not accepted this way: it must be in `directories`, like any directory of the resolved configuration, or every test file is kept. The line then ends with what you can do:

  ```txt
  turbo trace: `transform` names packages/ui/src, which the selection did not read from the configuration (the `transformers` option of the plugin can vouch for the transformer apps/web/test/transformer.cjs): running every test
  ```

A directory is taken as the transformer can take it: an absolute path, or a relative one from the project's root directory or from the directory the run is in, also a single word (`macros`), which elsewhere in a configuration is read as the name of a mode and not as a directory. A relative path that is not there any more counts when a file at or below it is among your changes: it was deleted.

Jest replaces `<rootDir>` in the keys it knows to hold paths, and hands every other string through as it is written: the options of a transformer, `testEnvironmentOptions`, `globals`. The code that gets such a string replaces the word itself, as ts-jest does for `tsconfig`. So the plugin reads `<rootDir>/macros`, in any string of the resolved configuration, as the directory `macros` of the project's root directory (and of the directory the run is in), and a file named that way must be in `inputs` like any other. Another word in brackets or braces at the start of a path (`<projectRoot>/macros`, `{workspaceRoot}/macros`, `${root}/macros`) is read as each directory it could stand for: those two, the package of the task and the root of the repository.

A git submodule is a changed path whatever it holds. Git lists the changed files of your repository, and a file inside a submodule is none of them: the submodule can be at another commit, or hold a file that is not committed, without one changed file. So `changed` always lists each submodule of the package by its own path, and the plugin keeps every test file when the options name a directory inside a submodule, or one that holds a submodule. A package that is itself inside a submodule gets a document without `changed`.

A file that the options name (a plugin, a schema) must be in `inputs`. Nothing else is accepted by the list of changes: a setup file, a resolver or a test environment is code, and must be listed.

The limit of the rule: a directory that is in `directories` is accepted as it is everywhere in the configuration, with or without a change below it. The configuration names such a directory elsewhere (the root directory, a root, the target of an alias), so the transformer has it from the configuration jest hands it, whatever its options say. A transformer that reads the files of such a directory by a computed path is bounded as `turbo trace` bounds any computed read: by the package of the file that makes it, and a changed file there that no file loads keeps the tests of that package only when it is a data file or is named like a tool's configuration. A transformer that is not in `inputs`, and an installed one other than the transformer of `next/jest`, have every string of their options looked at. A document without `changed` accepts no directory: `turbo run` leaves the list out when the package is inside a git submodule, or when it cannot list the submodules. A transformer you vouch for (below) has none of its options looked at.

- **The directory of the run in `testEnvironmentOptions`.** A string there that is the project's `rootDir`, the working directory or the root of the repository names no file by itself, and tells the environment nothing its code does not have without it. Programs that report on test runs put the root of the repository there. Any other directory and any file in these options still keeps every test file.

### A transformer you vouch for

The rule above is made for a transformer that can do anything with its options. A common transformer does much less. A configuration built with `next/jest` computes options for the framework's transformer from your `tsconfig.json`: the targets of `paths` (directories of other packages of your workspace), the base URL, the directories of pages and of the app. An application that wraps that transformer in a file of its own hands them on:

```js
// apps/web/test/transformer.cjs
const inner = require("next/dist/build/swc/jest-transformer");
module.exports = {
  createTransformer: (options) => inner.createTransformer(options)
};
```

The framework's transformer rewrites aliased imports by these options and reads no file of the directories they name; the imports themselves are followed by `turbo trace`. But the plugin sees a file of your repository with options that name directories of other packages, and keeps every test file, for every change. When you know what your transformer does with its options, vouch for it:

```js
module.exports = withTurboTrace(config, {
  transformers: ["<rootDir>/test/transformer.cjs"]
});
```

Each entry is the path of a transformer file: from the root directory of the jest project, with or without `<rootDir>`, or absolute. It is compared with the transformer that jest resolved by its real path, after links. For a transformer that is named here and is in `inputs` of the document, no string of its options is looked at, for no change: neither directories nor files, inside your package or outside.

What you vouch for, exactly: **the transformer, and the code it hands its options to, read no file that only the options name.** Not the files of a directory in the options (a transformer that inlines every `.graphql` file of `schemaDir` does), and not a file in the options (a plugin, a schema, a configuration file whose path is an option). A module that a transformed file imports through an alias of the options is not read "by the options": `turbo trace` follows that import from the file. If your transformer does read such a file, do not name it here; a change of that file would then run no test for it.

What vouching does not change:

- The transformer file must be in `inputs`: `turbo trace` read it from `transform` of the configuration, so a change of the file, or of a file of your repository that it imports, runs every test of the task. A file you name that `turbo trace` did not read as a transformer (its path is computed in a way the reading does not follow) vouches for nothing: its options are looked at, and the file itself keeps every test file.
- An entry that is not the transformer jest resolved (another file, a file that is not there, a directory, the name of a package) vouches for nothing.
- Only the options of that `transform` entry are left out. The same directory in another key (`modulePaths`, `roots`, `moduleNameMapper`) is looked at as before, and the resolved configuration, with the options, must still be what the configuration file alone gives.
- The option is one of `withTurboTrace`. Vitest has no such case: a vite plugin is a function in the configuration, and the resolved configuration shows no options of it as strings.

### A binary of your workspace that starts the runner

A script can start the runner through a binary of a workspace package (`"test": "my-jest"`). `turbo trace` reads the binary's source: a change to it, to a file of its package that it imports, or to a file of its package that it names by a path from its own location (`path.join(__dirname, "..", "reporter.js")`, `require.resolve("./pre.js")`, `` `${__dirname}/pre.js` ``) selects every test the script starts. The document lists these files in `inputs`, so a reporter that the binary adds to every run (`--reporters=<file of its package>`) is accounted for. A path that the binary computes in another way (from a variable, a file outside its package) is not read, and the plugin keeps every test file.

## Jest

- `withTurboTrace` takes an object, a function or a promise, and returns the same kind. For an object it returns a plain object at once, so other configurations can spread it: `{ ...require("../../jest.config.js"), rootDir: __dirname }`. The environment is read when the configuration is evaluated, which happens in each jest process.
- It sets [`testSequencer`](https://jestjs.io/docs/configuration#testsequencer-string) to a sequencer that drops the test files of the selection and then sorts as your sequencer does, or as jest's. It also sets `forceExit`: with few test files left, jest runs them in its own process, and a test that leaves a handle open then keeps jest alive. Both are set only while a selection is active.
- Jest reads `testSequencer` from the configuration it is started with. Wrap the configuration that has `projects`, not only its entries. A `--testSequencer` on the command line replaces the plugin: every test runs.
- Its second argument is an object of two optional lists: `preloads`, the installed packages you vouch for as preloaded modules ([Preloaded packages](#preloaded-packages)), and `transformers`, the transformer files of your repository whose options you vouch for ([A transformer you vouch for](#a-transformer-you-vouch-for)).
- A `filter` of your configuration stays: jest applies it first.
- `require("@turbo/trace/jest/filter")` is jest's `filter` for a selection you wrote yourself, for a package whose configuration you cannot edit: `jest --filter="$(node -p "require.resolve('@turbo/trace/jest/filter')")" --passWithNoTests`. A filter sees paths only, so it applies no selection that was made for one run (version 3).
- `--shard` splits the files jest found, as without the plugin, and the plugin drops files in the shard: a test file runs in the shard it always ran in. `--testPathPattern`, paths and `--findRelatedTests` narrow what jest finds before the plugin drops files, and `--listTests` lists the files that are left.
- A run fails for having no test file exactly when it does without the plugin. The plugin does not set `passWithNoTests`. When jest finds no test file by itself (`jest no-such-directory`, an empty shard), the run ends as jest ends it: with exit code 1, or 0 with your `passWithNoTests`. When jest found test files and the plugin drops every one, jest runs one test file of the plugin in their place, which passes:

  ```txt
  PASS ../../node_modules/@turbo/trace/dist/jest/placeholder.js
    ✓ no test file of this run is affected by the change
  ```

  The file is in the plugin's own directory. Jest does not look for it: the plugin hands it to jest in the place of the files it dropped, so `roots`, `testMatch` and `testPathIgnorePatterns` do not decide about it, and `--listTests` does not list it. It runs as a test file of your project, so the test environment and the setup files run, and reporters list it. Its one test makes one assertion with jest's own `expect`, and then takes back what a hook asked of it, so a setup file with `expect.hasAssertions()` or `expect.assertions(n)` in a `beforeEach` does not fail it.

  What can still fail it is code of your project that runs for every test file and does not expect a file outside the project: a test environment or a setup file that reads something next to the test file or refuses a path outside `rootDir`, a `snapshotResolver` that throws for such a path, a hook that fails a test for its name. No version of jest lets a plugin pass a run without a test file: `passWithNoTests` is part of a configuration that is fixed before the plugin sees the run (jest 30 hands the sequencer that configuration frozen), and set from the start it would also pass the run that finds no test file by itself. If the file fails in your project, take `withTurboTrace` out of that package's configuration: its task then runs every test. A project with a `runner` of its own keeps every test file: such a runner may not take the file.

- A watching jest (`--watch`, `--watchAll`) drops files in its first run only. When it runs again for a changed file, in the same process, the file can be one the selection dropped: every test file of that run is kept, and one line says so. The same holds for a program that runs jest twice in one process.
- With coverage and a `coverageThreshold`, no test file is dropped. Jest 30 shows the plugin both. Before that the plugin reads the configuration file and jest's command line (`--coverage`, `--coverageThreshold`). A selection you wrote yourself (version 2) is checked the same way. Coverage without a threshold covers only the tests that ran.

## Vitest

- On vitest 3.1 and later, the plugin takes the dropped files out of what each project collects, after your patterns and the filters of the command, and sets `passWithNoTests` only when it dropped a file and vitest had collected enough files to pass by itself: at least one, and at least as many as the shards of `--shard`. A run that finds no test file by itself, or has more shards than files, fails as it does without the plugin. `--shard` and `related` work on the files that are left.
- Before 3.1, it adds the dropped files to [`test.exclude`](https://vitest.dev/config/#exclude), after your excludes or vitest's defaults, and sets `passWithNoTests` before anything is collected: there a run that finds no test file passes.
- It applies to the configuration it is in. With `projects` or a workspace file, add it to each project's configuration, or to a configuration they extend.
- Vitest reads `passWithNoTests` from the root configuration only. When the plugin is only in the projects and the selection drops every test file, vitest 3.1 and later still exit with code 0: the plugin sets the option for the run. Before 3.1 (a workspace file), pass `--passWithNoTests`.
- A package of your workspace without `exports` is entered through a field of its manifest, and vite decides which (`resolve.mainFields`). `turbo trace` follows `main`, `browser`, `module`, `jsnext:main` and `jsnext`, also for a directory inside the package that has a manifest of its own. A list of vite with another field keeps every test file.
- A vitest that watches the files (`watch` of the resolved configuration on vitest 3.1 and later, `test.watch: true` in the configuration before) drops nothing: it runs again for a changed file, and the file can be one the selection dropped.
- It does nothing outside vitest: a `vite.config.ts` that `vite build` or a linter also loads is not changed.
- Typechecking (`typecheck.include`) is not filtered.
- With coverage and `coverage.thresholds` (any of them, also `perFile`, `autoUpdate` and `100`), no test file is dropped on vitest 3.1 and later. Coverage without a threshold covers only the tests that ran.

## Planning shards

With a selection, most packages of a large repository have no test to run. The plugins make such a run cheap, but not free: an empty jest or vitest run took 0.5 to 0.9 seconds where we measured it (jest 27 to 30, vitest 1 to 5), and the job around it installs the package first. A CI that splits its test packages into jobs can leave those packages out before it plans the jobs.

`turbo-trace-has-work` reads directories, relative to the repository root, from its arguments or from the lines of stdin, and prints the ones in which a test file would run:

```bash
export TURBO_TRACE_SELECTION="$PWD/selection-$(git hash-object selection.json).json"
turbo ls --output=json | jq -r '.packages.items[].path' \
  | pnpm exec turbo-trace-has-work > packages-with-tests-to-run.txt
```

The same answer is a function, `hasWork(directory)`:

```js
const { hasWork } = require("@turbo/trace");

const planned = packages.filter((dir) => hasWork(dir));
```

It answers `false` only when the selection knows test files below the directory and drops every one of them. It answers `true`:

- without `TURBO_TRACE_SELECTION`, and, with one warning, when the selection cannot be used: the command then prints every directory, and it always exits with code 0;
- when the selection says `runAll`;
- when a file of `files` is below the directory;
- when a `runWhole` directory holds the directory or is below it;
- when the selection knows no test file below the directory. The selection does not tell a package without tests from a package whose tests it does not list, and the plugins run tests it does not list.

The answer is about test files, and only about those the selection lists. Before you drop a package from a shard, check that all of this holds:

- The package's test task only starts jest or vitest with the plugin. A script that also lints or typechecks (`tsc && jest`), and a task that other tasks depend on, still have work when no test file runs.
- The task's runner has the plugin. Tasks of other runners stay scheduled.
- The plan is made on the commit the selection was written for. A test file that is added later is in neither list of the selection: the plugins run it, but `hasWork` does not see it next to known files that are all dropped.

## Where to declare it

Declare `@turbo/trace` in the `package.json` of each package whose configuration imports it. Declared only at the repository root, it works with a hoisting package manager, but tools that check for unlisted dependencies will report it.
