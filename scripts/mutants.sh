#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
export CARGO_TARGET_DIR="$root/target/mutants"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
survivors=0

mutate() {
  local name=$1 file=$2 from=$3 to=$4
  local copy="$work/$name" log="$work/$name.log"
  mkdir -p "$copy"
  (cd "$root" && git ls-files -co --exclude-standard -z | xargs -0 cp --parents -t "$copy")

  local text rest count
  text=$(cat "$copy/$file"; printf x)
  text=${text%x}
  rest=${text//"$from"/}
  count=$(((${#text} - ${#rest}) / ${#from}))
  if [[ $count -ne 1 ]]; then
    echo "mutant $name: expected exactly one '$from' in $file, found $count" >&2
    exit 1
  fi
  printf '%s' "${text/"$from"/"$to"}" >"$copy/$file"

  echo "== mutant $name: $file"
  if (cd "$copy" && cargo test --locked --no-fail-fast) >"$log" 2>&1; then
    echo "SURVIVED: $name"
    survivors=$((survivors + 1))
  elif grep -q '^test result: FAILED' "$log"; then
    echo "killed by:"
    grep -E '^test .* \.\.\. FAILED$' "$log" | sed 's/^/  /'
    grep -A1 -E '^thread .* panicked at' "$log" | grep -v '^--$' | sed 's/^/  /'
  else
    tail -n 30 "$log" >&2
    echo "mutant $name failed without a failing test (does it compile?)" >&2
    exit 1
  fi
}

mutate event-key-unique src/schema.sql \
  'CREATE UNIQUE INDEX entry_event_key' 'CREATE INDEX entry_event_key'
mutate one-resolution-per-hold src/schema.sql \
  'CREATE UNIQUE INDEX entry_one_resolution_per_hold' 'CREATE INDEX entry_one_resolution_per_hold'
mutate receipt-field src/receipt.rs \
  'pub price_version: String,' '#[serde(skip_serializing)] pub price_version: String,'
mutate lossy-balance src/ledger.rs \
  'u64::try_from(sum)' 'u64::try_from(sum as f64 as i64)'
mutate unsafe-integer src/int.rs \
  'if n <= MAX_SAFE {' 'if n <= u64::MAX {'

if [[ $survivors -ne 0 ]]; then
  echo "$survivors mutant(s) survived" >&2
  exit 1
fi
echo "all mutants killed"
