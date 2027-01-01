---
name: verify-ledger-order
description: Check with TLA+ that no order of requests, retries, crashes, lost leases, late suppliers and reconciliation can lose or double money in the Gannet account object. Use it when you change reserve, attempt, settle, release, abandon, renew, the recovery alarm, reconciliation, the ledger's inserts, the billing stop, or the order in which the Worker calls them.
---

# Verify the order of the ledger's steps

A chat request passes through about ten small transactions in the account object, with a supplier call between them. Tests and the replay in `crates/gateway/REPLAY.md` try many orders. This model tries all of them, for two requests that share one balance.

TLA+ fits because the question is about order: a crash between two writes, a lease that ends while the Worker still runs, a supplier that starts late. It says nothing about amounts. The replay checks those to the picodollar.

## Run it

You need Node 24 and Java 11 or later. The first run downloads TLC 1.7.4 and checks its SHA-256.

```sh
node .claude/skills/verify-ledger-order/check.mjs
```

It takes about a minute and prints one line for each check. It exits 0 only if all three hold:

1. The code that the model describes has not changed since someone last compared the two.
2. Every property holds in every state of the model.
3. Each of nineteen mistakes, put into the model one at a time, breaks its property.

Read each result with the pstack skill `/statechart`. It draws how a request moves between its states, and it tells a failure as its shortest path in plain words.

## The properties

| Property | In plain words | If it fails |
| --- | --- | --- |
| `MoneyIsConserved` | Credit equals what is spendable, reserved and charged. | A customer loses money or gets some for free. |
| `NeverOverspent` | The spendable balance is never below zero. | Gannet pays for work the customer cannot pay. |
| `OneResolution` | A hold ends once, by a settlement or by a release. | A request is charged twice, or charged and returned. |
| `ChargedForWork` | A charge is exactly the usage that a supplier completed. | A customer pays for work nobody did. |
| `ReleasedMeansNoWork` | A returned hold means that no supplier worked and none still can. | Gannet pays the supplier and the customer pays nothing. |
| `RowsAgree` | The request row and the ledger say the same. | A charged request looks open and is resolved again. |
| `AnswerNeverChanges` | After a final answer, every repeat gets the same one. For a denial from an older Worker this holds at the same price. | A client reads a denial as a rate limit or a conflict and acts on it. |
| `StoppedStartsNothing` | While billing stops the account, no new request gets a hold or a denial. | Gannet pays a supplier for a customer who has not paid. |
| `NothingIsStranded` | A request whose Worker died does not stay active for ever. | A hold blocks the customer's money and stream slot. |

## What the model covers

`covered.json` records a hash of each function below, as it was when someone last compared it with the model.

| Action in `Ledger.tla` | Code |
| --- | --- |
| `Reserve` | `account.rs`: `"reserve"`, `reserve`, `denied_fingerprint`. `ledger.rs`: `hold`, `insert`, `prior` |
| `Attempt`, `Refused`, `Unsent` | `account.rs`: `"attempt"`, `"attempt/refused"`, `live`. `lib.rs`: `chat`, `refused` |
| `Call`, `Hear` | `lib.rs`: `chat`. `relay.rs`: `run`, `pump` |
| `Release` | `lib.rs`: `chat`, `spend_pot`. `account.rs`: `"release"`, `release_unstarted`, `all_refused`. `ledger.rs`: `release`, `find_hold` |
| `Settle`, `SettleCancelled`, `SettleTimedOut`, `LateSettle` | `account.rs`: `"settle"`, `live`. `ledger.rs`: `settle_with_fee`, `find_hold`, `resolution` |
| `Abandon` | `lib.rs`: `uncertain`. `relay.rs`: `run`. `account.rs`: `"abandon"`, `to_pending`. `ledger.rs`: `mark_pending`, `find_hold` |
| `Expire`, `Recover` | `lib.rs`: `keep_lease`. `relay.rs`: `renew`. `account.rs`: `"renew"`, `alarm`, `arm`, `recover_expired` |
| `AskSupplier`, `Apply` | `lib.rs`: `reconcile`. `account.rs`: `"reconcile/apply"`, `reconcile` |
| `Billing` | `billing.rs`: `check_spend`, which `insert` asks before a new hold or denial. `attempt` does not ask, so a request that has its hold goes on |
| One action is one step | `account.rs`: `tx`, `transaction`. `writer.rs`: `change`, which runs the whole change of `tx` in one `transaction` and refuses it there if this object no longer holds its claim |

The model starts with any of the requests already denied by an older Worker, which stored no question for the ID. Another question may then ask for the same ID.

Two reconciliations may overlap. Both hear the same, because a supplier's final answer about an attempt does not change. So the evidence stays in the model, and each of them may apply it at any later step.

Bounds: two requests, a credit of 3, prices of 1 and 2, usage from 0 to 3, two attempts for each request. `NothingIsStranded` uses one request.

Assumptions:

- `transactionSync` commits everything or nothing.
- A supplier that answers `not_started` never starts that attempt later. The simulated supplier keeps this promise. A real one must be asked.
- An active request has an alarm, and an alarm that is due runs at some time. `"reserve"` sets the alarm after its transaction, so the model takes for granted that the object does not die between the two. While this deployment may not write, or the balance differs from the rows, the alarm changes nothing and is set again. `NothingIsStranded` needs both to end at some time.

Not covered: what makes billing stop an account and which balance an answer then shows (`crates/gateway/test/billing-stop.mjs` checks the balance), the writer rules in `writer.rs` and `term.rs` beyond the one transaction of `change`, amounts and rounding, which purse pays, rate windows and bursts, the shared pot, the stream slots, who cancels and when, computers, `/v1/ledger/*`, members and caps, two objects for one account, an older Worker that runs again after a rollback, and the native ledger in `src/ledger.rs`.

## When the check fails

**The covered code changed.** `git log -1 -- .claude/skills/verify-ledger-order/covered.json` names the commit to compare with. Read what changed since then in each function that the check names, and find its action in `Ledger.tla`. Ask three things. Did a write move to another transaction? Did a condition for a write change? Did the Worker's calls change their order?

- If none did, record the code with `check.mjs --confirm` and commit `covered.json`.
- If one did, change the action first, so that the model does what the code now does. Run the check. Record the code only when the model describes it and passes.

**A property fails.** The line lists the actions of the shortest way there. The check stops at that line, because a later run of a model with this fault may have no end. Tell it with `/statechart`. Then decide:

- *A real bug:* every action on the path does what its code does. Write a failing test for the path in `crates/gateway/test`, and fix the code. Never weaken the property.
- *A modeling error:* some action does what its code cannot do. Correct the action and name the line of code that proves it.

**A mistake no longer breaks its property.** The model has lost that case. Restore it before you trust a pass.

After you change `check.mjs` or `covered.json`, run `node --test .claude/skills/verify-ledger-order/check.test.mjs`. It breaks the alarm and the transactions in a copy of the code, and expects the check to name each broken part. A stand-in for TLC then breaks a property, and the test expects no later run. It takes a few seconds and needs no Java.

After larger changes without a check, `/maintain-formal-verification-skill` brings the model back in line.
