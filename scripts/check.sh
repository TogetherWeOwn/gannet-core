#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

step() {
  echo "== $*"
  "$@"
}

step cargo fmt --all --check
step cargo clippy --locked --all-targets -- -D warnings
step cargo test --locked
step cargo fmt --manifest-path crates/eligibility/Cargo.toml --check
step cargo clippy --manifest-path crates/eligibility/Cargo.toml --locked --all-targets -- -D warnings
step cargo test --manifest-path crates/eligibility/Cargo.toml --locked
step scripts/mutants.sh
