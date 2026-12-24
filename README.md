# gannet-core

The Gannet account ledger and receipt contract. A replay or a race never debits twice or mixes
tenant funds, and web and API read one price and one receipt.

- `src/ledger.rs`: one SQLite file per account, opened by a single exclusive writer. Unique
  indexes in `src/schema.sql` turn replays and duplicate completions into the original receipt.
- `src/catalog.rs`: price version `2026-12-18` and the one pricing formula.
- `src/plan.rs`: the six tiers, their single-seat limits and ceilings, and `quote(tier, seats)`.
- `contract/v1/`: generated, committed contract: JSON Schema draft 2020-12 for receipts, the
  catalog, quotes and errors, `openapi.json`, `catalog.json`, receipt, receipt-list, quote, error
  and damaged fixtures, `cases.json` and `SHA256SUMS`. Never edit it by hand.
- `packages/contract/`: the generated `@gannet/contract` package (see below).
- `contract/releases/1.0.0/`: the previous contract, frozen byte for byte.
- `packages/gannet-contract-1.1.1.tgz`: the reviewed 1.1.1 tarball, frozen byte for byte.

## Money

Amounts are picodollars (1e-12 USD), at most 9223372.036854775807, and travel as JSON strings
with exactly 12 decimals, for example `"0.000760000000"`. Never as JSON numbers. Past
9007.199254740992 a JavaScript number skips picodollars, so 9007.199254740995 becomes 9007.199254740996.
Every receipt line is `floor(quantity * unit_price / per)`, where `per` is one million tokens or
one hour. Token lines are exact. A machine-second line can round down by under one picodollar.

## Integers

Every integer on the wire (`sequence`, `recorded_at_ms`, `Line.quantity`, `Corrects.sequence`,
tier counts) is a `SafeUint` or `SafeInt` in `src/int.rs`: at most 2^53 - 1 in magnitude, the
largest integer a JavaScript number holds exactly. Past it `JSON.parse` reads 9007199254740993 as
9007199254740992. The schemas carry `maximum: 9007199254740991`, deserializing a larger value
fails, a settle with a larger usage quantity fails with `UnsafeInteger`, and a ledger whose next
sequence or clock would pass the limit refuses the receipt and rolls back.

## Commands

```
scripts/check.sh                              # fmt, clippy, tests, mutants: the CI entry point
cargo test --locked                           # tests only
cargo run --locked --bin gannet-contract      # regenerate contract/v1 and packages/contract
scripts/mutants.sh                            # prove the indexes, schema, sums and client guards matter
npm ci --prefix tests/node --ignore-scripts   # TypeScript 6.0.3 for the consumer type check
node --test tests/node/client.test.js         # the client against current, previous and damaged fixtures
cargo test --locked --test transport          # stored receipts through the packaged client over HTTP
GANNET_EVIDENCE_DIR=/some/dir cargo test      # keep each test's SQLite files for inspection
```

GitHub Actions runs all of `scripts/check.sh` on every pull request, merge queue group and push to
`main`: one job runs `scripts/check.sh --without-mutants`, and four share the mutants with
`scripts/mutants.sh 1/4` to `4/4`. The check `gannet-core-check` passes only if all five did. It has
no path filter, so a change to issue forms alone still gets the check. `gannet-gateway-check` does
the same for the parts of `crates/gateway/scripts/check.sh`.

The check `gannet-replay` runs when the library or the gateway changes. It replays simulated
customers against an independent ledger. See [the replay](crates/gateway/REPLAY.md).

## Contract package

`@gannet/contract` is the OpenAPI document, TypeScript types, decoders and fetch client for the
website. `gannet-contract` generates it from the same Rust types as `contract/v1`.

