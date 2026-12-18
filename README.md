# gannet-core

The Gannet account ledger and receipt contract. A replay or a race never debits twice or mixes
tenant funds, and web and API read one price and one receipt.

- `src/ledger.rs`: one SQLite file per account, opened by a single exclusive writer. Unique
  indexes in `src/schema.sql` turn replays and duplicate completions into the original receipt.
- `src/catalog.rs`: price version `2026-12-18` and the one pricing formula.
- `contract/v1/`: generated, committed receipt and catalog contract (JSON Schema draft 2020-12,
  `catalog.json`, receipt fixtures, `SHA256SUMS`). Never edit it by hand.

## Money

Amounts are picodollars (1e-12 USD), at most 9223372.036854775807, and travel as JSON strings
with exactly 12 decimals, for example `"0.000760000000"`. Never as JSON numbers. Past
9007.199254740992 a JavaScript number skips picodollars, so 9007.199254740995 becomes 9007.199254740996.
Every receipt line is `floor(quantity * unit_price / per)`, where `per` is one million tokens or
one hour. Token lines are exact. A machine-second line can round down by under one picodollar.

## Commands

```
scripts/check.sh                              # fmt, clippy, tests, mutants: the CI entry point
cargo test --locked                           # tests only
cargo run --locked --bin gannet-contract      # regenerate contract/v1
scripts/mutants.sh                            # prove the unique indexes, schema and exact sums matter
GANNET_EVIDENCE_DIR=/some/dir cargo test      # keep each test's SQLite files for inspection
```

GitHub Actions runs `scripts/check.sh` as the check `gannet-core-check` on every pull request,
merge queue group and push to `main`. It has no path filter, so a change to issue forms alone
still gets the check.
