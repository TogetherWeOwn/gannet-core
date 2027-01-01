# Replay against an independent ledger

`replay/replay.mjs` plays simulated customers against the built Worker in `wrangler dev --local`. For each answer it works out alone what the receipt, the balance or the refusal must be, to the picodollar. At the end it reads every account's SQLite file and compares each stored row. One difference fails the run.

`replay/planted.mjs` checks the replay itself. It puts accounting errors into a copy of the Worker, one at a time, and each one must fail the replay. Billing-stop mutations must fail `test/billing-stop.mjs` instead.

Everything runs on one machine with a simulated supplier. No account, network, model or money is involved.

## Run it

Build the Worker first, as `scripts/check.sh` does.

```sh
node replay/replay.mjs                                  # 4,000 requests, about a minute
node replay/replay.mjs --requests 1000000 --shards 8 --lease-ms 8000   # the whole replay, 24 minutes on 16 shared cores
node replay/planted.mjs                                 # builds the copy, then tries 37 errors
node replay/replay.mjs --late --shards 1                # one account for each operation that is held past its lease
node replay/replay.mjs --slow --shards 1                # the same for a Worker that is slow itself: this must fail
```

The last line says `PASS` or `FAIL`. `target/replay/report.json` has the counts, the first differences, the cases that this run did not reach, and `trace`, a hash of the input. Two builds that print the same `trace` got the same customers. `--build DIR` chooses the build to test, so one checkout can replay an earlier Worker. `--seed` makes other customers.

A run of 100,000 requests or more also fails if it did not reach every case in `WANTED` at the top of `replay.mjs`.

Set `--state` to a folder in memory, such as `/dev/shm/replay`, for a large run. Each request opens several local connections. If the report has `standstills in ms`, the machine stopped answering, and the differences after that moment prove nothing. The usual cause is a full connection table: look for `nf_conntrack: table full` in `dmesg` and raise `net.netfilter.nf_conntrack_max`.

A machine that shares its cores or has a slow disk can also stop for a few seconds. A healthy request then loses its lease of 3 seconds, and Core rightly treats it as dead. An alarm may already have given the hold back or marked it pending. A slow Worker loses its lease as well, and that is an error. So the time that a request took proves nothing, and neither does an operation that came late. The replay needs proof for each request:

- The account object names the first operation that came after this lease had ended, and when it was over.
- Every 25 ms the replay sends a request that does nothing, `/beat`, and keeps when it was sent and answered. That is how long the machine needed for one request at that moment. No limit divides a busy machine from one that stands still: under load `/beat` often takes more than 400 ms.
- `proof.mjs` then follows a correct writer through those times. It knows how many calls that writer makes before this operation, and allows two empty requests, one after the other, for each. It adds only what this writer really had to wait for: the supplier, a client that had not left yet, a hold of `--late`, or the second before a renewal if the operation is a `renew`. That second starts again when an attempt is sent and with its first answer. Before the first renewal, it also adds the time that each supplier took to answer, but not the time by which a slow Worker sent the attempt late. An answer no longer counts once a `/beat` that began after the second was over has its reply: a correct writer had sent the renewal by then.

If the correct writer also ends after the lease, the machine is the reason. If it ends within the lease, the Worker is to blame. The replay then reports `lost lease`, and compares the request as on any other machine. So a stop at another time excuses nothing, and neither does one that a correct Worker would have survived. An `abandon` for a client that left gets no second for a renewal, because it does not wait for one. `test/lease-proof.mjs` has these cases with exact times.

With the proof, it compares the whole reply. What the last supplier did decides which reply is right:

| The last supplier | The only right reply |
| --- | --- |
| refused, or none was asked | `409` with `{"error":"stale_lease","detail":""}` |
| gave no clear answer, or none within 10 seconds | `502` with the stored `pending` status |
| sent a stream | that `200` stream, which starts with `accepted` and ends with `stopped`, reason `lease_lost`. If the stream had to end as `pending` anyway, it can also end with the stored `pending` status. If the lease ended before the stream began, only its end |

No `accepted`, chunk or tool call may carry a time after the end of the lease that the account object stored. The client must not see output of a request that Core can't settle any more.

A client that left sees no reply. The Worker must then tell Core, with an `abandon`, unless Core refuses a renewal first. The replay accepts a lost lease only if one of the two came, and with the same proof. If neither came, the Worker forgot the client, and that is a difference.

The replay then works out the hold, balance and rows that must follow, and counts the request as `lease lost on a slow machine`.

