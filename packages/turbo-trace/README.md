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
      "conditions": ["node", "import", "require", "default"],
      "conditionNames": ["default", "import", "require"]
    }
  }
}
```

A script can start another run without saying so in a way anybody could read from its text: `jest -c other.config.js`, `jest --setupFilesAfterEnv ./setup.js`, a wrapper that sets `NODE_OPTIONS=--require ./instrument.js`, `turbo run test -- --config other.js`. So the plugin looks at the run itself, inside the runner, once the runner has resolved its configuration. It asks the runner to resolve the configuration file of the document alone, and compares:

- the working directory with `cwd`;
- every value of the resolved configuration that can change what a test file loads with the value the file alone gives: the configuration file itself, root directories, setup files, global setup and teardown, the test environment, transforms, aliases and other resolution settings, and any value the plugin does not know. The patterns that say which files are tests are compared too (`testMatch`, `testRegex`, `testPathIgnorePatterns`, `include`). Reporters, coverage, workers, timeouts, and what only leaves test files out (a path on the command line, a shard, vitest's `exclude`) are not;
- every string of the resolved configuration that is a file or a directory of the repository, outside `node_modules`, with `inputs` and `directories`: what `turbo trace` read from the configuration file without running it (the configuration file, setup files, the test environment, transforms, snapshot serializers, the roots, the directories that aliases lead into). A file must be in `inputs` and a directory in `directories`. So a path that only running the configuration gives (setup files listed from a directory, named by an environment variable, merged in from a base) keeps every test file. Jest's `modulePaths` in the repository, `moduleDirectories` other than `node_modules`, and a `NODE_PATH` with a directory of the repository always do: `turbo trace` does not resolve imports through them. A reporter or results processor that is a file of the repository does too: it runs in the runner and can fail the run for a result. For vitest, vite's own resolved configuration is looked at the same way, and a string there that holds code with an import (`esbuild.jsxInject`) must import installed packages only. Not looked at: where the run is (`rootDir`, `root`), the patterns of test files, what the runner itself writes, the options of a reporter, and what vite builds and serves outside a test run;
- the conditions of `exports` and `imports`: `turbo trace` resolves with `conditions`, and `conditionNames` are the conditions that the manifests of your workspace's packages name. When one of them, other than `default`, `import`, `require` and `types`, is in force in the run and not in `conditions`, or the other way round, every test file is kept: jest's `testEnvironmentOptions.customExportConditions`, `browser` under jsdom while a package of yours has a `browser` entry, a test environment whose conditions the plugin cannot tell, a `@jest-environment` comment in a test file. For vitest the conditions are vite's for the project's `environment`: `module`, `development` and `node` for tests that run in node, `module`, `development` and `browser` for jsdom and happy-dom, with your `resolve.conditions`; another environment, `environmentMatchGlobs` or a `@vitest-environment` comment keeps every test file when a manifest names a condition that matters. Jest 27 does not read `exports` at all, and nothing is checked there;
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

A package you vouch for is still refused when the lockfile does not show it as installed from a registry. The lockfile is where every way to redirect a package ends up: a `file:`, `link:` or `workspace:` dependency, `overrides` and `resolutions`, the `overrides` of `pnpm-workspace.yaml`, a hook of `.pnpmfile.cjs`. A package manager can copy a directory of your repository into `node_modules` in each of these ways. The plugin reads `pnpm-lock.yaml`, `package-lock.json` or `yarn.lock` next to the outermost `node_modules` directory of the package, or above it. Without one of them, no package is accepted.

## Jest

- `withTurboTrace` takes an object, a function or a promise, and returns the same kind. For an object it returns a plain object at once, so other configurations can spread it: `{ ...require("../../jest.config.js"), rootDir: __dirname }`. The environment is read when the configuration is evaluated, which happens in each jest process.
- It sets [`testSequencer`](https://jestjs.io/docs/configuration#testsequencer-string) to a sequencer that drops the test files of the selection and then sorts as your sequencer does, or as jest's. It also sets `forceExit`: with few test files left, jest runs them in its own process, and a test that leaves a handle open then keeps jest alive. Both are set only while a selection is active.
- Jest reads `testSequencer` from the configuration it is started with. Wrap the configuration that has `projects`, not only its entries. A `--testSequencer` on the command line replaces the plugin: every test runs.
- A `filter` of your configuration stays: jest applies it first.
- `require("@turbo/trace/jest/filter")` is jest's `filter` for a selection you wrote yourself, for a package whose configuration you cannot edit: `jest --filter="$(node -p "require.resolve('@turbo/trace/jest/filter')")" --passWithNoTests`. A filter sees paths only, so it applies no selection that was made for one run (version 3).
- `--shard` splits the files jest found, as without the plugin, and the plugin drops files in the shard: a test file runs in the shard it always ran in. `--testPathPattern`, paths and `--findRelatedTests` narrow what jest finds before the plugin drops files, and `--listTests` lists the files that are left.
- A run fails for having no test file exactly when it does without the plugin. The plugin does not set `passWithNoTests`. When jest finds no test file by itself (`jest no-such-directory`, an empty shard), the run ends as jest ends it: with exit code 1, or 0 with your `passWithNoTests`. When jest found test files and the plugin drops every one, jest runs one test file of the plugin in their place, which passes:

  ```txt
  PASS ../../node_modules/@turbo/trace/dist/jest/placeholder.js
    ✓ no test file of this run is affected by the change
  ```

  It runs as a test file of your project, so the test environment and the setup files run, and reporters list it. A project with a `runner` of its own keeps every test file: such a runner may not take the file.

- With coverage and a `coverageThreshold`, no test file is dropped. Jest 30 shows the plugin both. Before that the plugin reads the configuration file and jest's command line (`--coverage`, `--coverageThreshold`). A selection you wrote yourself (version 2) is checked the same way. Coverage without a threshold covers only the tests that ran.

## Vitest

- On vitest 3.1 and later, the plugin takes the dropped files out of what each project collects, after your patterns and the filters of the command, and sets `passWithNoTests` only when it dropped a file and vitest had collected enough files to pass by itself: at least one, and at least as many as the shards of `--shard`. A run that finds no test file by itself, or has more shards than files, fails as it does without the plugin. `--shard` and `related` work on the files that are left.
- Before 3.1, it adds the dropped files to [`test.exclude`](https://vitest.dev/config/#exclude), after your excludes or vitest's defaults, and sets `passWithNoTests` before anything is collected: there a run that finds no test file passes.
- It applies to the configuration it is in. With `projects` or a workspace file, add it to each project's configuration, or to a configuration they extend.
- Vitest reads `passWithNoTests` from the root configuration only. When the plugin is only in the projects and the selection drops every test file, vitest 3.1 and later still exit with code 0: the plugin sets the option for the run. Before 3.1 (a workspace file), pass `--passWithNoTests`.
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
