# Managed computers in the synthetic Worker

A missing stop keeps the job slot and the entire reservation. A confirmed stop uses the supplier's effective time, even if the answer arrived much later. A lost allocation blocks replacements too. When inventory finds that machine, the simulator stops it and reconciles the interval. Conflicting evidence keeps the case open for review.

## Account API

Use a machine or all-scope M4 key on `GET /v1/computers` and `POST /v1/computers`. Only the synthetic Worker exposes these routes. The Web service binding passes the key server-side. The account comes from the authenticated key. Owners can manage team jobs. Members see their own jobs.

Each POST supplies a unique `request` and a typed `action`. For example, a one-hour default computer with no paid start permission uses the following body.

```json
{"request":"example","action":{"op":"create","size":"default","seconds":3600,"max_fee":"0.000000000000"}}
```

Retry the same request and action to read the current view. An accepted ID binds the actor and action. A changed action conflicts. Use the job ID as `source` to stop, remove, fork, resume or snapshot. A snapshot needs a unique name. Use its ID to resume on a new machine, renew or delete_snapshot. A fresh allocation or recovery needs seconds and max_fee. Retention and renewal need max_fee. The Worker rechecks the quote, grant, job limit, caps and available balance in the account transaction.

The simulator enforces a hard lease of 1 to 604800 seconds. It stops billing at the confirmed end. Kept machines expire after one day. An extra saved slot prepays one 86400-second day. One further day can be reserved explicitly. The simulator never auto-renews. These are simulation choices. Partial-day refunds, late stops and live D6 remain open.

The `gannet.computers.v1` view contains current spendable and held balances, rolling limits, fees, slots, jobs, snapshots and their receipt histories. The pinned rc.4 meters carry only runtime. The optional `computer_fee` on a stored settlement identifies a wallet-only start or snapshot_day. The charged split includes that amount. This preserves the rc.4 meter vocabulary and never invents usage. The same premium cap includes outstanding and settled AI and machine premiums.

That view repeats the whole history, so it grows without limit. Core needs about 13 times the size of the reply in memory to build it. An account with 5,000 paid storage days takes 6 MB and 80 MB of memory. Add `max_bytes` to either request to name the largest view you can read. Core then stops building a view that would be larger and answers with `gannet.computers.jobs.v1` instead.

```text
GET /v1/computers?max_bytes=4194304
GET /v1/computers?max_bytes=4194304&after=example
```

- `account`, `user`, `as_of` and `blocked` mean the same as in the whole view. `active` counts the running and pending jobs up to 101, so it is never less than the jobs in `runs` and more if there is a next page. It is also more while ended jobs wait for their settlement.
- `runs` holds up to 100 running or pending jobs in ID order. Each row is the same as in the whole view. The largest page takes 146 kB, whatever `max_bytes` says.
- `next` is the ID to send as `after` for the next page, or `null`. A request with `after` always gets jobs. The ID only selects rows. Core checks the key and the member again for every page and reads the account as it is then. A job whose time is over is never listed as running, even if Core has not settled it yet.
- A `stop` with `max_bytes` always gets this contract. `runs` holds only the job that the Stop named, with its receipts, and `next` is `null`. A replay returns the same row. If this member can't see the job any more, `runs` is empty. After any other command `runs` holds the first page.

The jobs leave out the balance, quotes, snapshots, storage and every job that has ended. They can't show the result of a command other than a Stop. Without `max_bytes` the reply is unchanged. An unreadable `max_bytes` or `after` returns `400 invalid_request` before the command runs. An older Worker ignores both and sends the whole view, so a caller must still limit what it reads.

A page, a Stop, the replay of any command and an alarm read only the jobs that they need. Six indexes on the metadata table find those. Core creates them on the first request that uses computers, and SQLite keeps them right under an older Worker too. Each of these jobs is checked against its own supplier record. A new command other than a Stop, a request without `max_bytes`, a control call and the downgrade check still read and check the whole inventory. So a damaged supplier record blocks every start of its account at once. Once its job falls due, every request with `max_bytes` settles overdue jobs first and fails on it, so the Stop of every other job of that account answers `503 computer_evidence_missing` too. Until then other Stops work. Other accounts are not affected.

A request with `max_bytes` or an alarm brings at most 100 overdue jobs and 100 expired snapshots of the account up to date, whatever else it does. If more are overdue, the alarm repeats at once until none is left. Until then a request with `max_bytes` behaves as follows.

- A read returns jobs instead of the whole view. It passes each job that still waits in an index, without its record.
- A Stop ends the machine at once, and the bill ends there. If older running jobs still wait, its receipt follows theirs, so the ledger keeps the order in which jobs ended. The row then has a `stop` time, but its state is still `running` and it has only the hold. Send the same Stop again for its settlement.
- Any other new command returns `409 reconciliation_required` and changes nothing.

A request without `max_bytes` still brings every overdue job up to date, because its view shows how each one ended. So does a control call.

What still grows is counted in SQLite and not loaded. The whole view counts the open jobs and the starts of the last day, which the plan limits. It counts jobs and paid days until it is sure that they don't fit in `max_bytes`, so it counts at most 8,389 of each with 4 MiB. A balance adds up the credits since the last receipt, and saves the sum after 100 of them.

