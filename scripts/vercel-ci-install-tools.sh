#!/usr/bin/env bash
# Vercel CI install command. This repository has no turbo dependency, so CI
# installs the latest turbo canary, then `turbo setup` installs the Rust
# toolchain and the dependencies. `futureFlags.experimentalCargoWorkspaces`
# makes every turbo command run `cargo metadata`, so turbo needs that toolchain.
set -euo pipefail

# TODO: Vercel CI fetches the commit by SHA without creating origin/main.
git fetch --no-tags --depth=100 \
  https://github.com/vercel/turborepo.git \
  refs/heads/main:refs/remotes/origin/main ||
  echo 'Could not fetch origin/main; falling back to all Rust tests.' >&2

runtime="$(dirname "$(pwd)")/.vercel-ci-runtime"
# `bun`, `yarn`, and `corepack` are used by `turborepo-crates#test` integration
# fixtures and are not preinstalled in the Vercel CI image.
npm install --prefix "$runtime" --no-audit --no-fund turbo@canary bun yarn corepack

turbo="$runtime/node_modules/.bin/turbo"
"$turbo" setup --frozen

# Match the Go toolchain used by the Rust fixtures in GitHub Actions. Use
# the same PATH entry as bun and yarn so this works from any crate.
go_archive=go1.22.12.linux-amd64.tar.gz
curl -fsSL --retry 3 "https://dl.google.com/go/$go_archive" -o "$runtime/$go_archive"
echo "4fa4f869b0f7fc6bb1eb2660e74657fbf04cdd290b5aef905585c86051b34d43  $runtime/$go_archive" | sha256sum -c -
tar -xzf "$runtime/$go_archive" -C "$runtime"
rm "$runtime/$go_archive"
ln -sfn ../../go/bin/go "$runtime/node_modules/.bin/go"
ln -sfn ../../go/bin/gofmt "$runtime/node_modules/.bin/gofmt"

# Bun's installer needs unzip. The Amazon Linux bootstrap image has it, but
# the Ubuntu task image does not. pnpm exec adds this directory to PATH.
install -Dm755 "$(command -v unzip)" lockfile-tests/node_modules/.bin/unzip

# Give the Vercel tasks in vercel.json a stable path into the checksum cache.
ghostty_dir="$("$turbo" exec -- node scripts/setup-ghostty.mjs)"
ln -sfn "${ghostty_dir##*/}" target/ghostty/ci
