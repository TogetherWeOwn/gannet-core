#!/usr/bin/env bash
# Two copies of this repository share one Cargo target. The second copy has a broken rule, and its
# files are older than the first copy's build. Each copy must test its own code.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export CARGO_TARGET_DIR="$work/target"
mkdir "$CARGO_TARGET_DIR"

for tree in good broken; do
  mkdir "$work/$tree"
  (cd "$root" && git ls-files -co --exclude-standard -z -- .cargo rust-toolchain.toml crates/eligibility |
    xargs -0 cp --parents -t "$work/$tree")
  ln -s "$CARGO_TARGET_DIR" "$work/$tree/target"
done
sed -i 's/pub const RESERVE_BP: u64 = 2_000;/pub const RESERVE_BP: u64 = 0;/' "$work/broken/crates/eligibility/src/lib.rs"
if diff -rq --no-dereference "$work/good" "$work/broken" >/dev/null; then
  echo "the broken copy has no broken rule" >&2
  exit 1
fi
find "$work/good" "$work/broken" -type f -exec touch -d 2020-01-01 {} +

# expect <tree> <ok|FAILED>
expect() {
  local log="$work/log"
  (cd "$work/$1/crates/eligibility" && cargo test --locked --no-fail-fast) >"$log" 2>&1 || true
  local got=ok
  if grep -q '^test result: FAILED' "$log"; then
    got=FAILED
  elif ! grep -q '^test result: ok' "$log"; then
    cat "$log" >&2
    exit 1
  fi
  echo "$1 copy: tests $got, expected $2"
  [[ $got == "$2" ]]
}

expect good ok
expect broken FAILED
expect good ok
