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

Each account and each pool has one writer. Every deployment gets a number in `WRITER_TERM`, higher than every one before. The object `term` among the pools keeps the current number and a record of each store that a deployment may write. The record is stored before the first write, so this list is complete. The first call of a higher number ends the one before. That one gets no grant any more, and every store in the list is closed to it. Only when each of them has confirmed is the new deployment ready. Until then it answers 503 `term_not_open` and changes nothing.

Ready is not open. Every number starts closed, and what was admitted under an earlier one does not count. Until each store was compared with books under this number, and the listing after that was complete, everyone gets 503 `not_migrated`.

Each change also compares the claim of its own object, in its own transaction. A Worker that was replaced, cut off or stopped for a while can still run. It answers 503 `term_ended` or `stale_writer` and stores nothing. No step waits for a time or compares clocks. A store that was granted keeps working while the object `term` does not answer. A store that was not answers 503 `term_unreachable`.

A store can be wrong and still agree with itself. An older copy of it does, and so does a store of which a row and the sum were changed together. An earlier Worker has not even left a record. So nothing that a store says about itself opens it. The signed call `term/adopt` is the only way to admit a store that has rows. It closes that one store under a new number, reads its books and compares them with the books that the operator sends. Only if they agree is this one closure of this one store admitted. Everything else stays as it was. A request that was late, a second call and a crash in the middle cannot change that. No call opens all stores at once.

An admission alone serves nobody. When a store gets its writer, it first reads its rows again, in the same transaction. As long as nobody has written there since the closure, they have to be the admitted books. Later they have to begin with the admitted entries, and the balance that is served has to be the sum of all of them. The sums also have to be the ones that its writers left. Each entry is added to them in the transaction that stores it, so a row that changed in any other way shows. A store that disagrees answers 409 `books_differ` and stores nothing. The older rows are read again with each adoption and each listing. In between, each balance is compared with the sums before it is served or spent, and every call checks the claim. That also holds for a read, and for an object that is loaded already. After a switch, a closure or a release it answers 503.

Triggers close a store to every earlier Worker. They refuse each change of money, access, plan, computers and calls in an account, with or without billing records. They refuse each change of the estimate, the loans and the proofs in the burst pool. The tables of the seat pool have new names, and views hold the old ones, so an earlier Worker cannot change the seats, the limit or the pause. It answers 500 or 503. It can still read, and repeat the answer to something that is recorded already. It can also still create an object that was not there. This build refuses that one with 409 `unregistered_store`.

Unmanaged schema 2 accounts work under the previous Worker again once they are released to it. A managed account marks itself `2+billing-v1` until the first private processor registration advances it to `2+billing-v7`. It is `2+billing-v8` while something that was said about a refund is still open, and returns to `2+billing-v7` once that refund is settled. New spending stops for as long. Earlier builds wrote `2+billing-v2` or `2+billing-v5` for such an account, and `2+billing-v3`, `2+billing-v4` or `2+billing-v6` for an open refund. This build reads those markers and writes its own with the next change. It stops at once for the last three, and for an account of the first two with a failed or canceled refund that was recorded without a movement. Earlier builds took nulls for proof that no money moved, some of them only together with the word `canceled`. Such an account stays stopped until a notice proves both transactions. A Worker that does not know a marker refuses the account. Do not remove it. A marker from a later release returns 503 `schema_mismatch` before any other billing row is read, so that release can change its tables. The hosted drill saves a pre-billing copy, posts a payment, checks downgrade refusal, restores the copy, replays the payment twice, damages only the copied checkpoint and checks refusal. It removes the scratch copy and resumes the intact writer. No native paired schema changed. The previous rc.4 receipt reader and the native paired rollback checks remain in the base suite.

## Read the processor again

