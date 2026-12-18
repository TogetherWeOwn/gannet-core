#!/usr/bin/env bash
# Gateway checks: format, lint, host unit tests, the exact and lossy-control Worker
# builds, and the acceptance run against `wrangler dev --local`. Needs worker-build 0.8.7.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo fmt --check
cargo clippy --locked --target wasm32-unknown-unknown --all-targets -- -D warnings
cargo clippy --locked --target wasm32-unknown-unknown --all-targets --features lossy-control -- -D warnings
cargo test --locked --lib
worker-build --release
worker-build --release -d build-lossy -- --features lossy-control
[ -x node_modules/.bin/wrangler ] || npm ci
node test/stripe.mjs
node test/run.mjs "$@"
