#!/usr/bin/env bash
# Regenerates the committed Cap'n Proto bindings, `src/proto_capnp.rs`, in the
# hash crates. Run it after you edit a `proto.capnp` file or change the version
# of the `capnp` crate. Pass `--check` to compare without writing.
#
# Needs `capnp` (https://capnproto.org/install.html) and `cargo` on PATH.
set -euo pipefail

# The generated code calls into the `capnp` crate, so keep this in step with
# the `capnp` version in Cargo.lock.
capnpc_version="0.24.1"

check=false
if [[ "${1:-}" == "--check" ]]; then
  check=true
fi

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
plugin_root="$root/target/capnpc-rust-$capnpc_version"
cargo install capnpc --version "$capnpc_version" --locked --root "$plugin_root" --quiet
export PATH="$plugin_root/bin:$PATH"

status=0
for crate in turborepo-hash turborepo-lockfile-hash; do
  out="$(mktemp -d)"
  (cd "$root/crates/$crate" && capnp compile -o "rust:$out" src/proto.capnp)
  generated="$out/src/proto_capnp.rs"
  committed="$root/crates/$crate/src/proto_capnp.rs"
  if "$check"; then
    diff -u "$committed" "$generated" || status=1
  else
    cp "$generated" "$committed"
  fi
  rm -rf "$out"
done
exit "$status"
