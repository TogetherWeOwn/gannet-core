# Keys and privacy

Every call needs a key of the account. A key never reads or spends for another account, and a missing or foreign record looks the same.

## Sub-features

- `key-missing` answers 401 without a key.
- `key-foreign` answers 404 for another account's request, as for one that never existed.
- `cap` refuses a request that would pass the account's own spending limit.

## How to get to it (user POV)

- Any `/v1/*` route, with the header `authorization: Bearer <key>`.

## Driving it with core.mjs

Preconditions: `core account owner` and `core account stranger` answer `"ok": true`. Ask one question as `owner` with the request ID `mine`, as in [Ask a question](ask.md).

- **Send no key.** `core call GET /v1/balance owner --no-key`. The status is 401.
- **Read a stranger's record.** `core call GET /v1/requests/mine stranger` and `core call GET /v1/requests/nothing stranger` give the same 404.
- **Use the same ID.** Ask as `stranger` with the ID `mine`. The status is 200 and the receipt names `stranger`. `core call GET /v1/receipts/mine owner` has not changed.
- **Set a limit.** `core system caps/account owner '{"by":"o-owner","cap":"0.000001000000"}'`, then ask as `owner` with a new ID. The status is 403 and the error is `account_cap_reached`.
- **Proof.** `core rows owner` has no row for the refused request.

## Gotchas

- The limit counts what is charged and what is held this month.
- `core account NAME` makes a new account. Run it once for each name.
