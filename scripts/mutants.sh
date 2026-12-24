#!/usr/bin/env bash
# mutants.sh [2/5]: every mutant, or the second of five shards that together run each mutant once.
set -euo pipefail

if ! [[ ${1:-1/1} =~ ^([1-9][0-9]*)/([1-9][0-9]*)$ ]] || ((BASH_REMATCH[1] > BASH_REMATCH[2])); then
  echo "usage: $0 [shard/shards], for example 2/5" >&2
  exit 2
fi
shard=${BASH_REMATCH[1]} shards=${BASH_REMATCH[2]}

root=$(cd "$(dirname "$0")/.." && pwd)
export CARGO_TARGET_DIR="$root/target/mutants"
# Every mutant is a new path. One build directory lets them share compiled dependencies, and cp dates each file now.
export CARGO_BUILD_BUILD_DIR="$CARGO_TARGET_DIR"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
survivors=0
load=()
for ((i = 0; i < shards; i++)); do load+=(0); done

copy_sources() {
  mkdir -p "$1"
  (cd "$root" && git ls-files -co --exclude-standard -z | xargs -0 cp --parents -t "$1")
}

# Point the consumer's import at the package directory of the copy instead of the tarball.
link_client() {
  mkdir -p "$1/tests/node/node_modules/@gannet"
  ln -s ../../../../packages/contract "$1/tests/node/node_modules/@gannet/contract"
}

compile_time() {
  sed -nE 's/^ +(Finished .* in .*)/  \1/p' "$1"
}

# A failing test catches a mutant only if the original passes on the same machine. check.sh tests the original before it
# runs every mutant, but a shard has a machine of its own.
if ((shards > 1)); then
  original="$work/original"
  copy_sources "$original"
  if ! (cd "$original" && cargo test --locked && link_client . && node --test tests/node/client.test.js) >"$original.log" 2>&1; then
    tail -n 30 "$original.log" >&2
    echo "the original fails its tests on this machine" >&2
    exit 1
  fi
  echo "the original passes its tests on this machine"
  compile_time "$original.log"
fi