| Version | File | SHA-256 | npm integrity |
| --- | --- | --- | --- |
| 1.1.2-rc.4, unpublished candidate | `gannet-contract-1.1.2-rc.4.tgz` | `a535c06bef2fed600a03effc5cfd911936035cee12c22d53d8f58de9cd99757c` | `sha512-74V/ariMNJNEoqdS1GPTyqoFg87QpIW+179qAzN0VNqIw9ch1I2afPsbpOMO0znNXBS3h6VHMsKL4QRyCgx64A==` |
| 1.1.2-rc.3, superseded | `gannet-contract-1.1.2-rc.3.tgz` | `9e65117e93b58a4defa8feeb6d87005e33e2f2c65280490cb9c7d8f894fa802c` | `sha512-VcJZgx6g/9sefpyiwinmLAm5eJufivPhYI0aLED5hYKemYG2hMrydB2DnTNOcL9fnY9WYWn+eueXxzOWRwtIcg==` |
| 1.1.2-rc.2, superseded | `gannet-contract-1.1.2-rc.2.tgz` | `34f739957e6950e8c49ab127314b33dbb018caf1e6ab17e4d5e8b0bcf8f9f9f6` | `sha512-s6E44pVHLwc9G/+5IE13UgpAp2RnU08FBf18E6p0jlJQf30cgXSb+9IIA1nT8bPChiLUtDvadMuyk9Nv56hUQw==` |
| 1.1.2-rc.1, superseded | `gannet-contract-1.1.2-rc.1.tgz` | `5fea5d04690cc02c922af233e6b6c44979c5b0f9bbed861d239e41a4898067f2` | `sha512-yFkWEj9xsk8RCO1XSqypRqrCbuXezaXwWLL97H4/v3L+kbfpatjwNQkonRhM5/lYBkGcYyNb83G51U5iJt+C9Q==` |
| 1.1.1 | `gannet-contract-1.1.1.tgz` | `9087474fde11f724c291790ebba6d049804cad0cf59b7f11f606fc80e3c69a08` | `sha512-Ta9LPzt207RhkMB/YUUFklbedwEuWPqCLBGLg+LE0275+RDr6QJfOcguoz69ubE1WZryo7TulGwEw/AY9U9x3g==` |
| 1.1.0, withdrawn | `gannet-contract-1.1.0.tgz` | `6e4c21413d0ce9c41c9a0b08917394c3f94c7e7cb2ca4df5da90cb7aaa2bc156` | `sha512-gvrKdzrm8UTqM1mb346skVuIxV5p2PwoePttXTEq6hFeFVBEkHc12+yPXCjIOaUbib+SperRPJV740T0Dr4Jiw==` |

1.1.0 accepted amounts above 9223372.036854775807, which Rust cannot store. Do not vendor it.
1.1.2-rc.4 is an unreviewed candidate that is not published anywhere. Keep vendoring 1.1.1 until a
review releases its successor. 1.1.2-rc.3 was never released: its errors repeated identifiers from
the response, such as another account or the event a correction named. 1.1.2-rc.2 was never released: `listReceipts` resolved to histories
no ledger records, such as a receipt of another account, an event twice, or a settle without its
hold. 1.1.2-rc.1 was never released either: it refused the request keys `.` and `..` instead of
fetching them. `packages` keeps the 1.1.1 and 1.1.2-rc.1 to rc.3 tarballs byte for byte, and
`cargo test` checks each against its `.sha256`.

The package holds `package.json`, `index.d.ts` and `index.js`: ESM with no dependencies. It exports
`parseReceipt`, `parseReceipts`, `parseCatalog`, `parseQuote`, `parseError`, `createClient`,
`ContractError`, `ApiError`, `openapi`, `version` and `fixtures`. `fixtures` holds the exact files
of the current version and 1.0.0 by path. Nothing else imports it, so a bundler drops it from a
production build.

Each decoder reads the response text, keeping the source text of every number, and checks the
result against the embedded OpenAPI schemas. On any damage it throws `ContractError` with a JSONPath
such as `$.lines[0].quantity`. Damage includes a missing field, an unknown enum value, money that is
not a 12-decimal string of at most 9223372.036854775807, and an integer beyond ±(2^53 - 1) or
written as anything but plain digits. The money pattern comes from `Amount::MAX` and accepts exactly
what `Amount::parse` accepts, leading zeros included. Only fields the schema types as `Amount` are
checked as money. Money stays the string that arrived, and every value is what `JSON.parse` returns.
The decoders read any valid document of their shape.

`createClient({ baseUrl, fetch })` has one method per operation and rejects with `ApiError` (status,
code, message) or `ContractError`. It reads each body as bytes and refuses any that are not UTF-8 or
start with a byte order mark, which `response.text()` would replace or drop. A custom `fetch` must
therefore resolve to a `Response`, or an object with `ok`, `status` and `arrayBuffer()`. Without
`arrayBuffer()` the client throws a `TypeError` that says so, and it never falls back to `text()`.

The client also checks that the body answers its own request. `getQuote` resolves only to the quote
for that tier and seat count. `listReceipts` resolves only to a history the ledger could have
recorded for that request: at least one receipt, every one for that request and the account of the
first, in ascending `sequence` with no event twice. It opens with the hold or denial whose event is
the request, and a denial ends it. A hold goes pending at most once, then settles or releases once,
and only a settle takes corrections, each naming that settle. These are the rules `src/ledger.rs`
and `src/schema.sql` enforce. A history read while the request is open stops early, which the
client accepts.

