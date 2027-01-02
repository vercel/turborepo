import assert from "node:assert/strict";
import * as cp from "node:child_process";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import test from "node:test";

import { createTurboDaemonArgs } from "./turbo-daemon-command";
import { resolveTurboPath } from "./turbo-discovery";
import {
  createTurboRunTerminalOptions,
  sanitizeTurboRunTaskName
} from "./turbo-run-terminal-options";

const validTaskNames = [
  "build",
  "build:prod",
  "lint-staged",
  "test.unit",
  "web#build",
  "@acme/web#build",
  "//#build"
];

const invalidTaskNames = [
  "",
  "-build",
  "--help",
  " build",
  "build ",
  "foo bar",
  "foo; touch /tmp/pwned",
  "foo && touch /tmp/pwned",
  "foo | sh",
  "foo $(touch /tmp/pwned)",
  "foo`touch /tmp/pwned`",
  "foo\n touch /tmp/pwned",
  "foo' && touch /tmp/pwned && '",
  "foo & calc",
  "foo ^& calc"
];

const metacharacterPaths = [
  "/tmp/$(touch /tmp/pwned)/turbo",
  "/tmp/`touch /tmp/pwned`/turbo",
  "/tmp/a; touch /tmp/pwned/turbo",
  "/tmp/a | sh/turbo",
  "/tmp/a && calc/turbo"
];

test("accepts valid task names and emits transient terminal options with exact argv", () => {
  for (const taskName of validTaskNames) {
    assert.equal(sanitizeTurboRunTaskName(taskName), taskName);

    const options = createTurboRunTerminalOptions(
      "/Applications/Turbo CLI/bin/turbo",
      taskName
    );

    assert.deepEqual(options, {
      name: taskName,
      shellPath: "/Applications/Turbo CLI/bin/turbo",
      shellArgs: ["run", taskName],
      isTransient: true
    });
  }
});

test("rejects invalid, flag-like, whitespace, and shell-metacharacter task names", () => {
  for (const taskName of invalidTaskNames) {
    assert.equal(
      sanitizeTurboRunTaskName(taskName),
      undefined,
      `expected ${JSON.stringify(taskName)} to be rejected`
    );
  }
});

test("rejects non-string task names", () => {
  for (const value of [undefined, null, 42, ["build"], { task: "build" }]) {
    assert.equal(sanitizeTurboRunTaskName(value), undefined);
  }
});

test("keeps shell-metacharacter turbo paths verbatim as shellPath", () => {
  for (const turboPath of metacharacterPaths) {
    const options = createTurboRunTerminalOptions(turboPath, "build");

    // shellPath is handed to VS Code as the executable, not a /bin/sh string,
    // so metacharacters must survive verbatim rather than being interpreted.
    assert.deepEqual(options, {
      name: "build",
      shellPath: turboPath,
      shellArgs: ["run", "build"],
      isTransient: true
    });
  }
});

test(
  "launches workspace-relative metacharacter executable with exact argv and workspace cwd",
  { skip: process.platform === "win32" },
  (t) => {
    const workspace = fs.mkdtempSync(
      path.join(os.tmpdir(), "turbo-vsc-terminal-test-")
    );
    t.after(() => {
      fs.rmSync(workspace, { recursive: true, force: true });
    });

    const sentinel = path.join(workspace, "injected");
    const relDir = `./tools/a; touch ${sentinel}`;
    const absDir = path.join(workspace, relDir);
    fs.mkdirSync(absDir, { recursive: true });
    const turboBin = path.join(absDir, "turbo");
    fs.writeFileSync(
      turboBin,
      '#!/bin/sh\nprintf "CWD=%s\\n" "$(pwd)"\nfor arg in "$@"; do printf "ARG=%s\\n" "$arg"; done\n',
      { mode: 0o755 }
    );

    const resolved = resolveTurboPath(`${relDir}/turbo`, workspace, () => {});
    assert.equal(resolved, turboBin);

    const runOptions = createTurboRunTerminalOptions(
      resolved,
      "@acme/web#build"
    );
    const runOutput = cp.execFileSync(
      runOptions.shellPath,
      runOptions.shellArgs,
      { cwd: workspace, encoding: "utf8" }
    );
    assert.equal(
      runOutput,
      `CWD=${fs.realpathSync(workspace)}\nARG=run\nARG=@acme/web#build\n`
    );

    const daemonOutput = cp.execFileSync(
      resolved,
      createTurboDaemonArgs("status"),
      { cwd: workspace, encoding: "utf8" }
    );
    assert.equal(
      daemonOutput,
      `CWD=${fs.realpathSync(workspace)}\nARG=daemon\nARG=status\n`
    );
    assert.equal(fs.existsSync(sentinel), false);
  }
);