`--late` makes this happen in each operation, once before the alarm and once after it, with one account for each case. Each account also sends the credits, and for a burst the chats, that its case needs, and a healthy request after it. Core still takes an `abandon` before the alarm, so that request must end as if it was in time. One more account has a client that just leaves. The account object reports what it held: the operation, the attempt, the stored state, and whether the alarm had ended the request. Before the alarm, `crash.js` keeps the alarm waiting. After it, the operation waits for that alarm, but for a minute at most. If no alarm came, the account object reports that, and the run fails. The report has one line for each account in `count.held`. If the machine stood still before a request came as far as its operation, the run fails with `lost before its hold` and proves nothing. `test/late-replay.mjs` then repeats it up to two times. It also runs `--late --wrong-replies`, where the client gets a wrong reply to each lost lease while Core and its store stay right. Every account that gets such a reply must then differ in it and in nothing else. With `--late --missing-abandon`, no `abandon` of a client that left arrives, and each of those accounts must differ.

`--slow` has one account for each operation that can lose a lease, and the Worker waits 3.5 seconds before it. Each account must differ. `--stop MS` freezes the whole runtime for so long, again and again, with 1.5 seconds between two stops, or 4 with `--slow`. `test/late-replay.mjs` runs both sides: with stops of 1.7 seconds each slow account must still differ, and with stops of 3.5 seconds a correct Worker loses leases and nothing may differ.

For a large run, use one shard for every two cores and `--lease-ms 8000`. This changes how long Core waits for a dead request. It changes no check. Keep it below 9,000, because Core gives up on a silent supplier after 10 seconds.

## Who owns what

| Part | Owner | It never |
| --- | --- | --- |
| Which customers ask what, and where things break | `trace.mjs`, from the seed alone | reads an answer |
| What each supplier did and reports later | the simulated supplier, told by the trace | knows a price |
| Balances, holds, charges, prices, bands, refusals | `oracle.mjs`, in whole picodollars | imports code or a constant from Core |
| The order of requests that race | Core, by the sequence on its receipts | decides an amount |
| Which operation came after its lease ended | Core, by the attempts it stored, which the supplier's log must confirm | decides an amount |
| Whether the machine is why it came late | `proof.mjs`, from the times of `/beat`, which `crash.js` answers without the Worker | takes the Worker's own time as an excuse |
| Comparing the two | `life.mjs` for answers, `replay.mjs` for stored rows | corrects either side |

The oracle's prices come from the approved price list `2026-12-18`, typed in again by hand. It uses `BigInt` only. A race has no order until Core answers, so the replay takes the order from the receipts and then checks that each amount fits it. A refusal in a race must have been right at some moment of that race.

## What the customers do

A request counts once, however often it is sent. Eight kinds of customer share the requests: steady ones, ones that run out of money, small plans that burst, small plans that burst without money, racing ones, very large balances past 2^53 picodollars, metered holds, and computers.

- **Endings.** The supplier answers, refuses, reroutes, breaks off, reports no usage, reports it twice, reports too much, names another model or stalls past the lease, half of the time before its stream and half before its usage. The client leaves or cancels.
- **Crashes.** `crash.js` resets the account object before an operation, after its writes and before the commit, or right after its first commit. It does so in each of twelve operations. Each group of customers also loses power twice, by SIGKILL, with requests before the supplier, in the stream and inside a transaction.
- **Retries and races.** The same request again, a changed request under the same ID, up to eight copies at once, and up to eight different requests at once on one balance.
- **Rounding.** Token lines are exact at these prices. Machine seconds round down, and the replay counts how often a line really did.

## What it does not cover

