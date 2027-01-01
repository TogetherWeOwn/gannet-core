------------------------------ MODULE Ledger ------------------------------
\* One account object, its chat requests, and the suppliers. Each action is one `transactionSync` of the account
\* object, one message to a supplier, or one failure. SKILL.md names the code for each action.
\* `Break` turns on one mistake, so that every property is seen to fail. "none" is the code.
EXTENDS Integers, FiniteSets

CONSTANTS Requests, Credit, Prices, Break

VARIABLES
  available, \* SUM(monthly_available + wallet_available) over `entry`
  hold,      \* the reservation of each request, 0 before it has one
  charged,   \* what its settlement took
  resolved,  \* how many settle or release entries point at its hold
  row,       \* request.state, or "denied" for the deny entry
  known,     \* whose question gateway_meta has for a denied ID: "first", "other", "none", or "older" for a denial
             \* from before it was stored
  lease,     \* "live" or "expired"
  outcome,   \* attempt.outcome for attempt 1 and 2
  worker,    \* the next step of the Worker invocation that runs the request
  supplier,  \* what the supplier did with each attempt
  used,      \* the price of the usage that the supplier reports
  evidence,  \* what reconciliation heard. It stays, because a second reconciliation may have heard the same
  late,      \* whether a timed-out settle call is still in flight to the account object
  first,     \* the first final answer that the customer got
  last,      \* the newest answer
  stopped    \* whether billing stops new work now, as `check_spend` tells

vars == <<available, hold, charged, resolved, row, known, lease, outcome, worker, supplier, used, evidence, late, first, last, stopped>>
Attempts == 1..2
Final == {"settled", "released", "denied"}
Max == CHOOSE p \in Prices : \A q \in Prices : q <= p

RECURSIVE Sum(_, _)
Sum(f, S) == IF S = {} THEN 0 ELSE LET r == CHOOSE r \in S : TRUE IN f[r] + Sum(f, S \ {r})

\* An older Worker may have denied any of the IDs, at any price.
Init ==
  /\ available = Credit
  /\ hold \in [Requests -> Prices \cup {0}]
  /\ charged = [r \in Requests |-> 0] /\ resolved = charged /\ used = charged
  /\ row = [r \in Requests |-> IF hold[r] = 0 THEN "none" ELSE "denied"] /\ first = row /\ last = row
  /\ evidence = [r \in Requests |-> "none"]
  /\ late = [r \in Requests |-> FALSE]
  /\ known = [r \in Requests |-> IF hold[r] = 0 THEN "none" ELSE "older"]
  /\ lease = [r \in Requests |-> "expired"]
  /\ worker = [r \in Requests |-> "idle"]
  /\ outcome = [r \in Requests |-> [n \in Attempts |-> "none"]]
  /\ supplier = outcome
  /\ stopped = FALSE

Answer(r, a) ==
  /\ last' = [last EXCEPT ![r] = a]
  /\ first' = [first EXCEPT ![r] = IF @ = "none" /\ a \in Final THEN a ELSE @]

Live(r) == (row[r] = "active" \/ Break = "a live lease ignores row state") /\ lease[r] = "live"
Newest(r) == IF outcome[r][2] # "none" THEN 2 ELSE 1
AllRefused(r) == \A n \in Attempts : outcome[r][n] \in {"none", "refused"}
Unsettled(r) == {n \in Attempts : outcome[r][n] \notin {"none", "refused"}}

Resolve(r, cost, state) ==
  /\ available' = available + (IF Break = "the unused part is lost" THEN 0 ELSE hold[r] - cost)
  /\ charged' = [charged EXCEPT ![r] = @ + cost]
  /\ resolved' = [resolved EXCEPT ![r] = @ + 1]
  /\ row' = [row EXCEPT ![r] = state]

