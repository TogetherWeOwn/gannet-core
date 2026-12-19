# GN02 M7 billing verification

The scenario uses synthetic USD only. The private [receiver](../../crates/gateway/src/stripe.rs) accepts signed fictional Stripe snapshots through an in-process service binding. No external delivery is configured. No checkout calls a processor. The server requires synthetic mode, a private owner signing key different from the system signing key, and a provisioned fictional account. The shared seat pool starts empty.

See the [private paired procedure](stripe.md) for controlled API records, signature checks and linked storage recovery.

## Checks on a changed revision

The existing private workflow runs both jobs. The commands below identify the checks in that workflow.

| Job | Commands | Evidence |
| --- | --- | --- |
| gannet-core-check | `scripts/check.sh` includes `cargo test --locked` | `t2_shared_numbers` and `t8_billing`, plus previous contracts, access recovery and mutations |
| gannet-gateway-check | `crates/gateway/scripts/check.sh` builds both Workers and runs `node test/stripe.mjs` followed by `node test/run.mjs` | `t8_billing` uses the real local Worker and SQLite binding in the hosted runner. A failure reports the first mismatch. Successful tier comparisons print gross, fees, net and balances. |
| Paired Web | `npm run check` and `npm test` on Boat | Owner forms, signed transport, exact amounts and browser snapshots. Both repositories check [the same owner quote](owner.json). |

[Commerce cases](../../crates/gateway/test/billing.mjs) use [signed inputs](commerce.jsonl) from the private CommerceProof capture. The source inputs digest is `2e11f1952f1461ef2e293969d09eea8aca00ab946a8037af6b073f830f7e26dc` and the independent expectations digest is `7a5dee5e29c72c2e19ba3de15ff3532264e295afe118c9d0176f6d536eff5ce8`. The test checks the canonical fixture HMAC before translating packets. The public example vector never authenticates the Worker. An ephemeral key signs each normalized event. The owner key cannot sign confirmations.

## Expected observations

- The final seat has one winner and one invoice. Two concurrent deliveries post one allowance. A lost acknowledgement followed by restart and either delivery ID leaves the same credit. Stale state, changed amount, wrong tenant and altered signature cannot grant funds.
- The six plans add half a seat's monthly allowance at half term after payment. A failed addition grants nothing. Cancellation consumes no wallet credit. An extra ten default hours leave $203 of $204. The last invoice replay still leaves $203.
- $200 and $10,000 add $204 and $12,500. The first $193.90 remains pending until settlement. Gross less fees and refunds equals net. An unused $200 return removes $204 and leaves negative $6.10 net. An early refund blocks spending until matched. A partial return after consumption and a late paid seat enter review.
- The owner confirms the amount due, the credit applied, the grant and the reclaim. With 1,296,264,000 ms left on two $100 seats, removing one shows a $50.01 future invoice credit. Ten seconds later it is $50.00. Confirming the older amount, or omitting it as an older client does, returns 409 and changes nothing. A new quote records exactly $50.00.
- The upgrade fixture has $5 monthly remaining and $15 in the wallet. Half time remaining gives $5 against $100. Only payment replaces the remaining allowance with $105. Reloads use the strict threshold, UTC month, gross principal cap and suspension on the third distinct decline.
- 922 spent $10,000 top-ups have a gross of $9,220,000. The 923rd and later ones each post once, and the gross, fees, refunds, net and suspense stay exact above $9,223,372.036854775807. That is the limit of one amount. It still applies to every payment, grant and balance.
- T2 prices 1,000 calls at $0.76, one cache read at $0.000000004800 and 82 default hours after $12 of model use against $20 plus $1. The ledger leaves $0.80. It checks overflow, maximum hold release, correction links and replay.

## Storage and recovery

Inside one account transaction the Worker stores the billing snapshot, reference for each revision, spend cutoff, plan change and exact ledger deltas. A space in the adjustment key excludes collisions with client event keys. The gateway keeps the shared capacity claim until an equal or newer account revision reconciles it. A timeout alone never gives that unit to someone else. A checkout that the account refuses releases the seat it reserved. If the answer or the release is lost, the pool's alarm asks the account to close that checkout after 30 seconds, and keeps asking. The account either shows that it committed the order, or commits an empty revision that refuses it for good. Only that answer frees the seat. The account records the reference `seats` with the attempt number, and an account without a managed plan becomes `2+billing-v1`.

Each account and the seat pool have one writer. An object claims its store when it starts, and each of its changes compares the claim first. A Worker that was replaced can still run, and a call that began before the switch can reach it. This build then answers 503 `stale_writer` and stores nothing. An earlier Worker does not know the claim. Triggers refuse its first billing record for any account. In a managed account they also refuse every change of money, access, computers and calls. The tables of the seat pool have new names, and views hold the old ones, so an earlier Worker cannot change the seats, the limit or the pause. It answers 500 or 503. It can still read, and repeat the answer to something that is recorded already.

Unmanaged schema 2 accounts still work under the previous Worker. A managed account marks itself `2+billing-v1` until the first private processor registration advances it to `2+billing-v7`. It is `2+billing-v8` while something that was said about a refund is still open, and returns to `2+billing-v7` once that refund is settled. New spending stops for as long. Earlier builds wrote `2+billing-v2` or `2+billing-v5` for such an account, and `2+billing-v3`, `2+billing-v4` or `2+billing-v6` for an open refund. This build reads those markers and writes its own with the next change. It stops at once for the last three, and for an account of the first two with a failed or canceled refund that was recorded without a movement. Earlier builds took nulls for proof that no money moved, some of them only together with the word `canceled`. Such an account stays stopped until a notice proves both transactions. A Worker that does not know a marker refuses the account. Do not remove it. A marker from a later release returns 503 `schema_mismatch` before any other billing row is read, so that release can change its tables. The hosted drill saves a pre-billing copy, posts a payment, checks downgrade refusal, restores the copy, replays the payment twice, damages only the copied checkpoint and checks refusal. It removes the scratch copy and resumes the intact writer. No native paired schema changed. The previous rc.4 receipt reader and the native paired rollback checks remain in the base suite.

