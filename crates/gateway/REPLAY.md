# Replay against an independent ledger

`replay/replay.mjs` plays simulated customers against the built Worker in `wrangler dev --local`. For each answer it works out alone what the receipt, the balance or the refusal must be, to the picodollar. At the end it reads every account's SQLite file and compares each stored row. One difference fails the run.

`replay/planted.mjs` checks the replay itself. It puts accounting errors into a copy of the Worker, one at a time, and each one must fail the replay.

Everything runs on one machine with a simulated supplier. No account, network, model or money is involved.

## Run it

Build the Worker first, as `scripts/check.sh` does.

```sh
node replay/replay.mjs                                  # 4,000 requests, about a minute
node replay/replay.mjs --requests 1000000 --shards 8 --lease-ms 8000   # the whole replay, 24 minutes on 16 shared cores
node replay/planted.mjs                                 # builds the copy, then tries 24 errors
node replay/replay.mjs --late --shards 1                # one account for each operation that is held past its lease
```

The last line says `PASS` or `FAIL`. `target/replay/report.json` has the counts, the first differences, the cases that this run did not reach, and `trace`, a hash of the input. Two builds that print the same `trace` got the same customers. `--build DIR` chooses the build to test, so one checkout can replay an earlier Worker. `--seed` makes other customers.

A run of 100,000 requests or more also fails if it did not reach every case in `WANTED` at the top of `replay.mjs`.

Set `--state` to a folder in memory, such as `/dev/shm/replay`, for a large run. Each request opens several local connections. If the report has `standstills in ms`, the machine stopped answering, and the differences after that moment prove nothing. The usual cause is a full connection table: look for `nf_conntrack: table full` in `dmesg` and raise `net.netfilter.nf_conntrack_max`.

A machine that shares its cores or has a slow disk can also stop for a few seconds. A healthy request then loses its lease of 3 seconds, and Core rightly treats it as dead. An alarm may already have given the hold back or marked it pending. The replay accepts this only from a request that took at least as long as a lease, by the client's clock, and it compares the whole reply. What the last supplier did decides which reply is right:

| The last supplier | The only right reply |
| --- | --- |
| refused, or none was asked | `409` with `{"error":"stale_lease","detail":""}` |
| gave no clear answer, or none within 10 seconds | `502` with the stored `pending` status |
| sent a stream | that `200` stream, which starts with `accepted` and ends with `stopped`, reason `lease_lost`. If the stream had to end as `pending` anyway, it can also end with the stored `pending` status |

A client that left sees no reply and can't say how long its request took. The Worker must then tell Core, with an `abandon`, unless Core refuses a renewal first. The replay accepts a lost lease only if the account object saw one of the two after the lease had ended. If neither came, the Worker forgot the client, and that is a difference.

The replay then works out the hold, balance and rows that must follow, and counts the request as `lease lost on a slow machine`.

`--late` makes this happen in each operation, once before the alarm and once after it, with one account for each case. Each account also sends the credits, and for a burst the chats, that its case needs, and a healthy request after it. Core still takes an `abandon` before the alarm, so that request must end as if it was in time. One more account has a client that just leaves. The account object reports what it held: the operation, the attempt, the stored state, and whether the alarm had ended the request. Before the alarm, `crash.js` keeps the alarm waiting. After it, the operation waits for that alarm, but for a minute at most. If no alarm came, the account object reports that, and the run fails. The report has one line for each account in `count.held`. If the machine stood still before a request came as far as its operation, the run fails with `lost before its hold` and proves nothing. `test/late-replay.mjs` then repeats it up to two times. It also runs `--late --wrong-replies`, where the client gets a wrong reply to each lost lease while Core and its store stay right. Every account that gets such a reply must then differ in it and in nothing else. With `--late --missing-abandon`, no `abandon` of a client that left arrives, and each of those accounts must differ.

For a large run, use one shard for every two cores and `--lease-ms 8000`. This changes how long Core waits for a dead request. It changes no check. Keep it below 9,000, because Core gives up on a silent supplier after 10 seconds.

## Who owns what

| Part | Owner | It never |
| --- | --- | --- |
| Which customers ask what, and where things break | `trace.mjs`, from the seed alone | reads an answer |
| What each supplier did and reports later | the simulated supplier, told by the trace | knows a price |
| Balances, holds, charges, prices, bands, refusals | `oracle.mjs`, in whole picodollars | imports code or a constant from Core |
| The order of requests that race | Core, by the sequence on its receipts | decides an amount |
| Which operation came after its lease ended | Core, by the attempts it stored, which the supplier's log must confirm | decides an amount |
| Comparing the two | `life.mjs` for answers, `replay.mjs` for stored rows | corrects either side |

The oracle's prices come from the approved price list `2026-12-18`, typed in again by hand. It uses `BigInt` only. A race has no order until Core answers, so the replay takes the order from the receipts and then checks that each amount fits it. A refusal in a race must have been right at some moment of that race.

## What the customers do

A request counts once, however often it is sent. Eight kinds of customer share the requests: steady ones, ones that run out of money, small plans that burst, small plans that burst without money, racing ones, very large balances past 2^53 picodollars, metered holds, and computers.

- **Endings.** The supplier answers, refuses, reroutes, breaks off, reports no usage, reports it twice, reports too much, names another model or stalls past the lease. The client leaves or cancels.
- **Crashes.** `crash.js` resets the account object before an operation, after its writes and before the commit, or right after its first commit. It does so in each of twelve operations. Each group of customers also loses power twice, by SIGKILL, with requests before the supplier, in the stream and inside a transaction.
- **Retries and races.** The same request again, a changed request under the same ID, up to eight copies at once, and up to eight different requests at once on one balance.
- **Rounding.** Token lines are exact at these prices. Machine seconds round down, and the replay counts how often a line really did.

## What it does not cover

- A real supplier, a real network, and Cloudflare's own storage, placement and limits.
- Snapshots, forks, kept machines and lost stops of computers. `test/computers.mjs` has those.
- Teams with several members and their own caps. `test/members.mjs` has those.
- Corrections, which only the native ledger in `src/ledger.rs` has.
- A crash inside the pot that lends burst capacity.
- A change of prices. There is one price version.
- Data from an older Worker. Every account starts empty. `test/denied-rollback.mjs` has denials from before an upgrade.

## Errors it must catch

`planted.mjs` lists each one with its change to the source, and replays 8,000 requests against it. A change that no longer fits the source stops the check with the text it expected, so adapt it when you change that code. A run that did not finish, or that ran while the machine stood still, never counts as a catch. It is repeated up to two times.

When you add a rule about money, add an error that breaks it.
