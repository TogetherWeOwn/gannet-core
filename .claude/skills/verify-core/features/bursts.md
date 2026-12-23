# Paid bursts

Past the plan's calls or tokens per minute, a customer who agreed to bursts pays 10, 25 or 50 percent more for that request. Only the wallet pays the extra part. Past three times the limit, or without consent, the request is refused.

## Sub-features

- `burst-refused` refuses the sixth call without consent.
- `burst-price` charges the band's price and takes the extra from the wallet.
- `burst-cap` stops when the customer's own limit is reached.

## How to get to it (user POV)

- Send more calls in 60 seconds than the plan allows. The `band` in the `accepted` line names the price.

## Driving it with core.mjs

Preconditions: `core account calm` and `core account eager --burst 0.5` answer `"ok": true`. For `eager`, also give the shared pot room, or every burst is refused with `burst_no_capacity`:

```sh
core system capacity/headroom burst '{"version":1,"burst_headroom":{"ai_requests_per_minute":100,"ai_tokens_per_minute":1000000},"pause":[]}'
core system capacity/proof burst '{"id":"verify","basis":"synthetic","ai_requests_per_minute":100,"ai_tokens_per_minute":1000000,"issued_at_ms":0,"expires_at_ms":4000000000000}'
```

- **Fill the minute.** Send `core call POST /v1/chat eager '{"request":"b1","model":"deepseek-v4.1-flash-1214","input_tokens":1000,"max_output_tokens":1000}' --clock 1800000000000 --scenario '{"*":{"usage":{"input":1000,"output":1000,"cached":0}}}'` for `b1` to `b5`. Every `band` is `1.00` and every charge is 0.000475000000 from `monthly`.
- **Burst.** Send the same for `b6`. The `band` is `1.10`. `charged` is 0.000522500000 in all, with 0.000047500000 from `wallet`.
- **Refuse.** Do the same for `calm`. The sixth answer is 429 with `reason` `burst_disabled`, and `core rows calm` has no row for it.
- **Proof.** `core call GET /v1/receipts/b6 eager` shows each line's higher `unit_price`, and `core call GET /v1/balance eager` a wallet of 0.999952500000.

## Gotchas

- The window follows `--clock`. Use the same value for all six calls.
- `input_tokens` without `messages` works only in synthetic mode. It makes the price easy to check.
- The pot `burst` is shared by every account of the instance. Its proof has an ID, so a second instance needs its own calls.
