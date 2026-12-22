#!/usr/bin/env bash
# Gateway checks: format, lint, host unit tests, the exact and lossy-control Worker
# builds, the drills that switch to an earlier Worker, and the acceptance run against
# `wrangler dev --local`. Needs worker-build 0.8.7 and the whole history.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo fmt --check
cargo clippy --locked --target wasm32-unknown-unknown --all-targets -- -D warnings
cargo clippy --locked --target wasm32-unknown-unknown --all-targets --features lossy-control -- -D warnings
cargo test --locked --lib
worker-build --release
worker-build --release -d build-lossy -- --features lossy-control
[ -x node_modules/.bin/wrangler ] || npm ci
# Every program in test/ but the acceptance run, so nothing has to name a new drill. One at a time, because they share
# ports. A module that only exports passes at once. downgrade.mjs can't run here: its earlier Worker, 6929d85, was never
# published. earlier-limits.mjs replays two of its rules.
node --test --test-concurrency=1 'test/**/!(run|downgrade).mjs'
node test/run.mjs "$@"
