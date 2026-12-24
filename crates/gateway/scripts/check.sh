#!/usr/bin/env bash
# Gateway checks: format, lint, host unit tests, the exact and lossy-control Worker
# builds, the drills that switch to an earlier Worker, and the acceptance run against
# `wrangler dev --local`. Needs worker-build 0.8.7 and the whole history.
#
#   check.sh [run.mjs options]                      everything
#   check.sh lint | drills 1/2 | cases 1/4 | lossy  one part, as the jobs in ci.yml run it
set -euo pipefail
cd "$(dirname "$0")/.."

lint() {
  cargo fmt --check
  cargo clippy --locked --target wasm32-unknown-unknown --all-targets -- -D warnings
  cargo clippy --locked --target wasm32-unknown-unknown --all-targets --features lossy-control -- -D warnings
  cargo deny --locked --config ../../deny.toml check
  cargo test --locked --lib
}

build() {
  worker-build --release
  [ -x node_modules/.bin/wrangler ] || npm ci
}

build_lossy() {
  worker-build --release -d build-lossy -- --features lossy-control
}

# Every program in test/ but the acceptance run, so nothing has to name a new drill. One at a time, because they share
# ports. A module that only exports passes at once. downgrade.mjs can't run here: its earlier Worker, 6929d85, was never
# published. earlier-limits.mjs replays two of its rules.
drills() {
  node --test --test-concurrency=1 --test-shard="$1" 'test/**/!(run|downgrade).mjs'
}

case ${1-} in
  lint) lint ;;
  drills)
    build
    drills "$2"
    ;;
  cases)
    build
    node test/run.mjs --no-lossy --shard "$2"
    ;;
  lossy)
    build
    build_lossy
    node test/run.mjs --only lossy_control
    ;;
  *)
    lint
    build
    build_lossy
    drills 1/1
    node test/run.mjs "$@"
    ;;
esac