\* reserve: the first request, a retry, or a copy. The price is of this moment, because the band moves.
\* `first` and `last` follow the customer who asked first. Another question under the same ID matters only for an older
\* denial, which the ledger returns to anyone at the same price. Its answer at another price was never fixed.
\* While billing stops the account, a new request is refused and nothing is stored for it. So that is no step here.
Reserve(r, price, question) ==
  \/ /\ row[r] \notin {"none", "denied"} /\ question = "first"
     /\ Answer(r, row[r])
     /\ UNCHANGED <<available, hold, charged, resolved, row, known, lease, outcome, worker, supplier, used, evidence, late, stopped>>
  \/ /\ row[r] = "denied"
     /\ IF question = "first" /\ (known[r] # "older" \/ price = hold[r])
        THEN Answer(r, IF Break = "a stop comes before the first answer" /\ stopped THEN "stopped"
                       ELSE IF known[r] = "first" \/ (known[r] # "other" /\ price = hold[r]) THEN "denied" ELSE "conflict")
        ELSE UNCHANGED <<first, last>>
     /\ known' = [known EXCEPT ![r] = IF Break = "a repeat claims an older denial" /\ @ = "older" /\ price = hold[r] THEN question ELSE @]
     /\ UNCHANGED <<available, hold, charged, resolved, row, lease, outcome, worker, supplier, used, evidence, late, stopped>>
  \/ /\ row[r] = "none" /\ question = "first"
     /\ \/ ~stopped \/ Break = "a stop refuses nothing"
        \/ Break = "a stop lets a denial in" /\ price > available
     /\ hold' = [hold EXCEPT ![r] = price]
     /\ IF price <= available \/ Break = "a hold ignores the balance"
        THEN /\ available' = available - price
             /\ row' = [row EXCEPT ![r] = "active"]
             /\ lease' = [lease EXCEPT ![r] = "live"]
             /\ worker' = [worker EXCEPT ![r] = "reserved"]
             /\ UNCHANGED <<known, first, last>>
        ELSE /\ row' = [row EXCEPT ![r] = "denied"]
             /\ known' = [known EXCEPT ![r] = IF Break = "a denial is forgotten" THEN @ ELSE "first"]
             /\ Answer(r, "denied")
             /\ UNCHANGED <<available, lease, worker>>
     /\ UNCHANGED <<charged, resolved, outcome, supplier, used, evidence, late, stopped>>

\* attempt: recorded before anything goes to a supplier. A stop does not hold it back, because the hold is older than the stop.
Attempt(r) ==
  /\ worker[r] = "reserved"
  /\ LET n == IF outcome[r][1] = "none" THEN 1 ELSE 2 IN
     /\ outcome[r][n] = "none"
     /\ IF Break = "an attempt is recorded after the call"
        THEN worker' = [worker EXCEPT ![r] = "calling"] /\ UNCHANGED outcome
        ELSE IF Live(r)
        THEN worker' = [worker EXCEPT ![r] = "calling"] /\ outcome' = [outcome EXCEPT ![r][n] = "dispatched"]
        ELSE worker' = [worker EXCEPT ![r] = "gone"] /\ UNCHANGED outcome
  /\ UNCHANGED <<available, hold, charged, resolved, row, known, lease, supplier, used, evidence, late, first, last, stopped>>

\* The Worker's fetch leaves. The supplier may act on it long after the Worker is gone.
Call(r) ==
  /\ worker[r] = "calling"
  /\ LET n == IF Break # "an attempt is recorded after the call" THEN Newest(r) ELSE IF supplier[r][1] = "none" THEN 1 ELSE 2 IN
     supplier' = [supplier EXCEPT ![r][n] = "asked"]
  /\ worker' = [worker EXCEPT ![r] = "waiting"]
  /\ UNCHANGED <<available, hold, charged, resolved, row, known, lease, outcome, used, evidence, late, first, last, stopped>>

\* attempt/refused for an attempt that was admitted and never sent, because the client had left by then.
Unsent(r) ==
  /\ worker[r] = "calling" \/ (worker[r] = "waiting" /\ Break = "a sent attempt counts as unsent")
  /\ IF Live(r)
     THEN outcome' = [outcome EXCEPT ![r][Newest(r)] = "refused"] /\ worker' = [worker EXCEPT ![r] = "no supply"]
     ELSE worker' = [worker EXCEPT ![r] = "gone"] /\ UNCHANGED outcome
  /\ UNCHANGED <<available, hold, charged, resolved, row, known, lease, supplier, used, evidence, late, first, last, stopped>>

\* An explicit "not_started" is final: a supplier that says so never starts that attempt.
Supplier(r, n) ==
  /\ supplier[r][n] = "asked"
  /\ \/ \E cost \in 0..Max + 1 : used' = [used EXCEPT ![r] = cost] /\ supplier' = [supplier EXCEPT ![r][n] = "completed"]
     \/ \E s \in {"refused", "not_started", "partial"} : supplier' = [supplier EXCEPT ![r][n] = s] /\ UNCHANGED used
  /\ UNCHANGED <<available, hold, charged, resolved, row, known, lease, outcome, worker, evidence, late, first, last, stopped>>

\* The Worker sees the end of the call. A completed answer can still lose its usage on the way.
Hear(r) ==
  /\ worker[r] = "waiting"
  /\ LET n == IF supplier[r][2] # "none" THEN 2 ELSE 1 IN
     \/ supplier[r][n] = "completed" /\ worker' = [worker EXCEPT ![r] = "has usage"]
     \/ supplier[r][n] = "refused" /\ worker' = [worker EXCEPT ![r] = "refused"]
     \/ worker' = [worker EXCEPT ![r] = "uncertain"]
  /\ IF Break = "an attempt is recorded after the call"
     THEN outcome' = [outcome EXCEPT ![r][IF supplier[r][2] # "none" THEN 2 ELSE 1] = "dispatched"] ELSE UNCHANGED outcome
  /\ UNCHANGED <<available, hold, charged, resolved, row, known, lease, supplier, used, evidence, late, first, last, stopped>>

\* attempt/refused
Refused(r) ==
  /\ worker[r] = "refused"
  /\ IF Live(r)
     THEN /\ outcome' = [outcome EXCEPT ![r][Newest(r)] = "refused"]
          /\ worker' = [worker EXCEPT ![r] = IF Newest(r) = 1 THEN "reserved" ELSE "no supply"]
     ELSE worker' = [worker EXCEPT ![r] = "gone"] /\ UNCHANGED outcome
  /\ UNCHANGED <<available, hold, charged, resolved, row, known, lease, supplier, used, evidence, late, first, last, stopped>>

\* release: no supply, no burst capacity before the first attempt, or no client left to ask the next supplier for.
Release(r) ==
  /\ worker[r] \in {"no supply", "reserved"}
  /\ worker' = [worker EXCEPT ![r] = "gone"]
  /\ IF Live(r) /\ AllRefused(r)
     THEN Resolve(r, 0, "released") /\ Answer(r, "released")
     ELSE UNCHANGED <<available, charged, resolved, row, first, last>>
  /\ UNCHANGED <<hold, known, lease, outcome, supplier, used, evidence, late, stopped>>

\* settle: usage above the hold is refused, and the request becomes pending. A lost or timed-out reply leaves the
\* Worker uncertain even after the settlement commits, so it still calls abandon.
Settle(r) ==
  /\ worker[r] = "has usage"
  /\ IF Live(r) \/ (Break = "a late worker settles again" /\ row[r] # "active")
     THEN IF used[r] <= hold[r]
          THEN /\ outcome' = [outcome EXCEPT ![r][Newest(r)] = "completed"]
               /\ IF Break = "a settlement is two writes"
                  THEN Resolve(r, used[r], row[r]) /\ worker' = [worker EXCEPT ![r] = "half settled"] /\ UNCHANGED <<first, last>>
                  ELSE /\ Resolve(r, used[r], "settled")
                       /\ \/ worker' = [worker EXCEPT ![r] = "gone"] /\ Answer(r, "settled")
                          \/ worker' = [worker EXCEPT ![r] = "uncertain"] /\ UNCHANGED <<first, last>>
          ELSE worker' = [worker EXCEPT ![r] = "uncertain"] /\ UNCHANGED <<available, charged, resolved, row, outcome, first, last>>
     ELSE worker' = [worker EXCEPT ![r] = "gone"] /\ UNCHANGED <<available, charged, resolved, row, outcome, first, last>>
  /\ UNCHANGED <<hold, known, lease, supplier, used, evidence, late, stopped>>

\* settle for a cancelled request, or one that never reached the object.
SettleCancelled(r) ==
  /\ worker[r] = "has usage"
  /\ worker' = [worker EXCEPT ![r] = "uncertain"]
  /\ UNCHANGED <<available, hold, charged, resolved, row, known, lease, outcome, supplier, used, evidence, late, first, last, stopped>>

\* settle timed out on the Worker; the call stays in flight.
SettleTimedOut(r) ==
  /\ worker[r] = "has usage"
  /\ worker' = [worker EXCEPT ![r] = "uncertain"]
  /\ late' = [late EXCEPT ![r] = TRUE]
  /\ UNCHANGED <<available, hold, charged, resolved, row, known, lease, outcome, supplier, used, evidence, first, last, stopped>>

\* settle arriving after timeout: live refuses pending; resolution returns the existing receipt on settled.
LateSettle(r) ==
  /\ late[r]
  /\ late' = [late EXCEPT ![r] = FALSE]
  /\ IF Live(r)
     THEN IF used[r] <= hold[r]
          THEN outcome' = [outcome EXCEPT ![r][Newest(r)] = "completed"] /\ Resolve(r, used[r], "settled")
          ELSE UNCHANGED <<available, charged, resolved, row, outcome>>
     ELSE UNCHANGED <<available, charged, resolved, row, outcome>>
  /\ UNCHANGED <<hold, known, lease, worker, supplier, used, evidence, first, last, stopped>>

SecondWrite(r) ==
  /\ worker[r] = "half settled"
  /\ row' = [row EXCEPT ![r] = "settled"] /\ worker' = [worker EXCEPT ![r] = "gone"] /\ Answer(r, "settled")
  /\ UNCHANGED <<available, hold, charged, resolved, known, lease, outcome, supplier, used, evidence, late, stopped>>

ToPending(r) ==
  /\ row' = [row EXCEPT ![r] = "pending"]
  /\ outcome' = [outcome EXCEPT ![r] = [n \in Attempts |-> IF @[n] = "dispatched" THEN "uncertain" ELSE @[n]]]

\* abandon
Abandon(r) ==
  /\ worker[r] = "uncertain"
  /\ worker' = [worker EXCEPT ![r] = "gone"]
  /\ IF row[r] = "active" \/ Break = "abandon overwrites a settled row" THEN ToPending(r) /\ Answer(r, "pending") ELSE UNCHANGED <<row, outcome, first, last>>
  /\ UNCHANGED <<available, hold, charged, resolved, known, lease, supplier, used, evidence, late, stopped>>

\* The invocation, or the whole object, dies between two steps. A lost answer is the same.
Crash(r) ==
  /\ worker[r] \notin {"idle", "gone"}
  /\ worker' = [worker EXCEPT ![r] = "gone"]
  /\ UNCHANGED <<available, hold, charged, resolved, row, known, lease, outcome, supplier, used, evidence, late, first, last, stopped>>

\* No renewal arrived in time. The Worker may be alive and slow.
Expire(r) ==
  /\ row[r] = "active" /\ lease[r] = "live"
  /\ lease' = [lease EXCEPT ![r] = "expired"]
  /\ UNCHANGED <<available, hold, charged, resolved, row, known, outcome, worker, supplier, used, evidence, late, first, last, stopped>>

\* recover_expired: the alarm, or a renewal that came too late.
Recover(r) ==
  /\ Break # "there is no alarm"
  /\ row[r] = "active" /\ lease[r] = "expired"
  /\ ~(Break = "a stop refuses every entry" /\ stopped)
  /\ IF AllRefused(r) \/ Break = "a lost lease returns the money"
     THEN Resolve(r, 0, "released") /\ UNCHANGED outcome
     ELSE IF Break = "unknown usage is charged in full" THEN Resolve(r, hold[r], "settled") /\ UNCHANGED outcome
     ELSE ToPending(r) /\ UNCHANGED <<available, charged, resolved>>
  /\ UNCHANGED <<hold, known, lease, worker, supplier, used, evidence, late, first, last, stopped>>

\* reconcile asks the supplier outside the account object. Only one attempt can be uncertain.
AskSupplier(r) ==
  /\ row[r] = "pending" /\ evidence[r] = "none"
  /\ \E n \in Unsettled(r) :
     LET said == supplier[r][n] IN
     evidence' = [evidence EXCEPT ![r] = CASE said \in {"completed", "not_started"} -> said
       [] said \in {"none", "asked"} /\ Break = "no record counts as not started" -> "not_started"
       [] OTHER -> "none"]
  /\ UNCHANGED <<available, hold, charged, resolved, row, known, lease, outcome, worker, supplier, used, late, first, last, stopped>>

\* reconcile/apply: once for each reconciliation that heard the evidence, in any order with the other steps.
Apply(r) ==
  /\ evidence[r] # "none"
  /\ IF row[r] # "pending" /\ Break # "a second reconciliation applies again" THEN UNCHANGED <<available, charged, resolved, row, outcome>>
     ELSE IF evidence[r] = "not_started" THEN Resolve(r, 0, "released") /\ UNCHANGED outcome
     ELSE IF used[r] <= hold[r] THEN Resolve(r, used[r], "settled") /\ outcome' = [outcome EXCEPT ![r][Newest(r)] = "completed"]
     ELSE UNCHANGED <<available, charged, resolved, row, outcome>>
  /\ UNCHANGED <<hold, known, lease, worker, supplier, used, evidence, late, first, last, stopped>>

\* A paid month ends, or a refund has no explanation. A payment or a statement ends the stop. Either can come at any time.
Billing ==
  /\ stopped' = ~stopped
  /\ UNCHANGED <<available, hold, charged, resolved, row, known, lease, outcome, worker, supplier, used, evidence, late, first, last>>

Next == Billing \/ \E r \in Requests :
  \/ \E price \in Prices, question \in {"first", "other"} : Reserve(r, price, question)
  \/ Attempt(r) \/ Unsent(r) \/ Call(r) \/ (\E n \in Attempts : Supplier(r, n)) \/ Hear(r) \/ Refused(r) \/ Release(r)
  \/ Settle(r) \/ SettleCancelled(r) \/ SettleTimedOut(r) \/ LateSettle(r) \/ SecondWrite(r) \/ Abandon(r) \/ Crash(r) \/ Expire(r) \/ Recover(r) \/ AskSupplier(r) \/ Apply(r)

Spec == Init /\ [][Next]_vars /\ \A r \in Requests : WF_vars(Expire(r)) /\ WF_vars(Recover(r))

---------------------------------------------------------------------------
Open(r) == IF row[r] \in {"active", "pending"} /\ resolved[r] = 0 THEN hold[r] ELSE 0

\* Money is never made or lost: what was credited is spendable, reserved or charged.
MoneyIsConserved == Credit = available + Sum([r \in Requests |-> Open(r)], Requests) + Sum(charged, Requests)
NeverOverspent == available >= 0
OneResolution == \A r \in Requests : resolved[r] <= 1
\* A charge is exactly the usage that a supplier completed.
ChargedForWork == \A r \in Requests : charged[r] > 0 => charged[r] = used[r] /\ \E n \in Attempts : supplier[r][n] = "completed"
\* A returned hold means that no supplier worked, and that none still can.
ReleasedMeansNoWork == \A r \in Requests : row[r] = "released" => \A n \in Attempts : supplier[r][n] \in {"none", "refused", "not_started"}
\* The request row and the ledger tell the same story.
RowsAgree == \A r \in Requests : (row[r] \in {"settled", "released"}) = (resolved[r] > 0)
\* A final answer never changes, however often the customer asks.
AnswerNeverChanges == \A r \in Requests : first[r] # "none" => last[r] = first[r]
\* While billing stops the account, no request gets a hold or a denial.
StoppedStartsNothing == [][stopped => \A r \in Requests : row[r] = "none" => row'[r] = "none"]_vars
\* A request whose Worker died does not stay active for ever.
NothingIsStranded == \A r \in Requests : (row[r] = "active" /\ worker[r] = "gone") ~> row[r] # "active"
=============================================================================