## Recovery

Commands, runs, supplier attempts and retention records occupy separate `vm1/` keys in the account's existing SQLite metadata table. The ledger, access and simulation changes commit together. The simulator has its own partition per account. Its fault controls and inventory require signed synthetic system calls. A fixture sink accepts at most 1024 bytes per run and makes no network requests.

Loss of isolation cuts off running and unconfirmed attempts in the affected partition. A late reply still needs reconciliation. A restored machine must belong to this tenant and match the original allocation or the kept machine it resumed. Losing a confirmed start in inventory cannot turn a disputed hold into a free retry. An inconsistent restore returns `503 computer_evidence_missing`. Preserve the hold and check the closed backup and supplier evidence before resuming.

Roll back Web first and Core after it. Only the two guards decide when the switch may go ahead. A number of reads or a length of time never does.

1. Roll back Web. Keep this Core and its alarms serving.
2. Stop new jobs. Set the job limit of every member of every account to 0 with `members/jobs`, and record the earlier limits. A Stop, a Remove and their replays still work. Disable paid bursts, and freeze plan changes while an older reader cannot count start fees.
3. Let this Core finish. Alarms settle overdue jobs, 100 at a time, and `leases/recover` runs the same pass at once. A Stop that waits behind older jobs settles in its turn. Reconcile pending inventory, then remove kept machines and snapshots.
4. Ask the online guard of the deployment pot and of every account, with `capacity/guard` and `downgrade/check`. An account answers `409 computers_require_recovery` while it has a running or pending job, a waiting Stop, a kept machine or a snapshot. Repeat steps 3 and 4 until every answer is `guarded: true`.
5. Stop this Worker and save all closed objects together. Scan every one of them with the offline guard, `scan` in `test/guard.mjs`. A job that started after step 4 fails here. Then start this Core again, end that job and go back to step 3.
6. Start the previous Core on exactly the objects that passed the scan. Then restore the earlier job limits.

This Core also closes every account to an earlier Worker. Between steps 4 and 5, give the stores back with `capacity/pause` and `term/release`, as in [the billing evidence](../../tests/billing/README.md#roll-back-to-the-worker-from-before-billing). From the first `term/release` on, this Core changes nothing. If the reply names an account in `refused`, or if the scan fails, start this Core with a higher `WRITER_TERM`, migrate again and go back to step 3. The return needs a higher number and a migration too.

A previous Core settles overdue jobs by ID. If it takes over while a Stop still waits, it can write the receipt of a job that ended later before the Stop's receipt. Every job still settles once, but Web can't verify that account's balance any more after the return. To return, start this Core first, then this Web. A stale copy must stay isolated until later events are replayed. Native paired files and rc.4 packages are unchanged.

## Hosted evidence

- `scripts/check.sh` includes the shared arithmetic, rounding, overflow, replay and linked correction tests.
- `crates/gateway/scripts/check.sh` runs the Rust start vectors and Worker scenarios. The reduced vectors come from the verified ComputeProof window and expiry cases. The tests compare the signed inventory, API and ledger, and reject four damaged histories. Web pins the same [lost-stop history](test/lost-stop.json). Only wall timestamps are normalized.
- Build the Worker at `0d4dce4c29ba80c5d961220e3b0674fa7fcb8834` in a separate checkout with `worker-build --release` in its gateway directory. Run `node crates/gateway/test/computer-rollback.mjs PATH_TO_PREVIOUS_WRANGLER_TOML` against the built revisions. The drill kills each runtime before switching and tests two damaged copies of a pending stop. One loses a confirmed start, the other points to another tenant. Both must fail the offline scan, reject replacement and preserve the original balance. The healthy copy checks the previous reader, a later wallet grant, and that the dashboard lists a request that the previous Worker wrote. The drill removes its temporary state on exit.
- Build the previous Core at `01eedd5d383cca43dbb04fd3a28e44da8adfaf90` the same way, and run `node crates/gateway/test/computer-switch.mjs PATH_TO_PREVIOUS_WRANGLER_TOML`. In one of two accounts a member's Stop waits behind 305 overdue jobs. Both guards refuse only that account, and the previous Core alone, in a copy, writes the receipt of a job that ended three seconds later first. The drill then follows the steps above. A start after the online guard fails the offline scan. Under the previous Core, jobs whose IDs run against their ends settle, and the drill returns with one job still running. Every receipt fits one clock for the owner and the member, each job settles once for its own seconds, and the wallet pays exactly that. The drill does this three times, in both accounts.

## Release holds

A synthetic guest cannot establish real network isolation, capacity, supplier rights or a bill. No supplier qualified. Before provisioning, Engineering needs a private Worker and Web target, isolated SQLite namespaces, authenticated service binding, synthetic identities and scoped keys, alarm access, redacted logs and a restore point. No deployment is part of these checks.

A real test also needs separate permission, an existing eligible funded test account, documented rights, region, hard quotas, spare capacity, vendor rates, idempotent allocation, inventory and stop evidence, a kill switch and itemized billing. Verify two isolated tenants, guest credential exclusion, egress enforcement, teardown and final inventory. Stop on isolation failure, missing confirmation or unexplained cost. Keep sales, production and live liability decisions held.
