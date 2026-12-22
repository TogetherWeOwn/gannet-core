# When things go wrong

Money moves only with proof. If the balance is too small, nothing starts. If a supplier may have worked but did not say how much, the hold stays until the supplier's record settles it. If no supplier started, the hold comes back.

## Sub-features

- `wrong-poor` answers 402 with a denied receipt, and a repeat gets the same answer.
- `wrong-silent` keeps the hold as pending when the usage is missing.
- `wrong-reconcile` settles a pending request from the supplier's record, once.
- `wrong-no-supply` returns the hold when every supplier refuses.
- `wrong-crash` keeps every row through a SIGKILL.

## How to get to it (user POV)

- `POST /v1/chat`, then `GET /v1/requests/<request>` for the state, the reason and the disputed amount.
- Gannet's own services call `reconcile`. A customer sees only its result.

## Driving it with core.mjs

Preconditions: `core account poor --monthly 0.00001 --wallet 0` and `core account wrong` answer `"ok": true`.

- **Ask for too much.** `core call POST /v1/chat poor '{"request":"r1","model":"deepseek-v4.1-flash-1214","messages":[{"role":"user","content":"Hello"}],"max_output_tokens":1000}'`. The status is 402 and `outcome` is `denied`. Send it again. The answer has the same receipt with the same `sequence`.
- **Lose the usage.** `core call POST /v1/chat wrong '{"request":"r2","model":"deepseek-v4.1-flash-1214","messages":[{"role":"user","content":"Hello"}],"max_output_tokens":100}' --scenario '{"*":{"no_usage":true,"usage":{"input":10,"output":7,"cached":0}}}'`. The last line has `"type": "pending"`. `core call GET /v1/requests/r2 wrong` shows `state` pending, `cause` missing_usage and a `disputed` amount equal to `held`.
- **Crash.** `core restart`, then the same `GET`. The answer is the same.
- **Reconcile.** `core system reconcile wrong` answers with one result that has `"applied": true`. Run it again. The list is empty. `GET /v1/requests/r2` shows `settled` with `charged.total` 0.000003610000.
- **Find no supplier.** `core call POST /v1/chat wrong '{"request":"r3","model":"deepseek-v4.1-flash-1214","messages":[{"role":"user","content":"Hello"}],"max_output_tokens":100}' --scenario '{"*":{"reject":true}}'`. The status is 503 and the receipt is `released`.
- **Proof.** `core rows wrong` shows credit, credit, hold, pending, settle, hold, release. `monthly_held` and `wallet_held` add up to 0.

## Gotchas

- A pending request keeps its stream slot. The $20 plan has two, so a third question gets 429 `streams` until reconciliation.
- A supplier that broke off can answer `stopped` or `partial`. Then the hold stays, and that is correct.
