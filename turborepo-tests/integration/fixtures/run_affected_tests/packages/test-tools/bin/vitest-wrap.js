#!/usr/bin/env node
const { spawnSync } = require("node:child_process");

// Runs vitest with the reporter of the repository.
const args = ["exec", "vitest", ...process.argv.slice(2), "--reporter=default"];
const result = spawnSync("pnpm", args, { stdio: "inherit" });
process.exit(result.status ?? 1);