- A real supplier, a real network, and Cloudflare's own storage, placement and limits.
- Snapshots, forks, kept machines and lost stops of computers. `test/computers.mjs` has those.
- An account that billing stops. `test/billing-stop.mjs` has one.
- Teams with several members and their own caps. `test/members.mjs` has those.
- Corrections, which only the native ledger in `src/ledger.rs` has.
- A slow Worker at a moment when a correct one would have lost its lease as well. The two look the same there.
- A slow Worker on a machine that is slow all through the lease. `proof.mjs` allows more time than a correct Worker needs, so that a busy machine does not make it blame a healthy one. It allows two `/beat` times for each call of the writer. So a delay can hide although a correct Worker would have kept its lease, and the limit falls with the number of calls. With a lease of 3 seconds, a slow first refusal can hide if each `/beat` takes about half a second, a second refusal at about 250 ms, and a `release` after two refusals at about 200 ms. These are examples: the limit also depends on when the slow answers come. A healthy run without a lost lease therefore does not prove that nothing hides on that machine. A quiet machine shows such a delay.
- A slow Worker on a machine that stops once for almost the whole lease, even if each `/beat` before and after is fast. If the stop starts within roughly a quarter of a second after the writer's last call and lasts almost until the lease ends, a delay can hide although a correct Worker would have kept its lease. This window is approximate and varies by operation: it is shorter for a first refusal than for a `release` after two. A quiet machine shows such a delay.
- A missed renewal, if a refusal or another first answer comes at about the time when the renewal was due, and the machine then stops until the lease has ended. A correct writer that hears the answer first does not renew either, and `/beat` can't show which came first. The doubt begins when the renewal is due, a second after the last renewal, or after the first attempt was sent if there was none. How long it lasts depends on when the stop begins:

  | The machine stops | Operation | Last answer that excuses a missed renewal |
  | --- | --- | --- |
  | later, after the writer's next calls | any, but not a `renew` if there was no renewal yet | 53 to 77 ms after the due time |
  | right after the answer | `attempt/refused`, `settle`, `abandon`, and a `renew` after an earlier renewal | 76 to 100 ms |
  | right after the answer | `attempt`, `release` | 126 to 150 ms |
  | later | `renew`, if there was no renewal yet | 143 to 167 ms with one attempt, 293 to 317 ms with two |
  | right after the answer | `renew`, if there was no renewal yet | 166 to 190 ms with one attempt, 316 to 340 ms with two |

  A later stop leaves three `/beat`, one after the other: two for the call before that second and one after it. If the stop begins right after the answer, one more counts, because the renewal may have been sent and not stored. An `attempt` or a `release` comes after two calls, because the refusal is stored first, so two more count. Before the first renewal, the second of a `renew` starts only after all calls since `reserve`: two for one attempt, five for two. That adds 90 or 240 ms here. With two attempts, it is the first answer that comes late, and the second supplier is asked at once. `test/lease-proof.mjs` has these numbers. They assume one `/beat` every 25 ms with a reply in 3 ms, a stop that lasts until the lease has ended, and a first attempt that was sent 10 ms after the lease began. The range comes from the moment at which a `/beat` is sent. Slower replies make the doubt longer. This doubt is about a single renewal. It does not need a stop that lasts almost the whole lease, as the case above does.
- A missed first renewal, if the machine stops before it was due and until the lease has ended. A healthy writer that waits for a slow supplier can't renew then either. A stop that begins shortly after the due time leaves the same doubt. If the supplier answers during that stop, the time of the answer does not matter, only the time when the stop begins. The latest stop that excuses the missed renewal begins 77 to 101 ms after the due time for `attempt/refused`, `settle` and `abandon`, and 127 to 151 ms after it for `attempt` and `release`. For a `renew`, it begins 167 to 191 ms after the due time with one attempt, and 317 to 341 ms with two. These numbers have the same assumptions as the table above, which is for an answer that comes before the stop. A supplier that takes almost a second and a stop right after its refusal bring the real Worker there. The replay's own suppliers answer at once or stall past the lease, so its usual runs do not.
- A machine that drops single connections. The Worker then waits 3 seconds or more for one of them, while `/beat` gets its answer. The replay reports `lost lease`, although the Worker is right. If `dmesg` says `nf_conntrack: table full`, run fewer replays at once and try again.
- A stop of the replay's own process. It is also the supplier and the client, so its stop counts as one of the machine.
- A Worker that blocks the whole runtime, as in an endless loop. `/beat` then gets no answer either, so this looks like a machine that stands still.
- A delay that costs no lease. A `settle` that is 4 seconds late still settles, because the stream keeps its lease. So does an `abandon` that comes before the alarm.
- A crash inside the pot that lends burst capacity.
- A change of prices. There is one price version.
- Data from an older Worker. Every account starts empty. `test/denied-rollback.mjs` has denials from before an upgrade.

## Errors it must catch

`planted.mjs` lists each one with its change to the source, and replays 8,000 requests against it, or runs the billing-stop drill for billing-stop mutations. A change that no longer fits the source stops the check with the text it expected, so adapt it when you change that code. A run does not count as a catch if it did not finish, if a completed step left a failed reply unread, or if the machine stood still. On a completed run with no unread failed replies, one difference counts even during a standstill: a receipt with the right event, status and lines but the wrong total, because a standstill cannot change a sum. Any other such run is repeated up to two times, after the other cases of the shard. If all three tries stalled and each showed only an inconclusive difference or a stopped driver, the check warns that the case was `not measured` and fails. Every planted error needs a confirmed catch. A try without any difference is a miss, also on a machine that stood still. The replay without an error must still end without a difference in one of its tries. `--first` stops at the first difference and excuses the unread replies of steps still in progress. That run still fails because of its difference, and it can count as a catch. `--shard 2/5` tries the second of every five cases. Each shard also replays without an error first, because it has its own build and machine.

When you add a rule about money, add an error that breaks it.