A `ContractError` has the JSONPath of the first damage and what the contract expects there. It
never repeats an identifier from the response, which a website may show while it withholds the
receipts themselves. A member name the contract does not define appears in the path as `*`, and
an expectation names a position such as `$[0]`, or the request, tier or seat count the caller
passed, instead of an account, event or sequence from the response. `ApiError` carries the
server's error body, whose `code` and `message` the server writes for the caller.

The client cannot know which account the caller expects, or see a receipt left out where the rest
still reads as a history, such as a pending before its settle or the latest correction. The caller
compares `account` with the account it asked for, and the history with records it trusts, such as
a manifest, before relying on it being complete.

`listReceipts` fetches `/v1/receipts/{request}` with the key percent-encoded once, so `%2e` travels as
`%252e` and `a/b` as `a%2Fb`. A URL drops the path segments `.` and `..`, so for exactly those two
keys it fetches `/v1/receipts?request=.` and `?request=..`. `receipts_target` in `src/api.rs` builds
these URLs and `receipts_request` reads one back to its key, refusing a duplicate or extra parameter,
a second path segment and `.` or `..` in the path. `contract/v1/requests.json` lists the URL for keys
that are easy to get wrong. `cargo test --test transport` stores distinct histories for those keys in
two accounts, one of each shape a ledger records, reopens SQLite, serves it on 127.0.0.1 and reads
every history back through the packaged client and Node's `fetch`, byte for byte. It does the same
for every run of up to four ledger operations on one request, 2800 runs in 11 shapes, and serves
fourteen substituted or impossible histories. The client refuses each without repeating an account,
event or sequence it holds, where 1.1.2-rc.2 resolved eight and 1.1.2-rc.3 repeated values in six.

### What the decoders refuse beyond `JSON.parse`

Rust reads a body as the client does with `api::from_wire`: serde's typed reading after a pass over
the whole body. `tests/contract.rs` checks both readers at every integer, string and member of every
committed instance, and malformed bytes and unknown members at each instance's top level.

- Schema requirements. An integer field holds an integer of at most 2^53 - 1 in magnitude.
  `5.0000000000000001`, `4.99999999999999999` and `1e-400` are not integers, but a double rounds
  them to 5, 5 and 0, so the client checks each number as written, not the double. An optional
  member, `plans` or `burst` in a catalog, is absent or a value, never `null`. Rust 1.1.1 read
  `null` as absent.
- Compatibility choices, stricter than JSON Schema, that both readers enforce anywhere in the body,
  members no type knows included. An integer field takes plain digits only, so not `5.0`, `5e0` or
  `-0`, which JSON Schema counts as integers. The body is UTF-8 with no byte order mark. No object
  names a member twice, no text holds a lone surrogate, no number exceeds the range of a double,
  and no document nests more than 127 arrays and objects, the limit of `serde_json::Value`.
- Residual differences. A decoder called directly takes text, so it cannot see bytes that
  `response.text()` already replaced or dropped. Decode with `new TextDecoder('utf-8', { fatal: true,
  ignoreBOM: true })` first, or use the fetch client. The client keeps an unknown number as the
  nearest double, as `JSON.parse` does. Plain `serde_json::from_slice` still skips unknown members
  unread, so Rust code reading a response must use `from_wire`.

### Vendor and pin it in the website

```
gh run download <run-id> -R TogetherWeOwn/gannet-core -n gannet-contract-1.1.1 -D vendor
echo "9087474fde11f724c291790ebba6d049804cad0cf59b7f11f606fc80e3c69a08  vendor/gannet-contract-1.1.1.tgz" | sha256sum -c
npm install ./vendor/gannet-contract-1.1.1.tgz
```

Commit the tarball, `package.json` (`"@gannet/contract": "file:vendor/gannet-contract-1.1.1.tgz"`)
and `package-lock.json`. The lock records `"integrity": "sha512-Ta9LPzt207RhkMB/YUUFklbedwEuWPqCLBGLg+LE0275+RDr6QJfOcguoz69ubE1WZryo7TulGwEw/AY9U9x3g=="`, so `npm ci` refuses
a tarball with any other bytes. `tests/node` here consumes the package the same way.

### Rebuild it from a commit

