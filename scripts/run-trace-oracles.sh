#!/usr/bin/env bash
# Runs the fixed cases of the two largest trace Node oracles against the test
# harness. The harness is built with the debug switches the oracles toggle.
set -euo pipefail

harness=target/debug/trace_test_harness
cargo build -p turborepo-trace --bin trace_test_harness --features debug-knobs --locked
node crates/turborepo-trace-lang-js/tests/names_oracle/oracle.mjs --turbotrace "$harness"
node crates/turborepo-trace-frameworks/tests/mock_oracle/oracle.mjs --turbotrace "$harness" --gen 0