# mutate <name> <file> <from> <to> [cargo|node]: the mutant must fail that runner's tests.
mutate() {
  local name=$1 file=$2 from=$3 to=$4 runner=${5:-cargo}
  # Each mutant goes to the shard with the least work so far. The full suite takes about five times as long as the
  # access suites, and the client's tests take under a second.
  local cost=5 least=0 i
  if [[ $runner == node ]]; then
    cost=0
  elif [[ $file == src/access/* ]]; then
    cost=1
  fi
  for ((i = 1; i < shards; i++)); do
    if ((load[i] < load[least])); then least=$i; fi
  done
  load[least]=$((load[least] + cost))
  if ((least != shard - 1)); then return 0; fi

  local copy="$work/$name" log="$work/$name.log"
  copy_sources "$copy"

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
  local run=(cargo test --locked --no-fail-fast) failed='^test result: FAILED'
  if [[ $runner == node ]]; then
    link_client "$copy"
    run=(node --test --test-reporter=tap tests/node/client.test.js) failed='^not ok '
  fi
  if (
    cd "$copy" || exit 1
    # Try the access suites first so a detected mutation doesn't also pay for
    # unrelated transport tests. Only the full suite can declare a survivor.
    if [[ $runner == cargo && $file == src/access/* ]]; then
      "${run[@]}" --lib --test owner_controls --test t5_access --test t5_crash || exit $?
    fi
    "${run[@]}"
  ) >"$log" 2>&1; then
    echo "SURVIVED: $name"
    survivors=$((survivors + 1))
  elif grep -q "$failed" "$log"; then
    compile_time "$log"
    echo "killed by:"
    grep -E '^test .* \.\.\. FAILED$|^not ok ' "$log" | sed 's/^/  /'
    grep -A1 -E '^thread .* panicked at' "$log" | grep -v '^--$' | sed 's/^/  /' || true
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
mutate key-revoked src/access/account.rs \
  '&& row.revoked_seq.is_none()' ''
mutate key-generation src/access/account.rs \
  '&& row.generation == holder.generation' ''
mutate user-active src/access/account.rs \
  'WHERE user = ?1 AND active = 1' 'WHERE user = ?1'
mutate key-any-secret src/access/account.rs \
  'key.matches(&row.secret_sha256)' 'true'
mutate member-cap src/access/account.rs \
  'if let Some(cap) = holder.cap' 'if let Some(cap) = None::<Amount>'
mutate account-cap src/access/account.rs \
  'if let Some(cap) = account_cap(&tx)?' 'if let Some(cap) = None::<Amount>'
mutate request-conflict-user src/access/account.rs \
  '"user": holder.user,' ''
mutate reconcile-on-open src/access/account.rs \
  'writer.reconcile(tx, requests)?;' ''
mutate create-takes-over-a-ledger src/access/account.rs \
  'if paired || funded {' 'if false {'
mutate open-creates-a-ledger src/access/account.rs \
  'self.require_ledger(account)?;' 'drop(self.store().open(account)?);'
mutate ledger-writer-busy src/access/account.rs \
  $'return Err(AccessError::Busy);\n            }\n            read => read?,' \
  $'return Err(AccessError::NotFound);\n            }\n            read => read?,'
mutate partial-restore src/access/account.rs \
  'if !matches {' 'if false {'
mutate adopt-ledger-requests src/access/account.rs \
  '.filter(|r| !recorded.contains(r.as_str()))' '.filter(|r| false && !recorded.contains(r.as_str()))'
mutate claim-a-ledger-request src/access/account.rs \
  'if !self.ledger.receipts(request)?.is_empty() {' 'if false {'
mutate closed-rows-follow-the-ledger src/access/account.rs \
  'let Some(row) = spend_row(tx, request)? else {' \
  'let Some(row) = spend_row(tx, request)?.filter(|r| r.state != SpendState::Closed) else {'
mutate adopted-month src/access/account.rs \
  'spend::period(receipts[0].recorded_at_ms.get()),' \
  'spend::period(receipts[receipts.len() - 1].recorded_at_ms.get()),'
mutate ledger-behind-a-row src/access/account.rs \
  'if let Some(seen) = row.seen {' 'if let Some(seen) = None::<i64> {'
mutate reconcile-skips-a-bad-row src/access/account.rs \
  'follow(tx, &self.ledger, self.clock, &request)?;' \
  'let _ = follow(tx, &self.ledger, self.clock, &request);'
mutate ledger-holds-more src/access/account.rs \
  'if open.0 != self.ledger.balance()?.held {' 'if false {'
mutate job-slot src/access/account.rs \
  'policy::job(holder.jobs, running(&tx, &holder.user)?)?;' ''
mutate job-boundary src/access/policy.rs \
  'running >= limit' 'running > limit'
mutate running-ended src/access/account.rs \
  "AND state != 'closed' AND ended = 0" "AND state != 'closed'"
mutate running-closed src/access/account.rs \
  "AND state != 'closed' AND ended = 0" "AND ended = 0"
mutate jobs-owner-only src/access/account.rs \
  'let setter = owner(&tx, by)?;' 'let setter = member(&tx, by)?;'
mutate burst-owner-only src/access/account.rs \
  'let granter = owner(&tx, by)?;' 'let granter = member(&tx, by)?;'
mutate burst-permitted src/access/policy.rs \
  'if !ask.permitted {' 'if false {'
mutate burst-allowance src/access/policy.rs \
  'ask.allowance.ok_or(Refusal::BurstDisabled)?' 'ask.allowance.unwrap_or(Amount::MAX)'
mutate burst-wallet src/access/policy.rs \
  'if ask.surcharge > ask.wallet {' 'if false {'
mutate burst-cap src/access/policy.rs \
  'if used > allowance {' 'if false {'
mutate burst-spare src/access/policy.rs \
  'if !ask.spare {' 'if false {'
mutate burst-reset-on-removal src/access/account.rs \
  'generation = generation + 1, burst = 0' 'generation = generation + 1'
mutate downgrade-ended src/access/v3_down.sql \
  'ALTER TABLE spend DROP COLUMN ended;' ''
mutate downgrade-loses-controls src/access/account.rs \
  'if lossy {' 'if false {'
mutate mixed-paired-layout src/access/account.rs \
  'if columns != expected {' 'if false {'
mutate unwritten-checkpoints src/access/account.rs \
  ' AND stamp!=zeroblob(32)' ''
mutate unsafe-integer src/int.rs \
  'if n <= MAX_SAFE {' 'if n <= u64::MAX {'
mutate catalog-null src/catalog.rs \
  'T::deserialize(d).map(Some)' 'Option::<T>::deserialize(d)'
mutate client-integer-guard packages/contract/index.js \
  'Number.isSafeInteger(v) &&' "typeof v === 'number' &&" node
mutate client-money-string packages/contract/index.js \
  "string: (v) => typeof v === 'string'," "string: (v) => ['string', 'number'].includes(typeof v)," node
mutate client-amount-range packages/contract/index.js \
  '"pattern":"^0*(?:[0-9]{1,6}' '"pattern":"^0*(?:[0-9]+\\.[0-9]{12}|[0-9]{1,6}' node
mutate client-quote-tier packages/contract/index.js \
  'expect(quote.tier === tier,' 'expect(true,' node
mutate client-quote-seats packages/contract/index.js \
  'expect(quote.seats === seats,' 'expect(true,' node
mutate client-receipt-request packages/contract/index.js \
  'expect(receipt.request === request,' 'expect(true,' node
mutate client-receipt-order packages/contract/index.js \
  'expect(receipt.sequence > prior.sequence,' 'expect(true,' node
mutate client-receipt-empty packages/contract/index.js \
  'expect(receipts.length > 0,' 'expect(true,' node
mutate client-dot-query packages/contract/index.js \
  "request === '.' || request === '..' ?" 'false ?' node
mutate client-utf8-fatal packages/contract/index.js \
  'fatal: true, ignoreBOM: true' 'fatal: false, ignoreBOM: true' node
mutate client-bom packages/contract/index.js \
  'fatal: true, ignoreBOM: true' 'fatal: true, ignoreBOM: false' node
mutate wire-duplicate-member src/api.rs \
  'if !names.insert(name.clone())' 'if false && !names.insert(name.clone())'
mutate lookup-dot-in-path src/api.rs \
  "\".\" | \"..\" if !target.contains('?')" "\".\" | \"..\" if false"
mutate target-dot-query src/api.rs \
  'key @ ("." | "..") =>' 'key @ ("\0" | "\0\0") =>'
mutate client-integer-token packages/contract/index.js \
  '(token === undefined || INTEGER.test(token))' 'true' node
mutate client-duplicate-member packages/contract/index.js \
  'if (tokens.has(key))' 'if (false)' node
mutate client-lone-surrogate packages/contract/index.js \
  'if (!out.isWellFormed())' 'if (false)' node
mutate client-depth packages/contract/index.js \
  'if (depth === DEPTH)' 'if (false)' node
mutate client-finite packages/contract/index.js \
  'if (!Number.isFinite(number))' 'if (false)' node
mutate one-pending-per-hold src/schema.sql \
  'CREATE UNIQUE INDEX entry_one_pending_per_hold' 'CREATE INDEX entry_one_pending_per_hold'
mutate pending-after-resolution src/ledger.rs \
  'resolution_of(&tx, hold_seq, Kind::Settle)? {' 'resolution_of(&tx, hold_seq, Kind::Settle)?.filter(|_| false) {'
mutate client-history-account packages/contract/index.js \
  'expect(receipt.account === receipts[0].account,' 'expect(true,' node
mutate client-history-opening-event packages/contract/index.js \
  'expect(receipt.event === request,' 'expect(true,' node
mutate client-history-event-once packages/contract/index.js \
  'expect(!events.has(receipt.event),' 'expect(true,' node
mutate client-history-status packages/contract/index.js \
  'expect(next.includes(receipt.status),' 'expect(true,' node
mutate client-history-opening-status packages/contract/index.js \
  "[undefined, ['held', 'denied']]," "[undefined, ['held', 'denied', 'settled']]," node
mutate client-history-correct-unsettled packages/contract/index.js \
  "['held', ['pending', 'settled', 'released']]," "['held', ['pending', 'settled', 'released', 'corrected']]," node
mutate client-history-pending-once packages/contract/index.js \
  "['pending', ['settled', 'released']]," "['pending', ['pending', 'settled', 'released']]," node
mutate client-history-resolve-once packages/contract/index.js \
  "['settled', ['corrected']]," "['settled', ['corrected', 'pending', 'released']]," node
mutate client-history-release-ends packages/contract/index.js \
  "['released', []]," "['released', ['settled']]," node
mutate client-history-denial-ends packages/contract/index.js \
  "['denied', []]," "['denied', ['settled']]," node
mutate client-corrects-event packages/contract/index.js \
  'expect(receipt.corrects.event === settled.event,' 'expect(true,' node
mutate client-corrects-sequence packages/contract/index.js \
  'expect(receipt.corrects.sequence === settled.sequence,' 'expect(true,' node
mutate client-fetch-without-bytes packages/contract/index.js \
  "if (typeof response?.arrayBuffer !== 'function') {" 'if (false) {' node
mutate client-undeclared-name packages/contract/index.js \
  'NAMES.has(key) ?' 'true ?' node
# shellcheck disable=SC2016 # Literal JavaScript template strings, not shell expansions.
mutate client-echo-account packages/contract/index.js \
  "'the account of \$[0]: one history has one account'" '`${show(receipts[0].account)}: one history has one account`' node
# shellcheck disable=SC2016 # Literal JavaScript template strings, not shell expansions.
mutate client-echo-sequence packages/contract/index.js \
  'more than $[${i - 1}].sequence:' 'more than ${prior.sequence}:' node
# shellcheck disable=SC2016 # Literal JavaScript template strings, not shell expansions.
mutate client-echo-settle-event packages/contract/index.js \
  '`the event of the settle at $[${settle}]`' 'show(settled.event)' node
# shellcheck disable=SC2016 # Literal JavaScript template strings, not shell expansions.
mutate client-echo-settle-sequence packages/contract/index.js \
  '`the sequence of the settle at $[${settle}]`' 'String(settled.sequence)' node

if [[ $survivors -ne 0 ]]; then
  echo "$survivors mutant(s) survived" >&2
  exit 1
fi
echo "all mutants killed"
