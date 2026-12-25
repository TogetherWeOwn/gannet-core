#!/usr/bin/env bash
# check.sh [--without-mutants]: CI runs the mutants in jobs of their own.
set -euo pipefail
cd "$(dirname "$0")/.."

step() {
  echo "== $*"
  "$@"
}

# Rebuild the package tarball from the committed sources and prove it is the committed one.
pack() {
  local out=target/package tarball=gannet-contract-1.1.2-rc.4.tgz
  rm -rf "$out"
  cargo run --locked --quiet --bin gannet-contract -- pack "$out"
  (cd "$out" && sha256sum -c "../../packages/$tarball.sha256")
  mkdir "$out/unpacked"
  tar -xzf "$out/$tarball" -C "$out/unpacked"
  diff -r packages/contract "$out/unpacked/package"
  local sum integrity
  sum=$(cut -d' ' -f1 "packages/$tarball.sha256")
  integrity="sha512-$(openssl dgst -sha512 -binary "$out/$tarball" | base64 -w0)"
  grep -qF "| \`$sum\` | \`$integrity\` |" README.md ||
    { echo "README.md must list SHA-256 $sum and integrity $integrity" >&2; return 1; }
  grep -qF "\"integrity\": \"$integrity\"" tests/node/package-lock.json ||
    { echo "tests/node/package-lock.json must lock $tarball at $integrity" >&2; return 1; }
  tar -tvzf "$out/$tarball"
}

step shellcheck .githooks/pre-commit scripts/check.sh scripts/lint-workflows.sh scripts/mutants.sh scripts/shared-target.sh crates/eligibility/mutants.sh crates/gateway/scripts/check.sh
step cargo fmt --all --check
step cargo clippy --locked --all-targets -- -D warnings
step cargo deny --locked check
step cargo test --locked
step cargo fmt --manifest-path crates/eligibility/Cargo.toml --check
step cargo clippy --manifest-path crates/eligibility/Cargo.toml --locked --all-targets -- -D warnings
step cargo deny --locked --manifest-path crates/eligibility/Cargo.toml --config deny.toml check
step cargo test --manifest-path crates/eligibility/Cargo.toml --locked
step scripts/shared-target.sh
step pack
# The consumer installs the tarball just packed, as the website does, at its locked integrity.
step npm ci --prefix tests/node --ignore-scripts --no-audit --no-fund
step node --test tests/node/client.test.js
step tests/node/node_modules/.bin/tsc -p tests/node
[[ ${1-} == --without-mutants ]] || step scripts/mutants.sh
