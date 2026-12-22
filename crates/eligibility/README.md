# gannet-eligibility

`gannet-eligibility` decides whether a plan sale may proceed. It holds the sale when supply is unsupported, evidence is missing or refuted, cash is short, reliability failed, or the stress margin is not strictly positive. No API reduces or removes an accepted contract.

`SalesBook::preview` returns one of three decisions:

- `HELD` lists every reason the sale fails. No gate short circuits.
- `QUALIFIED` means every rule passes on the evidence given, but the sale is not permitted. The withheld reasons say what is still needed.
- `AUTHORIZED` also requires an `Authority`: a decision id and a trusted `Registry`. Every claim the sale consulted needs a record in that registry. The record must match the claim's exact values and come from a trusted source. It must be valid now, live-grade (`SupplierWritten` or `Measured`) and bound to that decision. Claims cover the tier, catalog, launch checks, features, route checks and costs, each pool's full route list, upstream and capacity, cash and projection.

The caller proposes the supply, and the registry decides it. Each route check and cost names the route's pool and service, so a record for a route never vouches for it in another pool or for another model. Each counted pool's claim lists every route the caller gives it. Records speak for the world, so trusted, current records hold the sale whatever their decision or basis when they:

- refute a consulted claim,
- support another value for its subject, such as a second upstream or a longer route list,
- place a route that a counted pool lists in any other pool or service, under either verdict. Route ids are unique across pools, so this holds whatever pool the record names, even one the caller leaves out or presents with no capacity, or
- refute a check on any route they place in a counted pool for that service, or any route's `upstream` check there, even a route the caller left out.

Records about other route ids in pools the sale does not count or for models it does not sell, and untrusted or expired records, do not affect it.

`Registry` has no public constructor. Until M9 supplies a verified record source, code outside this crate's own unit tests can reach at most `QUALIFIED`. Every sale stays held.

Every id parses only as lowercase ASCII words joined by single hyphens, with no placeholder word such as `tbd`. Case, spacing, punctuation and invisible variants of a name are rejected rather than counted as a second supplier, failure group, record or decision. A caller maps an upstream that does not parse to unknown, which holds its pool.

`SalesBook::commit` re-evaluates against the current book and records only `AUTHORIZED` sales. Later previews count the credit it committed, so one cash position never funds two sales. The projection is the decision's approved plan, proven by its record like any other claim. It must cover every tier's seats in the book after the sale, and its stress margin speaks for the plan, not the book. Its seats are never booked, counted against supply or charged to cash. `SalesBook::status` pauses new sales and zeroes burst headroom when the existing book no longer fits the supply. Burst headroom is one pot for every service, because services that share a pool share its capacity. After any one loss, one pool of each service has room for the whole pot, even as a single call, beside the base and the 20% reserve. A burst on any service spends the pot for all. Two models on the same two 100 rpm pools with a 50 rpm book share 37 rpm, not 37 each.

## Capacity after a loss

Every sale must survive the loss of any one upstream, with all the pools behind it. A sale needs all of these after each loss:

- Each limit, added up over the pools left, covers the demand plus the 20% reserve. Otherwise the reason is `CAPACITY_SHORTFALL`.
- Each customer still has a pool. Every contract gets a home pool and a backup pool behind another upstream. Both have room for everything the contract allows, beside the other customers there.
- The pools left hold the whole reserve in the room beside the customers. They may share it, each with the same part of every limit. The parts are added up exactly at any size, so a reserve one unit short is held.

If the last two fail, the reason is `CAPACITY_STRANDED`. It says how many customers, largest first, found both pools beside the reserve.

A customer is never split between pools, because no input limits a single call. A $20 plan allows 500,000 tokens a minute, and all of them may be one call. The crate does not invent a smaller limit. It holds the sale when no pool can take the whole plan.

Totals and shares do not show this. Say three pools of 215,000 tokens are left for one $20 customer, who needs 625,000 with the reserve. The plan allows four calls of 120,000 tokens and one of 20,000. No pool takes two of the large calls, so one of them has no pool. The crate reports `CAPACITY_STRANDED` with `customers=1 placed=0`.

The same holds for computers. A customer may keep every machine in one pool running and restart the machines of another all day, so starts in a full pool are worth nothing.

The rule rests on these assumptions and has these limits:

