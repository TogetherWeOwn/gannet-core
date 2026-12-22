# Feature map of gannet-core

Read this first, then the file of the feature you touched.

## Before every recipe

- Start an instance with `core up` and require `"ok": true` from `core doctor`.
- Each recipe makes its own account, so recipes can run in any order in one instance.
- Never use an instance that this verification did not start.

## Conventions

- Commands are literal. `core` is `node .claude/skills/verify-core/core.mjs` from the root of the checkout.
- Amounts are US dollars with 12 decimals. One picodollar is the last digit.
- The $20 plan allows 5 calls a minute. Requests without `--clock` use the time of day.
- Report a step that you could not run, with its command and its answer. Another path does not prove it.

## What each file has

An H1, one paragraph on what the customer sees, and four H2 sections in this order: `Sub-features`, `How to get to it (user POV)`, `Driving it with core.mjs` and `Gotchas`.

## Features

- [Ask a question](ask.md): the hold, the answer, the receipt, and a repeat of the request.
- [When things go wrong](unknown-usage.md): no money, a silent supplier, a refusal by every supplier, a crash.
- [Paid bursts](bursts.md): prices above the plan's limits, and who pays them.
- [Computers](computers.md): start, stop, and the bill by the second.
- [Keys and privacy](access.md): who can read or spend what.
