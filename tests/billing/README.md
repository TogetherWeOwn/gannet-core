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

Unmanaged schema 2 accounts still work under the previous Worker. A managed account marks itself `2+billing-v1` until the first private processor registration advances it to `2+billing-v2`. It is `2+billing-v4` while something that was said about a refund is still open, and returns to `2+billing-v2` once that refund is recorded. New spending stops for as long. Earlier builds wrote `2+billing-v3` for an open refund and did not always stop. This build reads that marker, stops, and writes its own with the next change. A Worker that does not know a marker refuses the account. Do not remove it. A marker from a later release returns 503 `schema_mismatch` before any other billing row is read, so that release can change its tables. The hosted drill saves a pre-billing copy, posts a payment, checks downgrade refusal, restores the copy, replays the payment twice, damages only the copied checkpoint and checks refusal. It removes the scratch copy and resumes the intact writer. No native paired schema changed. The previous rc.4 receipt reader and the native paired rollback checks remain in the base suite.

## Roll back

The next Worker has to keep every billing record. [handoff.rs](../../crates/gateway/src/handoff.rs) lists the commits that do. Today that is only `d1dbcd0c1961dff9177ffa57585d330fecee7728`. Each release adds the one before it. For any other target an account with billing records answers 409 `unsafe_downgrade`. The Worker from before billing cannot read such an account. Earlier builds of M7 forget a recorded refund failure, forget what a refused notice said about a refund, or take too little for proof that no money moved. They cannot serve an account at `2+billing-v4` and answer 503 `schema_mismatch` for it.

The variable `HANDOFF` fences the stored objects. Its value is `{"id":"ID","target":"COMMIT"}`, with a new ID of 16 to 64 lowercase letters, digits and hyphens each time. A Worker that was started with it answers only the checks of step 4. It refuses everything else with 503 `handoff`, and the alarms of the accounts wait. Every passing check repeats the value.

1. Build the Worker at the target commit in a separate checkout.
2. Send `capacity/pause` with `{"paused":true}` to the pool `billing`. New seat checkouts then get 409 `no_capacity`. Everything else goes on. The reply has the number of open checkouts. Send it again until that is 0. A checkout stays open for as long as its account does not answer, so waiting alone proves nothing.
3. Start the current Worker again with `HANDOFF` for all traffic. The processor repeats a notice that gets 503.
4. Now list the stored accounts. Send `capacity/guard` to the pools `billing` and `burst`, and `downgrade/check` to every account. Continue only if each of them answers 200 with exactly this `handoff`. An answer without it, or with another one, is from a time when the object could still change.
5. If an answer is missing, refused or different, start the current Worker without `HANDOFF`. Settle the cause while it serves, then begin again at step 2 with a new ID. Never delete a reservation or a record to get a 200.
6. Replace the current Worker by the target, without `HANDOFF`. Keep every account and pool together. The target finds the pool still paused. Send `capacity/pause` with `{"paused":false}` to sell seats again.
7. To upgrade again, start this build without `HANDOFF`. It reads everything that the target stored, so no fence is needed.

The Worker from before billing passes these checks only while no account has billing records. It keeps the pause and cannot end it. Resume the pool after the next upgrade. That also starts the check of checkouts that a rollback without a pause left open.

## Limits of this evidence

The simulated cycle lasts 30 days. A checkout hold is valid for 30 minutes. Seat bills and reclaims round up to cents, grants and offsets down. The bonus rate rounds to one tenth of a percent before multiplication. The per-payment ceiling is $10,000. A full wallet reversal requires no intervening wallet consumption or active hold. A return that no refund explains yet freezes new spend. If that refund then fails, the freeze ends once every answer within one notice agrees and repeats what earlier notices said. Those answers are the notice, the charge, each read of the refund's own record, the processor's complete list and both balance transactions. If no transaction is named, the processor's balance must not show one for this refund either. An earlier transaction gives way only to a verified one, and only if its own complete record says that it is something else. A record that is missing or cannot be read says nothing. If the processor attributes two, or if a movement was named and every later answer is null, the freeze stays until the records are corrected. A failure that was recorded without a movement is checked again with every later notice of its order. If a movement then appears, new spend stops until both transactions are proven. The record is then completed, without a new credit. Nothing asks the processor between two notices. An account that an earlier build reopened too early therefore stays open until the next one. A smaller total alone never ends the freeze. An order that other refunds still reduce stays in review. Net and suspense travel as signed picodollar strings. The invoice snapshot grows with the test account's history. Production retention, risk ceilings, pooled usage attribution, billing anchors and review policy remain open.

Use the signed test paths only through an isolated service binding. `POST /system/billing/owner` checks current membership and role. `POST /system/billing/event` accepts only normalized fixtures for that account. The signed `billing/report` gives the internal cash totals. A scheduler or test driver must explicitly send trigger and boundary events. There is no live automation. The inventory fixture models a seat count, with real qualification held. A deployed paired browser, remote signature verification, subscription operations and processor reconciliation still need a separately confirmed sandbox.