- The router must follow the plan. It keeps each customer in one pool and moves it to its backup only when its upstream is lost. It gives a burst one pool. The crate proves that these places exist but does not return them, and each decision finds them afresh.
- A new sale may need a customer to move. Calls can move at the next minute. Saved and running computers must be moved before the router relies on the new places.
- It refuses some worlds that a router could serve if it knew the size of every call in advance.
- A contract with many $2,000 seats is one customer and needs one pool for all of them.
- The reserve is an amount of capacity. The rule does not promise that one call as large as the whole reserve fits.
- A pool must have every limit free at once. Minute, hour and day limits on starts are assumed to peak together.
- The search for places stops after 1,000 extra steps. A book it cannot prove by then is held.

The crate has no dependencies, no I/O, no clocks and no randomness. The same inputs always give the same output.

## Run the checks

Run these commands from `crates/eligibility`:

```sh
cargo fmt --check
cargo clippy --offline --locked --all-targets -- -D warnings
cargo test --offline --locked
./mutants.sh
```

`cargo test` runs the integration tests in `tests/` and the unit tests in `src/tests/`. Only the unit tests can build a `Registry`, so they hold every `AUTHORIZED` case. Root `scripts/check.sh` runs fmt, clippy and tests for this crate.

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
| `POOL_UPSTREAM_UNKNOWN` | A pool has no failure group, or one that a route's `upstream` check refutes, so the pool is excluded for every service. |
| `POOL_CAPACITY_UNKNOWN` | A pool has zero capacity on a resource the service needs, so the pool is excluded. |
| `CAPACITY_SHORTFALL` | After the named upstream is lost, a limit adds up to less than the demand plus the 20% reserve. |
| `CAPACITY_STRANDED` | After any loss every limit is large enough in total, but only `placed` of `customers` customers have a home and a backup pool beside the reserve. |
| `CATALOG_EMPTY` | No model is offered. |
| `CASH_SHORTFALL` | Cash cannot cover bills, refunds and the cost of honoring open credit, credit this book already committed and the new credit. Supplier balances offset only that honor cost. |
| `STRESS_MARGIN_INSUFFICIENT` | The projection's net after a 10% supply price shock is not strictly positive. |
| `PROJECTION_SHORT_OF_BOOK` | After the sale, the book holds more seats of a tier than the projection, so its margin does not cover the book. |
| `NOT_AN_INCREASE` | A sale under an existing contract id does not raise the tier or the seats. |
| `ARITHMETIC_OVERFLOW` | A sum or product overflowed. |
| `EVIDENCE_NOT_LIVE_GRADE` | Withheld. The weakest consulted basis is synthetic, simulation or research. |
| `LIVE_AUTHORITY_ABSENT` | Withheld. No `Authority` was given. |
| `RECORD_ABSENT` | Withheld. No record exists for the named claim. `RECORD_ABSENT tier=usd250` means the decision does not open that tier. |
| `RECORD_WRONG_VALUE` | Withheld. The only records for the claim's subject carry other values and are untrusted or expired, or refute a value that keeps the route where the claim puts it. |
| `RECORD_UNVERIFIABLE` | Withheld. The only matching record comes from an untrusted source. |
| `RECORD_EXPIRED` | Withheld. The matching record is outside its validity window. |
| `RECORD_REFUTED` | Held. A trusted, current record refutes the claim, or a check on a route in a counted pool, whatever else supports it. |
| `RECORD_NOT_LIVE_GRADE` | Withheld. The matching record is synthetic, simulation or research. |
| `RECORD_WRONG_DECISION` | Withheld. The matching record belongs to another decision. |
| `RECORD_CONTRADICTED` | Held. A trusted, current record supports other values for the claim's subject, such as another upstream or route list, or places one of the claim's routes in another pool or service under either verdict. |

Route and pool exclusion reasons appear only when the service also has a `CAPACITY_SHORTFALL` or a `CAPACITY_STRANDED`.

## Left to integration

- This crate is its own workspace and does not join the root manifest. `scripts/check.sh` runs it alongside the root checks.
- M5 and M7 own durable storage and concurrency. `commit` is a single-writer check-then-act. `SalesBook::new` must be built from the durable ledger, with its contracts already in the cash position's open credit. Plan downgrades belong to plan changes in M7.
- M9, after M5, owns real source verification. A `Registry` constructor for a verified record source, with its trusted sources and current time, is that integration. It must not accept caller-supplied text or labels as proof.
- Every fixture here is synthetic. A record or evidence with a `SupplierWritten` or `Measured` basis is shape-only: it tests how live-grade proof flows through a decision and says nothing about any supplier.
- `PilotResults` stands for M12 live evidence, so expansion tiers stay held until that evidence exists.
- This crate reads no citations, files or research results. The boundary that builds evidence from M9 must label research and simulation rows with those bases and leave a check absent when its citation is blank or unverifiable.
