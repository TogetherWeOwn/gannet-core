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
GANNET_EVIDENCE_DIR=/some/dir cargo test      # keep each test's SQLite files for inspection
```

GitHub Actions runs `scripts/check.sh` as the check `gannet-core-check` on every pull request,
merge queue group and push to `main`. It has no path filter, so a change to issue forms alone
still gets the check.

## Contract package

`@gannet/contract` is the OpenAPI document, TypeScript types, decoders and fetch client for the
website. `gannet-contract` generates it from the same Rust types as `contract/v1`.

| Version | File | SHA-256 | npm integrity |
| --- | --- | --- | --- |
| 1.1.2-rc.1, unpublished candidate | `gannet-contract-1.1.2-rc.1.tgz` | `5fea5d04690cc02c922af233e6b6c44979c5b0f9bbed861d239e41a4898067f2` | `sha512-yFkWEj9xsk8RCO1XSqypRqrCbuXezaXwWLL97H4/v3L+kbfpatjwNQkonRhM5/lYBkGcYyNb83G51U5iJt+C9Q==` |
| 1.1.1 | `gannet-contract-1.1.1.tgz` | `9087474fde11f724c291790ebba6d049804cad0cf59b7f11f606fc80e3c69a08` | `sha512-Ta9LPzt207RhkMB/YUUFklbedwEuWPqCLBGLg+LE0275+RDr6QJfOcguoz69ubE1WZryo7TulGwEw/AY9U9x3g==` |
| 1.1.0, withdrawn | `gannet-contract-1.1.0.tgz` | `6e4c21413d0ce9c41c9a0b08917394c3f94c7e7cb2ca4df5da90cb7aaa2bc156` | `sha512-gvrKdzrm8UTqM1mb346skVuIxV5p2PwoePttXTEq6hFeFVBEkHc12+yPXCjIOaUbib+SperRPJV740T0Dr4Jiw==` |

1.1.0 accepted amounts above 9223372.036854775807, which Rust cannot store. Do not vendor it.
1.1.2-rc.1 is an unreviewed candidate that is not published anywhere. Keep vendoring 1.1.1 until a
review releases its successor.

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
code, message) or `ContractError`. It also checks that the body answers its own request: `getQuote`
resolves only to the quote for that tier and seat count, and `listReceipts` only to at least one
receipt, each for that request, in ascending `sequence`. A request key of `.` or `..` is refused
before fetching, because a URL resolves those segments away.

### What the decoders refuse beyond `JSON.parse`

`tests/contract.rs` checks the first two groups at every integer, string and member of every
committed instance, and the third at each instance's top level, in Rust and the generated client.

- Schema requirements. An integer field holds an integer of at most 2^53 - 1 in magnitude.
  `5.0000000000000001`, `4.99999999999999999` and `1e-400` are not integers, but a double rounds
  them to 5, 5 and 0, so the client checks each number as written, not the double. An optional
  member, `plans` or `burst` in a catalog, is absent or a value, never `null`. Rust read `null` as
  absent until 1.1.2-rc.1.
- Compatibility choices that follow serde where JSON Schema is looser. An integer field takes plain
  digits only, so not `5.0`, `5e0` or `-0`, which JSON Schema counts as integers. No object names a
  member twice, no text holds a lone surrogate, no number exceeds the range of a double, and no
  document nests more than 127 arrays and objects, the limit of `serde_json::Value`.
- Residual differences. Rust skips an unknown member without reading it, except in a receipt, which
  buffers unknown members for `#[serde(flatten)]`. So a quote, catalog or error body whose unknown
  member holds a lone surrogate, `1e400` or 128 levels of nesting reads in Rust and fails in the
  client, while a receipt fails in both. An unknown member named twice reads in Rust and fails in
  the client for every type. Unknown numbers become the nearest double, as with `JSON.parse`.
  `fetch`'s `response.text()` drops a leading byte order mark and replaces invalid UTF-8 with U+FFFD
  before the client sees the text. Rust refuses both.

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
