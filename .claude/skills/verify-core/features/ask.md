# Ask a question

A program sends a question and gets the answer as a stream of lines. Gannet first holds the highest possible price. When the supplier reports its usage, Gannet charges exactly that and returns the rest.

## Sub-features

- `ask-stream` streams the answer between an `accepted` line and a `receipt` line.
- `ask-exact` charges `floor(quantity * unit_price / per)` for each line.
- `ask-repeat` answers a repeat with the same receipts and runs nothing.
- `ask-conflict` refuses a different question under a used ID.

## How to get to it (user POV)

- `POST /v1/chat` with `messages`.
- `GET /v1/receipts/<request>` and `GET /v1/requests/<request>` for the result later.
- `GET /v1/balance` for what is left.

## Driving it with core.mjs

Preconditions: `core account ask --monthly 5 --wallet 1` answers `"ok": true`.

- **Ask.** `core call POST /v1/chat ask '{"request":"r1","model":"deepseek-v4.1-flash-1214","messages":[{"role":"user","content":"Hello"}],"max_output_tokens":100}' --scenario '{"*":{"usage":{"input":10,"output":7,"cached":0}}}'`. The status is 200. The last line has `"type": "receipt"` and `charged.total` is `0.000003610000`, which is 10 × 0.095 + 7 × 0.38 dollars per million.
- **See the second view.** `core call GET /v1/receipts/r1 ask` lists a `held` and a `settled` receipt. `core call GET /v1/balance ask` shows `monthly` 4.999996390000 and `held` 0.000000000000.
- **Repeat.** Send the first command again. The status is 200, the type is `known` and the receipts are the same. The balance does not move.
- **Change it.** Send it again with `"max_output_tokens":101`. The status is 409 and the error is `conflict`.
- **Proof.** `core rows ask` shows two credits, one hold and one settle. The four amount columns add up to 5.999996390000 dollars.

## Gotchas

- Without `usage` in the scenario, the simulated supplier counts the text itself, so the price differs from the one above.
- A repeat never returns the answer again. Gannet does not store it.