## Read the processor again

The processor repeats a refused notice for up to three days and lists its events for 30 days. After that, proof that comes later has no notice. The signed system call `billing/recheck` with `{"key":"ORDER"}` then reads the returns of that order. The key is its whole input, so the caller can claim nothing. The charge, its refunds and their balance transactions take the same way as after a notice, with the same checks. Each answer about a refund is stored before the next record is read, here and for a notice. A later answer, a failed read or a restart cannot take it back.

- 200 means that the account agrees with the records. The reference is `event recheck_` with the ID of the charge or of the refund. The same result counts once.
- 409 `reconcile_purchase` means that proof is still missing. The account stays stopped. Open the refund at the processor and look for its `balance_transaction` and `failure_balance_transaction`. Both have to be named and complete.
- 503 `retry_delivery` means that a record could not be read. Send the call again.

It never grants a payment. Nothing schedules this call.

While an order is under review, its invoice in the owner view has the amount in `disputed`, and `billing/report` adds these amounts up. The dashboard and the computers view show 0 as spendable while billing stops new spend. Receipts keep the balance of the ledger.

## Roll back

No earlier Worker can take over while an account has billing records. Such an account answers 409 `unsafe_downgrade`, and it stays closed to every earlier Worker.

`5e3aa46145d0d6cc1a0f3379438a62ac47ff7b75` is the only earlier build that keeps every billing record. It does not know the claim. A process of it that was retired sends the same statements as one that may serve, so a store that is open to one is open to both. If this build handed an account over, nothing in that account could end the writes of a retired process after the return.

If somebody starts 5e3aa46 anyway, it can read. It changes nothing in an account with billing records that this build has opened, and nothing in the seat pool. Start this build again. Callers and the processor send the refused work again, and it counts once.

This build takes an account over with its first call there. After an upgrade from 5e3aa46, send `ledger/state` to every account and `capacity/inventory` with the seat limit to the pool. Until then a process of 5e3aa46 that still runs can write to that account. These calls cannot prove that no account was missed.

A rollback with billing records needs an approved successor of 5e3aa46 that can be retired. It would ask one place, such as the seat pool, for a short permit, compare that permit in the transaction of each change, and stop when it ends. This build would need the other half.

The Worker from before billing may serve while no account has billing records.

1. Send `capacity/pause` with `{"paused":true}` to the pool `billing`. New seat checkouts then get 409 `no_capacity`. Everything else goes on. The reply has the number of open checkouts. Send it again until that is 0. A checkout stays open for as long as its account does not answer, so waiting alone proves nothing.
2. Stop all traffic to the Worker. List the stored accounts. Send `capacity/guard` to the pools `billing` and `burst`, and `downgrade/check` to every account. Continue only if each of them answers 200. Never delete a reservation or a record to get a 200.
3. Replace the Worker. Keep every account and pool together. The pool stays paused. Resume it with `{"paused":false}` after the next upgrade.

## Limits of this evidence

The simulated cycle lasts 30 days. A checkout hold is valid for 30 minutes. Seat bills and reclaims round up to cents, grants and offsets down. The bonus rate rounds to one tenth of a percent before multiplication. The per-payment ceiling is $10,000. A full wallet reversal requires no intervening wallet consumption or active hold. A return that no refund explains yet freezes new spend. If that refund then fails, the freeze ends once every answer within one notice agrees and repeats what earlier notices said. Those answers are the notice, the charge, each read of the refund's own record, the processor's complete list and both balance transactions. The processor's balance is asked for every refund that failed, and each movement that it shows counts as named. A refund that is called failed or canceled, with nulls in its records and an empty balance, can mean that no money moved. It looks the same while the debit is still out and nothing shows it yet. No published field tells the two apart, so the freeze stays until both transactions are proven. Neither the word canceled, nor time, nor repeated nulls end it. A refund that truly never took any money therefore holds its account for good, until the processor publishes something that proves it. An earlier name gives way only if its own complete record names another owner and the record of that owner names the transaction too. An unfamiliar source or type proves no other owner, and neither does a record that is missing or cannot be read. If two names stand for the same movement, the freeze stays, also when one pair is already recorded. Once one of them is proven to belong elsewhere, the record keeps or takes the other pair, without a new credit. A failure that was recorded without a movement is checked again with every later notice of its order. Nothing asks the processor by itself between two notices, so an account can wait although the processor already shows the answer. Then use `billing/recheck`. A smaller total alone never ends the freeze. An order that other refunds still reduce stays in review. An account is closed to an earlier Worker from the first call of this build there. 5e3aa46 can still write to one that this build has never opened, and hold credit of an account without billing records. An answer of the processor is lost if the process ends before it is stored, and nothing else was read by then. Net and suspense travel as signed picodollar strings. The invoice snapshot grows with the test account's history. Production retention, risk ceilings, pooled usage attribution, billing anchors and review policy remain open.

Use the signed test paths only through an isolated service binding. `POST /system/billing/owner` checks current membership and role. `POST /system/billing/event` accepts only normalized fixtures for that account. The signed `billing/report` gives the internal cash totals. A scheduler or test driver must explicitly send trigger and boundary events. There is no live automation. The inventory fixture models a seat count, with real qualification held. A deployed paired browser, remote signature verification, subscription operations and processor reconciliation still need a separately confirmed sandbox.
