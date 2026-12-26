# Prompts in the gateway

`POST /v1/chat` takes a question, measures it, holds its highest possible cost, sends it to one supplier and streams the answer back. The supplier is still simulated. Its request shape, credentials, token counts and answers are fixtures.

## Request

```json
{"request":"first-visit","model":"deepseek-v4.1-flash-1214","messages":[{"role":"user","content":"What is the capital of France?"}],"max_output_tokens":2000}
```

- `messages` holds 1 to 64 messages and at most 65,536 bytes of text in all. Each role is `system`, `user` or `assistant`. The last message comes from the user.
- `max_output_tokens` is at least 1.
- Any other member is refused, including `input_tokens`. Gannet counts the input itself.

| Status | `error` | When |
| --- | --- | --- |
| 400 | `invalid_json`, `invalid_prompt` | The body breaks a rule above. The detail gives a position and never repeats the body. |
| 400 | `invalid_request` | The request ID is a name that the ledger gives its own entries: `pending:`, `settle:`, `release:` or `reconcile:` and 32 hex digits. |
| 400 | `unknown_model` | The catalog has no such model. |
| 401 | `unauthenticated` | The key is missing or wrong. |
| 402 | (a denied receipt) | The balance does not cover the bound. |
| 409 | `conflict` | The request ID already names a different request. |
| 413 | `prompt_too_large` | Too many messages or bytes. |
| 429 | (a refusal with its reason) | The plan's streams, calls or tokens per minute are used up. |
| 503 | `no_route_for_model`, `prompts_unavailable` | No supplier credential or no `PROMPT_KEY` is bound. |

None of these reaches a supplier. A 402 writes a receipt, and so does a 429 for a paid burst that finds no spare capacity.

A 402 is the final answer for its request ID. A repeat gets the same receipt, even after a top-up or when it would now be a burst. To ask again, send a new ID.

A 402 from before Core stored the question of a denial keeps its old rule. The ledger compares a repeat by price alone. The same price gets the recorded 402, also for a changed question. Another price gets 409, and the limits of the moment can answer 429. No repeat changes that receipt or stores its own question for that ID.

The older count-only body, with `input_tokens` and no `messages`, carries no question. It works in synthetic mode only and keeps its stored identity, so earlier synthetic clients and replays are unchanged. Outside synthetic mode it gets 400 `prompt_required`, because a caller's own count would decide what to hold.

## Money

Gannet holds money for 64 tokens, plus 16 for each message, plus one for each byte of text, plus the whole output limit. No tokenizer is bundled. A byte-level tokenizer never makes more tokens than bytes, so this is an upper bound for plain text. The 64 and the 16 stand for the supplier's chat template and are guesses until a real template is known.

The bound also counts against the plan's tokens per minute. English text runs at roughly four bytes a token, so long prompts use up that limit sooner than they would with a real tokenizer.

The charge comes from the supplier's usage record. The account object keeps both bounds with the request and refuses usage past either one, on the stream and in reconciliation. Such a request stays pending until someone reviews it. It keeps its hold and its stream slot, and nothing is debited.

A client can leave while a supplier still owes its answer. If every supplier that was asked refuses, the hold goes back and nobody else is asked. Otherwise the request stays pending and nothing is debited. The cause says why:

| Cause | When |
| --- | --- |
| `cancelled` | `POST /v1/cancel` came first, also if the connection was lost afterwards. |
| `client_gone` | The connection was lost without a cancel, and the supplier answered. |
| `upstream_uncertain` | The supplier was silent for too long, broke off, or failed without saying that no work began. A cancel or a lost connection does not change this. |
| `lease_expired` | Gannet itself stopped before the supplier answered. |

A supplier has 10 seconds to start its answer (`FIRST_BYTE_TIMEOUT_MS`). After that it may be silent for 120 seconds at a time (`STREAM_SILENCE_TIMEOUT_MS`). Each piece of data starts the 120 seconds again, so a long answer that keeps moving is never cut off. At the limit Gannet ends the supplier call and asks nobody else. The stream ends with a `pending` line and the cause `upstream_uncertain`. The client keeps the pieces it already has, and reconciliation charges from the supplier's record.

A cancel that gets `active` back always comes before the answer that follows. Reconciliation still charges such a request if the supplier's record shows that it completed the work.

Gannet knows that a connection is lost once the runtime reports it or a write fails. It looks right before it asks each supplier. A loss that is reported later does not take that call back, and a complete answer can still be charged. Locally, the runtime soon reports a reset, but never a plain close.

## Privacy

The question goes from the Worker to the supplier and nowhere else. The account object receives a fingerprint, the two bounds and the model. The fingerprint is an HMAC under `PROMPT_KEY`, because a plain hash of a short question can be confirmed by guessing. After `PROMPT_KEY` changes, a repeat of an earlier prompt gets 409 instead of its receipt. Read the receipt by its ID.

The answer is not stored. A repeat of a finished request returns its receipts without the answer.

## Supplier credentials

Each route has its own Worker secret, named after the route: `syn-a` reads `SUPPLIER_KEY_SYN_A`. A key shorter than 32 bytes counts as absent, and prompts never use a route without one. The key goes out as a bearer token on the stream request and on the evidence lookup. A user's key never leaves Gannet, and a supplier key never authorizes a user. Redirects are not followed.

A supplier that refuses with 401, 403, 429 or 503 and states `work_started: false` is replaced once by the next route with the same terms. Any other failure may have started work, so the request stays pending and nobody else is asked. Reconciliation takes the refusal as proof and asks for evidence about the other attempt only.

## Check it

`scripts/check.sh` runs the prompt cases in `test/prompt.mjs` with the rest. For those alone, build the Worker and run

```sh
node test/run.mjs --no-lossy --only prompt_two_questions,prompt_refused_before_hold,prompt_plan_and_funds,prompt_false_usage,prompt_same_id,prompt_wrong_credentials,prompt_failover,prompt_interrupted,prompt_unconfigured,prompt_outside_synthetic_mode
```

Each run makes new keys and a new marker for its prompts, then scans every file it wrote for them, SQLite included.

`node test/prompt-rollback.mjs` switches one account between the Worker at `0d4dce4c29ba80c5d961220e3b0674fa7fcb8834` and this one while prompts are pending.

## Rollback

Deploy this Worker before a Web version that sends questions. Roll Web back first, then follow the steps in [COMPUTERS.md](COMPUTERS.md#recovery). Its guards wait for machines and never for prompts, so run `reconcile` for each account in step 3 as well.

The previous Worker reads every balance and receipt that this one writes. It refuses a prompt with 400 before any hold. It has no supplier key, so an authenticated supplier gives it no evidence and pending prompts keep their holds. It does not know the per-prompt bounds and caps a charge at the hold alone. Leave prompts that are still pending until this Worker is back.

## Before a real supplier

Everything about the supplier's side is provisional: the URL paths, body, NDJSON lines, bearer header, idempotency key, refusal format, usage record and evidence endpoint. A real one needs its own adapter, and these need answers first:

- its tokenizer and chat template, and whether it changes text before it counts
- how it reports usage for cached input, and for a stream that breaks
- whether it can prove that a refused or lost request never started
- its rules for storing prompts, and where it runs
- how its credentials are issued, rotated and revoked