The processor repeats a refused notice for up to three days and lists its events for 30 days. After that, proof that comes later has no notice. The signed system call `billing/recheck` with `{"key":"ORDER"}` then reads the returns of that order. The key is its whole input, so the caller can claim nothing. The charge, its refunds and their balance transactions take the same way as after a notice, with the same checks. Each answer about a refund is stored before the next record is read, here and for a notice. A later answer, a failed read or a restart cannot take it back.

- 200 means that the account agrees with the records. The reference is `event recheck_` with the ID of the charge or of the refund. The same result counts once.
- 409 `reconcile_purchase` means that proof is still missing. The account stays stopped. Open the refund at the processor and look for its `balance_transaction` and `failure_balance_transaction`. Both have to be named and complete.
- 503 `retry_delivery` means that a record could not be read. Send the call again.

It never grants a payment. Nothing schedules this call.

While an order is under review, its invoice in the owner view has the amount in `disputed`, and `billing/report` adds these amounts up. The dashboard, the computers view, `/v1/balance` and the state of a request show 0 as spendable while billing stops new spend. The first three also tell an owner the amount under review, in `balance.disputed`. A member sees no amount of a payment. Receipts keep the balance of the ledger.

## Roll back

Two builds have this protocol. One is commit `9cac8510880b2abca1f7d815fe3fb7603b97d4d3` with its patch, the other is `5e3aa46145d0d6cc1a0f3379438a62ac47ff7b75` with its patch. Each of them keeps every billing record, and each can take over from the other. Use both from the same revision of this protocol. A build of an earlier revision has another name and answers 503 `term_taken` to the same number. With a higher number it serves at once, before anything is compared. Never go back to it. The commit 5e3aa46 without the patch cannot. It stays excluded for managed accounts, like every other earlier build.

### Who is served when

A new number closes every account and both pools. Only the complete listing opens them. No step needs traffic, and none has to keep it away, because the Worker refuses it.

| Moment | `term/open` says | A caller gets |
| --- | --- | --- |
| The Worker runs with a new number | `closed`, and `ready` 0 until each store is closed to the number before | 503 `term_not_open`, then 503 `not_migrated` |
| Some or all stores are adopted | `closed` | 503 `not_migrated` |
| `term/inventory` answered 200 | `open` | answers |
| `term/release` was accepted | `released` | 503 `not_migrated` |

The processor gets 503 `retry_delivery` for as long, and sends its notice again. An error, a missing answer, a restart or a check that stopped in the middle leaves everything as closed as it was. An admission belongs to one number. It does not outlive it.

### Take over

These are the steps for a first migration, a switch to the other build, the way back, and a switch that is called off. From step 1 to the 200 of step 6 nobody is served, so callers are refused for as long as the comparison takes. Each step can be repeated.

