#!/usr/bin/env bash
# Vercel CI install command. This repository has no turbo dependency, so CI
# installs the latest turbo canary, then `turbo setup` installs the Rust
# toolchain and the dependencies. `futureFlags.experimentalCargoWorkspaces`
# makes every turbo command run `cargo metadata`, so turbo needs that toolchain.
set -euo pipefail

runtime="$(dirname "$(pwd)")/.vercel-ci-runtime"
# `bun`, `yarn`, and `corepack` are used by `turbo#test:integration:cli` integration
# fixtures and are not preinstalled in the Vercel CI image.
npm install --prefix "$runtime" --no-audit --no-fund turbo@canary bun yarn corepack

turbo="$runtime/node_modules/.bin/turbo"
"$turbo" setup --frozen

# Bun's installer needs unzip. The Amazon Linux bootstrap image has it, but
# the Ubuntu task image does not. pnpm exec adds this directory to PATH.
install -Dm755 "$(command -v unzip)" lockfile-tests/node_modules/.bin/unzip

# Give the Vercel tasks in vercel.json a stable path into the checksum cache.
ghostty_dir="$("$turbo" exec -- node scripts/setup-ghostty.mjs)"
ln -sfn "${ghostty_dir##*/}" target/ghostty/ci