```
git checkout <commit>
cargo run --locked --bin gannet-contract -- pack target/package
(cd target/package && sha256sum -c ../../packages/gannet-contract-<version>.tgz.sha256)
```

`src/client.rs` writes the tarball itself, so the same commit gives the same bytes on any machine.
Entries are in path order under `package/`, with mode 0644, uid and gid 0, mtime
1985-10-26T08:15:00Z, ustar headers and a gzip header without a timestamp. `scripts/check.sh`
rebuilds it, checks the committed hash and this table, and compares the unpacked files with
`packages/contract`. CI then uploads it as the workflow artifact `gannet-contract-<version>`.

### Read the previous version

1.0.0 is `contract/v1` as committed at `b14ab82`, kept byte for byte in `contract/releases/1.0.0`.
Its `SHA256SUMS` hashes to `9a1718fb7742c62edd00c2759f689a739a36a9c93bb1849e448467cdd1f9431c`.
The package carries the same files as `fixtures['1.0.0']`, for example
`fixtures['1.0.0']['fixtures/held.json']`. The decoders read them, and a 1.0.0 catalog has
no `plans` or `burst`.

### Change the contract

Edit the Rust types and run `cargo run --locked --bin gannet-contract`. Commit `contract/v1`,
`packages/contract`, the `.sha256` file and the table above together. Add fields as optional, so
1.0.0 documents stay valid, and migrate consumers before removing anything. Once a tarball has
left CI, any change to the package needs a new version.

### Account file recovery

Keep each account’s ledger and access file on the same durable local filesystem.
The account writer requires SQLite DELETE journals and FULL synchronization or
stronger. One transaction writes a fresh shared checkpoint with each access
journal entry, including permission edits and spend reservations. Ledger-only
operations leave the checkpoint alone. Native access v3 adds job limits, burst
grants and confirmed ends. Opening an existing paired v2 account verifies the
account, checkpoints, member and spend layouts and receipts before upgrading.
The format change and both checkpoint updates commit together. Preview v1 and
the unpaired preview also labeled v2 require verified recovery. Never invent a
checkpoint or relabel a file. The single-file Worker has its own upgrade path.

Pause writers and save both closed files together. To return to the paired v2
writer, run `Accounts::downgrade` with v3 before starting v2. Any stored job
limit, burst grant or confirmed end blocks this step, including on inactive
members or closed requests. On refusal keep v3 or take access offline. With
access offline, keep its file intact and use only the v1 ledger for financial
operations. Resume with the matching writer to reconcile intervening refunds.
Never serve with a preview writer. A matching pair proves consistency only.
Verify the backup, replay later durable events including membership changes,
and verify a single active writer before resuming service.

### Private developer journey

`POST /v1/chat` takes a question, measures it and streams the answer from a
simulated supplier. See [Prompts in the gateway](crates/gateway/PROMPTS.md) for
the request, the limits, the credentials and what a real supplier still needs.

The gateway exposes authenticated `GET /v1/receipts/{request}` with the unchanged
rc.4 history and error formats. Dot keys use the query form above. An owner
can read all requests. A member can read only their own, including denials
that never reached a supplier.

In isolated synthetic mode, bind Web privately to this Worker. Give the
two Workers a distinct shared `WEB_KEY` of at least 32 random bytes. Keep
`SYSTEM_KEY` with Core and the test controller. Equal keys disable both doors.
Web signs POST requests under `/web/` with the exact path and body, as in
`crates/gateway/src/system.rs`. The body identifies the session's user
(`by`) and membership `generation` as a decimal string. Each operation
checks the current grant inside the account transaction.

- `dashboard` returns the account balance, active models key IDs and the
  last 20 visible requests with event identities. Supply `request` to look
  up an older manifest.
- `receipts` requires `request` and returns the same rc.4 array.
- `keys/issue` creates a models key. `keys/rotate` and `keys/revoke` take
  the public `key` ID of the caller's own models key. Only issue and rotate
  return a bearer token. A lost response requires checking the key list.

After building the Worker and installing the locked gateway dependencies,
run `node test/run.mjs --only t5_web --routes direct,proxy --no-lossy --out "$(mktemp -d)/state"`
from `crates/gateway` for the focused synthetic check. Keep its temporary
data private. The path must be fresh as the runner clears it. The first
dashboard of an account adds the table, triggers and indexes in
`crates/gateway/src/web.sql`. It reads the account's history once. Later
dashboards read the same few rows however long the history gets. An older
Worker keeps the table right, so neither direction needs a migration. Keep
deployments, real suppliers and final liability for indeterminate usage on
hold.
