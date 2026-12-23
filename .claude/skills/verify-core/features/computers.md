# Computers

A customer starts a machine for a number of seconds. Gannet holds the whole time and charges only the seconds until the confirmed stop, rounded down to a picodollar. Starts beyond the plan's rate cost a fee from the wallet. The machines are simulated.

## Sub-features

- `vm-start` holds the price of the whole time.
- `vm-stop` charges the seconds that ran and returns the rest.
- `vm-replay` answers a repeated start without a second machine.

## How to get to it (user POV)

- `POST /v1/computers` with an action, and `GET /v1/computers` for the current view.

## Driving it with core.mjs

Preconditions: `core account vm --tier 100 --monthly 10 --wallet 1` answers `"ok": true`. Run `core system computers/control vm '{"at":1000000,"spare":true}'` first, so that the simulation's clock stands still and there is a machine to give.

- **Start.** `core call POST /v1/computers vm '{"request":"m1","action":{"op":"create","size":"default","seconds":3600,"max_fee":"0.000000000000"}}'`. The status is 200. The job `m1` in `runs` is `running` and its one receipt holds 0.100000000000.
- **Repeat.** Send it again. The view still has one job.
- **Stop after 7 seconds.** `core system computers/control vm '{"at":1000007,"spare":true}'`, then `core call POST /v1/computers vm '{"request":"s1","action":{"op":"stop","source":"m1"}}'`. The job's second receipt is `settled` for 7 machine seconds and `charged.total` is 0.000194444444, which is 0.10 × 7 / 3600 rounded down.
- **Proof.** `core rows vm` shows one hold and one settle for `m1`, and `core call GET /v1/balance vm` a `monthly` of 9.999805555556.

## Gotchas

- Without `spare`, no machine is free and the start is refused.
- The clock of the simulation only moves forward.
- A machine that was not removed is kept for a day. That is not a second charge.
