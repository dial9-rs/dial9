#!/usr/bin/env bash
set -euo pipefail

# Runs each crate's shuttle tests with nextest. `--no-tests fail` guards
# against a crate's shuttle invocation silently matching 0 tests (e.g. after a
# test module gets renamed/removed) and reporting success anyway. Extra
# arguments go after `--`, where nextest accepts test-name filters and only
# these libtest flags: `--exact`, `--skip`, `--ignored`, `--include-ignored`,
# `--nocapture`. Set thread counts with NEXTEST_TEST_THREADS instead of
# `--test-threads`.

RUSTFLAGS="--cfg shuttle" \
  cargo nextest run -p dial9-sampling --lib --no-tests fail -- shuttle "$@"

RUSTFLAGS="--cfg shuttle" \
  cargo nextest run -p dial9-core --lib --features _shuttle --no-tests fail -- shuttle "$@"

RUSTFLAGS="--cfg tokio_unstable --cfg shuttle" \
  cargo nextest run -p dial9-tokio-telemetry --lib --features _shuttle --no-tests fail -- shuttle "$@"

RUSTFLAGS="--cfg tokio_unstable --cfg shuttle" \
  cargo nextest run -p dial9-utils --lib --features _shuttle --no-tests fail -- shuttle "$@"
