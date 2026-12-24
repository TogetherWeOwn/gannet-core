---
name: verify-core
description: Drive the real Gannet Worker over HTTP on this machine, as a customer or a program does, and capture proof. Use it before you claim that a change to the ledger, chat, bursts, computers, access or receipts works, or to reproduce a report about them.
---

# Verify gannet-core

A customer of gannet-core is a program that calls `/v1/*` with an API key and reads receipts. This skill starts the built Worker in `wrangler dev --local` with a simulated supplier, calls those routes through the public port, and keeps every answer. No account, network, model or money is involved.

The driver is `core.mjs` in this folder. Run every command from the root of the checkout. `alias core='node .claude/skills/verify-core/core.mjs'` makes the lines below work as written.

The other surfaces have their own proof. The native library and the contract package have `scripts/check.sh`. The capacity rules have `crates/eligibility`. For exact money over many random requests, use the replay in `crates/gateway/REPLAY.md`. For the order of ledger steps, use the skill `verify-ledger-order`.

## Launch

You need Node 24, the Rust toolchain of `crates/gateway/rust-toolchain.toml` and `worker-build` 0.8.7.

```sh
(cd crates/gateway && worker-build --release && { [ -x node_modules/.bin/wrangler ] || npm ci; })
core up
```

`up` returns when the Worker answers on the public port and on the socket behind it. It starts from an empty state folder and creates no account. It prints the address and the evidence file. The default ports are 18900, 19900 and 20900.

Two instances can run side by side: `core up --port 18950`. The newest one is the current one. To use another, set `VERIFY_CORE_RUN` to its folder.

## Doctor

```sh
core doctor
```

It must print `"ok": true`, `"mode": "exact"` and `"build": "current"`. If the build is older than the source, build again and start again. A running instance keeps the code it started with.

## Drive

```sh
core account alice --monthly 5 --wallet 1       # a new account on the $20 plan, with its owner's key
core call POST /v1/chat alice '{"request":"r1","model":"deepseek-v4.1-flash-1214","messages":[{"role":"user","content":"Hello"}],"max_output_tokens":100}'
core call GET /v1/receipts/r1 alice
core call GET /v1/balance alice
```

- `call` uses the account's key, as a customer does. `--no-key` sends none.
- `--scenario` chooses what the simulated supplier does. Its keys are listed at the top of `crates/gateway/test/provider.mjs`. `"*"` means every supplier.
- `--clock` sets the time of the rate window in milliseconds. Requests less than 60000 apart share a window.
- `system` is a signed call that only Gannet's own services can make. Use it to set up a state, never as the proof itself.
- `restart` kills the whole runtime with SIGKILL and starts it on the same files.

[features/README.md](features/README.md) lists every feature with its commands and the end state that proves it.

## Evidence

`up` prints the evidence file, `crates/gateway/target/verify-core/<run>/evidence.jsonl`. Each line has the time, the command and the whole answer. Keys never appear in it.

A proof needs three things:

1. The customer's own call and its answer, from `call`.
2. A second view of the result: `/v1/receipts/<request>` or `/v1/balance`.
3. For money, the stored rows from `core rows <account>`. They are read from the SQLite file outside the Worker. Compare the picodollars, not rounded dollars.

The supplier is simulated. A proof here says nothing about a real supplier's API, tokenizer or price.

## Cleanup

```sh
core down
```

It stops only the instance it started and deletes its state. The evidence and the logs stay in the run's folder until you delete that folder. If `core` cannot reach the instance, look up the process ID with `ps -ef | grep verify-core` and end only the one whose path has your run's folder.
