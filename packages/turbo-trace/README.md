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

`root` is the directory the runner works in, relative to the repository root (`.` is the root itself). For jest, `total` counts the files jest found and `ran` those that are left. For vitest, both count the files of the selection below `root`.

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
      "preloads": []
    }
  }
}
```

A script can start another run without saying so in a way anybody could read from its text: `jest -c other.config.js`, `jest --setupFilesAfterEnv ./setup.js`, a wrapper that sets `NODE_OPTIONS=--require ./instrument.js`, `turbo run test -- --config other.js`. So the plugin looks at the run itself, inside the runner, once the runner has resolved its configuration. It asks the runner to resolve the configuration file of the document alone, and compares:

- the working directory with `cwd`;
- every value of the resolved configuration that can change what a test file loads with the value the file alone gives: the configuration file itself, root directories, setup files, global setup and teardown, the test environment, transforms, aliases and other resolution settings, and any value the plugin does not know. The patterns that say which files are tests are compared too (`testMatch`, `testRegex`, `testPathIgnorePatterns`, `include`). Reporters, coverage, workers, timeouts, and what only leaves test files out (a path on the command line, a shard, vitest's `exclude`) are not;
- the options of `node` (`process.execArgv`, `NODE_OPTIONS`): a preloaded module (`--require`, `--import`, `--loader`) must be of an installed package (its real path, after links, is inside a `node_modules` directory, so it changes only with the lockfile or a manifest, which the selection follows) or be in `preloads`, and any other option must be one of a short list that loads nothing (`--max-old-space-size`, `--experimental-vm-modules`, `--no-warnings`, ...).

When anything differs, or cannot be compared, the plugin keeps every test file and prints one line:

```txt
turbo trace: jest resolved another `setupFilesAfterEnv` than packages/app/jest.config.js alone gives: running every test
```

Where the runner does not show a plugin its resolved configuration, every test file is kept for such a document:

| Runner               | Version 3 documents                               |
| -------------------- | ------------------------------------------------- |
| jest 30              | Applied.                                          |
| jest 27 to 29        | Applied, unless the configuration has `projects`. |
| vitest 3.1 and later | Applied.                                          |
| vitest before 3.1    | Every test runs.                                  |

A selection you write yourself with `turbo trace affected --for-runners` (version 2) names no run. The plugins apply it as it is: which runs read it is yours to decide.

## Jest

- `withTurboTrace` takes an object, a function or a promise, and returns the same kind. For an object it returns a plain object at once, so other configurations can spread it: `{ ...require("../../jest.config.js"), rootDir: __dirname }`. The environment is read when the configuration is evaluated, which happens in each jest process.
- It sets [`testSequencer`](https://jestjs.io/docs/configuration#testsequencer-string) to a sequencer that drops the test files of the selection and then sorts as your sequencer does, or as jest's. It also sets `passWithNoTests` and `forceExit`: with few test files left, jest runs them in its own process, and a test that leaves a handle open then keeps jest alive. All three are set only while a selection is active.
- Jest reads `testSequencer` from the configuration it is started with. Wrap the configuration that has `projects`, not only its entries. A `--testSequencer` on the command line replaces the plugin: every test runs.
- A `filter` of your configuration stays: jest applies it first.
- `require("@turbo/trace/jest/filter")` is jest's `filter` for a selection you wrote yourself, for a package whose configuration you cannot edit: `jest --filter="$(node -p "require.resolve('@turbo/trace/jest/filter')")" --passWithNoTests`. A filter sees paths only, so it applies no selection that was made for one run (version 3).
- `--shard` splits the files that are left. `--testPathPattern`, paths and `--findRelatedTests` narrow what jest finds before the plugin drops files, and `--listTests` lists the files that are left.
- A coverage threshold counts only the tests that ran, so it can fail in a filtered run. Check coverage in full runs.

## Vitest

- The plugin adds the dropped files of the project to [`test.exclude`](https://vitest.dev/config/#exclude), after your excludes or vitest's defaults, and sets `passWithNoTests`. For a selection of `turbo run` it does so in `configureVitest`, after it compared the run. `--shard`, file filters, `related` and watch mode work on the files that are left.
- It applies to the configuration it is in. With `projects` or a workspace file, add it to each project's configuration, or to a configuration they extend.
- Vitest reads `passWithNoTests` from the root configuration only. When the plugin is only in the projects and the selection drops every test file, vitest 3.1 and later still exit with code 0: the plugin sets the option for the run. Before 3.1 (a workspace file), pass `--passWithNoTests`.
- It does nothing outside vitest: a `vite.config.ts` that `vite build` or a linter also loads is not changed.
- Typechecking (`typecheck.include`) is not filtered. A coverage threshold can fail in a filtered run, as with jest.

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
