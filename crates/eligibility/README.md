# gannet-eligibility

`gannet-eligibility` decides whether a plan sale may proceed. It holds the sale when supply is unsupported, evidence is missing or refuted, cash is short, reliability failed, or the stress margin is not strictly positive. No API reduces or removes an accepted contract.

`SalesBook::preview` returns one of three decisions:

- `HELD` lists every reason the sale fails. No gate short circuits.
- `QUALIFIED` means every rule passes on the evidence given, but the sale is not permitted. The withheld reasons say what is still needed.
- `AUTHORIZED` requires live-grade evidence (`SupplierWritten` or `Measured`) on every item consulted, plus a `LiveAuthority` that covers the tier.

`SalesBook::commit` re-evaluates against the current book and records only `AUTHORIZED` sales. `SalesBook::status` pauses new sales and zeroes burst headroom when the existing book no longer fits the supply.

The crate has no dependencies, no I/O, no clocks and no randomness. The same inputs always give the same output.

## Run the checks

Run these commands from `crates/eligibility`:

```sh
cargo fmt --check
cargo clippy --offline --all-targets -- -D warnings
cargo test --offline
./mutants.sh
```

`mutants.sh` breaks one rule at a time in a temp copy of the crate and requires `cargo test` to fail. It prints the tests that caught each mutant. It exits non-zero if a mutant survives, an anchor is missing, or a mutant does not build. Set `CARGO_TARGET_DIR` to reuse a build directory between runs.

## Reason codes

| Code | Meaning |
| --- | --- |
| `LAUNCH_CHECK_MISSING` | A launch check that the tier's phase requires has no evidence. |
| `LAUNCH_CHECK_REFUTED` | A required launch check is refuted. A refuted `reliability` check means a failed failover drill or blocked base requests. |
| `FEATURE_EVIDENCE_MISSING` | A feature that the tier includes has no evidence. |
| `FEATURE_EVIDENCE_REFUTED` | A feature that the tier includes is refuted. |
| `ROUTE_EVIDENCE_MISSING` | A route check has no evidence, so the route is excluded. |
| `ROUTE_EVIDENCE_REFUTED` | A route check is refuted, so the route and its whole pool are excluded for that service. |
| `ROUTE_COST_UNKNOWN` | A route has no cost, so the route is excluded. |
| `ROUTE_COST_ABOVE_SCREEN` | A route costs more than 60% of retail, so the route is excluded. |
| `POOL_UPSTREAM_UNKNOWN` | A pool has no failure group, a blank one, or one that a route's `upstream` check refutes, so the pool is excluded for every service. |
| `POOL_CAPACITY_UNKNOWN` | A pool has zero capacity on a resource the service needs, so the pool is excluded. |
| `CAPACITY_SHORTFALL` | After the named upstream is lost, a service cannot carry its demand plus the 20% reserve. |
| `CATALOG_EMPTY` | No model is offered. |
| `CASH_SHORTFALL` | Cash cannot cover bills, refunds and the cost of honoring open credit, credit this book already committed and the new credit. Supplier balances offset only that honor cost. |
| `STRESS_MARGIN_INSUFFICIENT` | The projection's net after a 10% supply price shock is not strictly positive. |
| `PROJECTION_SHORT_OF_BOOK` | After the sale, the book holds more seats of a tier than the projection, so its margin does not cover the book. |
| `NOT_AN_INCREASE` | A sale under an existing contract id does not raise the tier or the seats. |
| `ARITHMETIC_OVERFLOW` | A sum or product overflowed. |
| `EVIDENCE_NOT_LIVE_GRADE` | Withheld. The weakest consulted basis is synthetic, simulation or research. |
| `LIVE_AUTHORITY_ABSENT` | Withheld. No live authority was given, or its decision is blank. |
| `LIVE_AUTHORITY_EXCLUDES_TIER` | Withheld. The live authority does not cover the tier. |

Route and pool exclusion reasons appear only when the service also has a `CAPACITY_SHORTFALL`.

## Left to integration

- M1 owns the build and CI wiring. This crate is its own workspace and does not join the root manifest.
- M5 and M7 own durable storage and concurrency. `commit` is a single-writer check-then-act. Plan downgrades belong to plan changes in M7.
- M9 supplies real supplier evidence. Every fixture here is synthetic. A fixture with a `SupplierWritten` or `Measured` basis is shape-only: it tests how live-grade evidence flows through a decision and says nothing about any supplier.
- A live authority comes from an explicit decision outside this crate. `PilotResults` stands for M12 live evidence, so expansion tiers stay held until that evidence exists.
- This crate reads no citations, files or research results. Evidence arrives as typed values, so the boundary that builds them from M9 must label research and simulation rows with those bases and leave a check absent when its citation is blank or unverifiable.
- That boundary must also canonicalize ids and check each authority's decision against its approval record. This crate treats only whitespace-blank text as absent. It compares ids exactly, so `syn-up-a` and `SYN-UP-A` count as two failure groups, and it accepts any other decision text.