1. Pick a number above every one that was used, 1 for the first. Two builds never share one. The second one answers 503 `term_taken`. Start the build with this `WRITER_TERM` for all traffic. Set the number always, also in a test deployment.
2. Stop the earlier deployment. Only the platform can show that it has ended. The number closes every store to a Worker with this protocol. One from before it can write a store until step 5 reaches that store.
3. Send `term/open` to the pool `term` until `ready` is 1. Each call closes up to 500 stores, one after the other. `waiting` is the number that is left. If it does not fall, a store gives no answer, and the deployment stays closed. Find the cause. Never delete a record. Then look at `phase`. It has to be `closed`. If it is `open`, this number is not new and callers are being served. Go back to step 1.
4. Work out the books of each account and of both pools, as they were when the last deployment stopped. Take them from records that do not come from the store, as [below](#where-the-books-come-from). Write each finished body to a file before you send the first one.
5. Send `term/adopt` with `{"binding":"ACCOUNT","name":"…","books":{…}}` to the pool `term` for each account, then for `billing` and `burst` with the binding `CAPACITY`. Any other name with that binding gets 400 `invalid_store`, and one that no store can have, for example with a capital letter or a dot, gets 400 `invalid_json`. Nothing is stored or closed for it, so correct the name and send the call again under the same number. This is the comparison that decides. 200 means that the store is closed and holds exactly these books. Any other answer leaves it closed. See [what each one means](#if-books-or-rows-disagree).
6. List every object of both bindings on the platform, after the last adoption. Send `term/inventory` with `{"earlier_stopped":true,"accounts":[…],"objects":{"ACCOUNT":[…],"CAPACITY":[…]}}`, with the names from your own records and the ids from the platform. Say `true` only if step 2 is certain. With `false` the answer is 409 `earlier_not_stopped`. 200 with `complete` opens every store at once. 409 opens none and names what is wrong. `unexplained` has ids that no known name gives. `unnamed` has stores that your own records left out. `unlisted` has names that the platform did not list. `unreconciled` has stores that nobody adopted under this number, or whose rows no longer agree with their adoption. Each call has up to 500 stores read their rows again. `uncompared` is the number that is left. Send the same body again until it is 0. 503 `store_unreachable` means that one of them gave no answer.
7. Ask each account for its balance and its `billing/report`, and compare both with your books once more. Before step 6 nobody can read them, and neither can you. So this step keeps nobody out. It confirms that callers are told what step 5 compared. If one differs, stop the Worker.

`complete` says that every store agrees with the books that you sent. It does not say that these books are right. Nothing in the Worker can.

A store that turns up later answers 409 `unregistered_store`. Adopt that one store, as in step 5. Nothing else opens or closes meanwhile. If a second one turns up, it needs its own adoption. Once the phase is `open`, `term/inventory` has the stores read their rows again, and reports.

### Where the books come from

[migration.mjs](../../crates/gateway/test/migration.mjs) shows the format. Amounts are picodollars, and every number is decimal text. With that file you can also look into the raw rows of a store that differs. The rows prove nothing about themselves.

| In the books | Its source |
| --- | --- |
| `gross`, `fees`, `refunds` | the processor's statement |
| `pending_net` | what the processor's balance still shows as pending, less the fee |
| `disputed` | the amount of each order under review |
| `suspense` | money that no entry explains yet. A payment that came too late counts up, a return that is not recorded counts down |
| `monthly`, `wallet` and what they hold | the approved schedule and your own grants, less the calls and machines on the receipts and in the supplier's records |
| `members`, `seats` | what was sold |
| `entries`, `requests`, `revision` | your list of the credits, calls, orders, registrations and notices. The owner view shows the revision |
| the pool `billing` | the seats for sale, the accounts that have ordered, open checkouts and seats that are taken |
| the pool `burst` | its size and proof as you set them, and every loan that it still keeps, see below |

The pool `burst` does not forget a loan by itself. It drops the ones that are more than an hour old only when an account asks it for a new burst while a proof is valid, also if it then refuses that burst. Repeating an earlier request drops none. So a quiet pool keeps its last loans, for days if nobody asks. Take the time of the last such request, and count the loans from one hour before it onwards. Do not send 0 because the last hour was quiet. That gets 409 `books_differ`.

An account without any money has books too. The report of a running Worker can help you to keep these records, if you save it outside before the stop. A report that is read from the store in question is no record.

A notice about a return can be stored in two parts. If the stop came in between, the account has the amount in `disputed` and not in `suspense`. The answer then differs in that one number. Look for the notice that got no 200 at the processor before you accept that.

### If an answer is missing

An adoption or a listing can be stored although nobody heard the answer. Under the same number, send the saved bodies again as they are, first each adoption and then the listing. That also holds after the accounts have worked. The recovery is complete when each adoption answers 200 and the listing answers 200 with `complete`.

- Do not work out new books for a repeated call. The first ones say what was admitted, and entries that came later do not change that. The alarm of a call that was cut can add such an entry by itself as soon as the listing is stored. It says that the end of the call is unknown and moves nothing, or it gives the hold of a call that was never sent back.
- `phase` is `open` once the listing was stored. `term/open` reads no store, so this word proves nothing about the balances.
- A higher number is a new take-over. The saved bodies belong to the number before. Work out new ones.

### If books or rows disagree

Do not edit a row, and do not send the books that an answer names. The Worker cannot tell them from your own.

| Answer | What it means | What to do |
| --- | --- | --- |
| 400 `invalid_store` | The binding is neither `ACCOUNT` nor `CAPACITY`, or the pool is neither `billing` nor `burst`. Nothing was stored, and no number was started | Correct the name and send the call again under the same number |
| 409 `books_differ` for a store that is new under this number | The store holds other books than yours. The answer shows them. A key `served` in them is a balance that this build would give although the entries add up to another one, and no books open such a store | Find out which side is wrong. If it is yours, correct your record and send step 5 again. If it is the store, [put it back](#put-a-store-back) |
| 409 `books_differ` or `unreconciled` for a store that was adopted under this number | A row changed outside of its writers. The store is closed and its admission has ended. If the phase is `open`, the other ones go on. The saved body does not open it again | [Put it back](#put-a-store-back) |
| 409 `store_in_service` | The store is admitted under this number, and you sent other books than the first time. Nothing changed, and nothing is wrong with the store | Send the saved body. New books need a new number |
| 409 `unregistered_store` | Nobody has adopted the store under this number, or its admission has ended | Step 5 for this store |
| 503 `schema_mismatch` | This build refuses to read the rows | [Put it back](#put-a-store-back), or use the build that wrote them |
| 503 `store_unreachable` or `closure_superseded` | Nothing was admitted | Send the call again |

### Put a store back

The number comes first and the store second. Under the old number a restored store can still have its grant. It would be served at once, also if it is a wrong or an older one, and `term/open` would say `open`.

1. Find out what changed the store.
2. Start the same build with a higher number, and send `term/open` until it says `closed` with `ready` 1. This closes everybody.
3. Stop the Worker. Put the whole store back to a state from before the change. Never put back a part of it. An account is linked to the pool `billing` while it has a seat checkout or seats in that pool, now or in that state. A linked account goes back only together with the pool, and the pool only together with every account that is linked to it, all from the same stop. Alone, a pool from before a seat checkout sells that seat again and answers 503 to each billing write of the account. An account from before it gets 409 for the order, the registration and each notice of the payment, and the pool keeps the seat for nobody. A store that is not linked can go back alone.
4. Start the Worker with the same number. `term/open` still has to say `closed`.
5. Go on with step 4 of [the take-over](#take-over). The books of each restored store are the ones of that older state. The books of all others are the ones of now.
6. After the listing, send what the store has missed again: orders, registrations, the processor's notices, and the ends of jobs. Each of them counts once. A model call from that time is on your supplier's record and not in the store, and no call here enters it. Decide how to charge it before you open the store.
7. Compare the balance and the report with the books of now.

### A pool of another name in the registry

Up to this revision, a mistyped pool name in `term/adopt` or in a signed `capacity/` call started an empty pool and left a record of it in the registry. `term/inventory` names it in `unnamed`, under every number and in both builds, and opens nobody. This revision stores nothing for such a name. It does not remove a record that is there already, and adopting that one is refused.

First stop safely. Accounts that are closed stay closed. If the number in use is open, its accounts go on, and only the next number does not open. So do not start one before you are ready for the steps below. Do not delete the record or the object, do not leave its id out of the list, and do not go back to an earlier revision. Save the answer of the listing and the raw rows of the registry and of that object.

Go on only if you can explain the record. Your own log has the call with the wrong name, and the rows of the object show a pool that was never used: no size, no proof, no revocation, no loan and no seats. If anything else is there, or nobody sent such a call, leave everything closed and find out what it is.

1. Start the build with a higher number, and send `term/open` until it says `closed` with `ready` 1. The number comes first here too. A registry from an earlier time can name an earlier number as open.
2. Stop the Worker. Put back the registry `term` and that object, each as a whole, to the same moment before the first call with the wrong name. The object held nothing then. One of them alone does not help. The name stays in `unnamed`, or the id stays in `unexplained`.
3. Start the Worker with the same number. `term/open` has to say `closed`.
4. Go on with step 4 of [the take-over](#take-over). No account and neither of the two pools was put back, so all books are the ones of now. The registry has forgotten what came after that moment. Adopt every account again, also the ones that it no longer knows. 503 `closure_superseded` is normal here. Send the call again.
5. List every object that the platform names. If the id of that object is still among them, the listing names it in `unexplained` and opens nobody. Leave it closed and find the cause.

Without a state from before that call, the accounts stay closed. No call of the Worker changes that.

### Roll back, return and call off

1. The build of 5e3aa46 settles overdue jobs by ID, and Web can't verify receipts that are out of order. So before you go to it, let every overdue job and every waiting Stop settle here, with steps 2 to 4 of [the computer switch](../../crates/gateway/COMPUTERS.md#recovery). A managed account is ready once `downgrade/check` answers 409 `unsafe_downgrade` and no longer `computers_require_recovery`. That build also refuses prompts and has no supplier key. Run `reconcile` for each account first, and leave prompts that are still pending until this build is back. See [its rollback](../../crates/gateway/PROMPTS.md#rollback).
2. Start the other build with a higher number, and do [the whole take-over](#take-over) with it. Nothing has to be paused before that.
3. To return, or to call it off, start the former build again with a still higher number and do the same once more. That also goes for a switch that stopped in the middle. What was compared under the number before has to be compared again.

Keep every account and pool together, and never go back to a number. Both builds show the same amounts during a review.

Same-build exact replays of failed-refund notices (including after rollback and return) return 200 unchanged, and `refund.created` notices accepted before failure on either rollback build (`5e3aa46` or `9cac851`) replay as 200 on this build after roll-forward. Exact replays of post-failure `refund.failed`, `refund.updated` or `refund.created` notices across builds (this build to a rollback build, or a rollback build to this build) return 409 `reconcile_purchase` and change no books, balances or spend state, because rollback builds record `Event::Pending` while this build preserves `(key, payment, refund, amount)` in `Event::Refund`. The failure is already recorded and spending remains open; confirm state with `billing/recheck` (200) rather than altering storage or relaxing conflict checks.

### Roll back to the Worker from before billing

The Worker from before billing may serve while no account has billing records. It compares nothing and serves at once. So each store is compared here first, and nothing is served in between.

1. Send `capacity/pause` with `{"paused":true}` to the pool `billing`. A call to a pool of another name gets 400 `invalid_store` and starts nothing. New seat checkouts then get 409 `no_capacity`. Everything else goes on. The reply has the number of open checkouts. Send it again until that is 0. A checkout stays open for as long as its account does not answer, so waiting alone proves nothing.
2. List the stored accounts. Send `capacity/guard` to the pools `billing` and `burst`, and `downgrade/check` to every account. Continue only if each of them answers 200. Callers are still served, so a refusal costs nothing yet. Never delete a reservation or a record to get a 200.
3. Start this build with a higher number, and do steps 1 to 5 of [the take-over](#take-over) for every object that the platform lists. In the books the pool is paused. Do not send the listing. It would open the stores.
4. Send `term/release` to the pool `term` until it answers 200. It has every store read its rows again before the first one goes back. 409 `still_open` means that this number serves callers. Take a higher one. 409 `unreconciled` counts the stores that nobody adopted under this number or that changed since, and none has gone back. It counts only stores that this protocol knows, so the list in step 3 has to be whole. After that, `left` is the number that has not gone back, and `refused` names the ones that gave no answer or that the Worker from before billing cannot read. Those stay closed to it. Send the call again. Do not start the other Worker before the answer is 200. If the same stores refuse each time, call it off with step 6.
5. Replace the Worker. Keep every account and pool together. The pool stays paused.
6. To return, or to call it off, start this build with a higher number and do [the whole take-over](#take-over). The other Worker may have changed every store. Then resume the pool with `{"paused":false}`.

The pools are `billing` and `burst`. A stored pool of another name stops the take-over. The listing has its id in `unexplained` and opens nobody, and `term/adopt` refuses its name. If the listing has the name in `unnamed`, the registry has [a record of it](#a-pool-of-another-name-in-the-registry).

## Limits of this evidence

The simulated cycle lasts 30 days. A checkout hold is valid for 30 minutes. Seat bills and reclaims round up to cents, grants and offsets down. The bonus rate rounds to one tenth of a percent before multiplication. The per-payment ceiling is $10,000. A full wallet reversal requires no intervening wallet consumption or active hold. A return that no refund explains yet freezes new spend. If that refund then fails, the freeze ends once every answer within one notice agrees and repeats what earlier notices said. Those answers are the notice, the charge, each read of the refund's own record, the processor's complete list and both balance transactions. The processor's balance is asked for every refund that failed, and each movement that it shows counts as named. A refund that is called failed or canceled, with nulls in its records and an empty balance, can mean that no money moved. It looks the same while the debit is still out and nothing shows it yet. No published field tells the two apart, so the freeze stays until both transactions are proven. Neither the word canceled, nor time, nor repeated nulls end it. A refund that truly never took any money therefore holds its account for good, until the processor publishes something that proves it. An earlier name gives way only if its own complete record names another owner and the record of that owner names the transaction too. An unfamiliar source or type proves no other owner, and neither does a record that is missing or cannot be read. If two names stand for the same movement, the freeze stays, also when one pair is already recorded. Once one of them is proven to belong elsewhere, the record keeps or takes the other pair, without a new credit. A failure that was recorded without a movement is checked again with every later notice of its order. Nothing asks the processor by itself between two notices, so an account can wait although the processor already shows the answer. Then use `billing/recheck`. A smaller total alone never ends the freeze. An order that other refunds still reduce stays in review. An earlier Worker can write a store until that store is adopted, so a change of its last moments is in the books or it is refused. Two processes of one deployment take a store over from each other. Each commit has one writer, but only the platform ends the older process. The sums of the writers show a row that changed outside of them. Within one number they do not show an entry that a writer stored with a wrong amount, or a store that was put back as a whole, because both agree with themselves. Once a writer has worked, the listing also does not compare the snapshot of the payments or the pools with their first books. The next number does, because it compares every store with your books. The books do not have the date of a renewal, the settings of a reload, an invoice credit or the text of a receipt. The Worker cannot know where the books come from. An operator who sends back what a 409 named opens a wrong store. It also cannot know that a store was put back under a number that is in use. Local tests cannot show what only Cloudflare decides. That is the end of the earlier deployment, a complete and current list of the objects, the raw rows for the books, one object for each name everywhere, the name of the object inside an alarm, an alarm of a retired deployment, a commit that the platform interrupts, a restore of one object while the others run, whether an object that was put back to before its first row is still listed, the time that a recovery takes, in which nobody is served, and a switch with more than 500 stores. An answer of the processor is lost if the process ends before it is stored, and nothing else was read by then. Net and suspense travel as signed picodollar strings. The invoice snapshot grows with the test account's history. Production retention, risk ceilings, pooled usage attribution, billing anchors and review policy remain open.

Use the signed test paths only through an isolated service binding. `POST /system/billing/owner` checks current membership and role. `POST /system/billing/event` accepts only normalized fixtures for that account. The signed `billing/report` gives the internal cash totals. A scheduler or test driver must explicitly send trigger and boundary events. There is no live automation. The inventory fixture models a seat count, with real qualification held. A deployed paired browser, remote signature verification, subscription operations and processor reconciliation still need a separately confirmed sandbox.
