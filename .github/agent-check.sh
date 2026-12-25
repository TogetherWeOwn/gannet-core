#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
case "${#}:${1:-}" in
  1:fmt)
    cargo fmt --all -- --check
    cargo fmt --manifest-path crates/eligibility/Cargo.toml -- --check
    cargo fmt --manifest-path crates/gateway/Cargo.toml -- --check
    ;;
  *)
    echo "usage: agent-check.sh fmt" >&2
    exit 64
    ;;
esac
