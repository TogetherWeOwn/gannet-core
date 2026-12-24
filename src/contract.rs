use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::api::{ErrorBody, Receipts, openapi, receipts_target};
use crate::catalog::{Catalog, Item, MachineSize, PRICE_VERSION, Usage};
use crate::client;
use crate::int::MAX_SAFE;
use crate::ledger::{Correction, Credit, Hold, Ledger, LedgerError, Source, Store};
use crate::money::Amount;
use crate::plan::{InvalidSeats, Quote, Seats, TierId, quote};
use crate::receipt::{
    AccountId, CorrectionReason, ErrorCode, EventKey, PendingReason, Receipt, ReleaseReason,
    RequestKey,
};

/// Request keys whose URLs are easy to get wrong: the dot segments, their escapes taken literally,
/// and characters a URL treats as delimiters.
pub const REQUEST_NAMES: [&str; 22] = [
    ".",
    "..",
    "...",
    ".%2e",
    "%2e",
    "%2E",
    "%2e%2e",
    "%2E%2E",
    "%252e",
    "a/b",
    "a/../b",
    "./a",
    "a+b",
    "a&b",
    "a=b",
    "a?b#c",
    "a%b",
    "%",
    "\\",
    "~!*'()",
    "req-held",
    "req-settled",
];

pub const FIXTURE_CLOCK_MS: i64 = 1_797_573_600_000;
pub const FIXTURE_ACCOUNT: &str = "acct_fixture";

/// Generated directories, replaced whole by `gannet-contract`.
pub const CONTRACT_DIR: &str = "contract/v1";
pub const PACKAGE_DIR: &str = "packages/contract";
/// The contract as committed at b14ab82, frozen byte for byte.
pub const PREVIOUS_DIR: &str = "contract/releases/1.0.0";

/// Every generated file, keyed by its path from the repository root.
pub fn generate() -> BTreeMap<String, Vec<u8>> {
    let openapi = openapi();
    let current = contract(&openapi);
    let previous = read_tree(&repo().join(PREVIOUS_DIR)).expect("read the previous release");
    let package = client::package(&openapi, &current, &previous);
    let sum = format!(
        "{}  {}\n",
        hex(&Sha256::digest(client::tarball(&package))),
        client::TARBALL
    );
    let mut files = BTreeMap::new();
    for (dir, tree) in [(CONTRACT_DIR, current), (PACKAGE_DIR, package)] {
        files.extend(
            tree.into_iter()
                .map(|(path, bytes)| (format!("{dir}/{path}"), bytes)),
        );
    }
    files.insert(
        format!("packages/{}.sha256", client::TARBALL),
        sum.into_bytes(),
    );
    files
}

/// The package directory as `client::tarball` packs it.
pub fn package_tree(files: &BTreeMap<String, Vec<u8>>) -> BTreeMap<String, Vec<u8>> {
    let prefix = format!("{PACKAGE_DIR}/");
    files
        .iter()
        .filter_map(|(path, bytes)| Some((path.strip_prefix(&prefix)?.to_owned(), bytes.clone())))
        .collect()
}

pub fn repo() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

/// One instance in `cases.json`: the decoder that reads `file`, and the JSONPath of the first
/// damage, or `null` for a valid response.
#[derive(Serialize)]
struct Case {
    file: String,
    decoder: &'static str,
    error_path: Option<&'static str>,
}

fn contract(openapi: &Value) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut cases = Vec::new();
    let mut add = |files: &mut BTreeMap<String, Vec<u8>>, file: String, decoder, bytes| {
        cases.push(Case {
            file: file.clone(),
            decoder,
            error_path: None,
        });
        files.insert(file, bytes);
    };

    files.insert("openapi.json".to_owned(), pretty(openapi));
    files.insert(
        "receipt.schema.json".to_owned(),
        pretty(&schemars::schema_for!(Receipt)),
    );
    files.insert(
        "catalog.schema.json".to_owned(),
        pretty(&schemars::schema_for!(Catalog)),
    );
    files.insert(
        "quote.schema.json".to_owned(),
        pretty(&schemars::schema_for!(Quote)),
    );
    files.insert(
        "error.schema.json".to_owned(),
        pretty(&schemars::schema_for!(ErrorBody)),
    );
    add(
        &mut files,
        "catalog.json".into(),
        "catalog",
        pretty(Catalog::current()),
    );

    let (receipts, lists) = fixtures();
    for (name, receipt) in &receipts {
        add(
            &mut files,
            format!("fixtures/{name}.json"),
            "receipt",
            pretty(receipt),
        );
    }
    for (request, list) in &lists {
        let name = match *request {
            "." => "dot",
            ".." => "dot-dot",
            other => other,
        };
        add(
            &mut files,
            format!("receipts/{name}.json"),
            "receipts",
            pretty(list),
        );
    }
    // The URL `listReceipts` fetches for each key, from `receipts_target`.
    let targets: Vec<Value> = REQUEST_NAMES
        .iter()
        .map(|key| json!({ "request": key, "target": receipts_target(&req(key)) }))
        .collect();
    files.insert("requests.json".to_owned(), pretty(&targets));
    for (tier, seats) in TierId::ALL.map(|t| (t, 1)).into_iter().chain([
        (TierId::Usd20, 5),
        (TierId::Usd20, 20),
        (TierId::Usd100, 6),
        (TierId::Usd2000, 3),
    ]) {
        let q = quote(tier, Seats::new(seats).expect("fixture seats")).expect("fixture quote");
        let name = serde_json::to_value(tier).expect("tier id");
        let name = name.as_str().expect("tier ids are strings");
        add(
            &mut files,
            format!("quotes/{name}x{seats}.json"),
            "quote",
            pretty(&q),
        );
    }
    for (name, code, message) in [
        (
            "unknown-request",
            "unknown_request",
            LedgerError::UnknownRequest.to_string(),
        ),
        ("invalid-seats", "invalid_seats", InvalidSeats.to_string()),
    ] {
        let body = ErrorBody {
            code: ErrorCode::parse(code).expect("snake_case code"),
            message,
        };
        add(
            &mut files,
            format!("errors/{name}.json"),
            "error",
            pretty(&body),
        );
    }

    for (name, decoder, base, error_path, damage) in damages() {
        let file = format!("damaged/{name}.json");
        let base = String::from_utf8(files[base].clone()).expect("fixtures are UTF-8");
        let bytes = match damage {
            Damage::Set(pointer, value) => {
                let mut json: Value = serde_json::from_str(&base).expect("fixture is JSON");
                *json.pointer_mut(pointer).expect("damaged field exists") = value;
                pretty(&json)
            }
            Damage::Remove(key) => {
                let mut json: Value = serde_json::from_str(&base).expect("fixture is JSON");
                json.as_object_mut()
                    .expect("object")
                    .remove(key)
                    .expect("removed field exists");
                pretty(&json)
            }
            Damage::Text(from, to) => {
                assert_eq!(base.matches(from).count(), 1, "{name}");
                base.replacen(from, to, 1).into_bytes()
            }
            Damage::Truncate => base.as_bytes()[..base.len() / 2].to_vec(),
        };
        files.insert(file.clone(), bytes);
        cases.push(Case {
            file,
            decoder,
            error_path: Some(error_path),
        });
    }
    files.insert("cases.json".to_owned(), pretty(&cases));

    let sums: String = files
        .iter()
        .map(|(path, bytes)| format!("{}  {path}\n", hex(&Sha256::digest(bytes))))
        .collect();
    files.insert("SHA256SUMS".to_owned(), sums.into_bytes());
    files
}

enum Damage {
    Set(&'static str, Value),
    Remove(&'static str),
    Text(&'static str, &'static str),
    Truncate,
}

fn damages() -> Vec<(
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    Damage,
)> {
    let unsafe_int = json!(MAX_SAFE + 2);
    let held = "fixtures/held.json";
    let settled = "fixtures/settled.json";
    vec![
        (
            "missing-field",
            "receipt",
            held,
            "$.balance",
            Damage::Remove("balance"),
        ),
        (
            "unknown-status",
            "receipt",
            held,
            "$.status",
            Damage::Set("/status", json!("refunded")),
        ),
        (
            "wrong-contract",
            "receipt",
            held,
            "$.contract",
            Damage::Set("/contract", json!("gannet.receipt.v2")),
        ),
        (
            "money-as-number",
            "receipt",
            held,
            "$.held.total",
            Damage::Set("/held/total", json!(0.01)),
        ),
        (
            "money-11-decimals",
            "receipt",
            held,
            "$.held.total",
            Damage::Set("/held/total", json!("0.01000000000")),
        ),
        (
            "unsafe-sequence",
            "receipt",
            held,
            "$.sequence",
            Damage::Set("/sequence", unsafe_int.clone()),
        ),
        (
            "unsafe-recorded-at",
            "receipt",
            held,
            "$.recorded_at_ms",
            Damage::Set("/recorded_at_ms", unsafe_int.clone()),
        ),
        (
            "unsafe-quantity",
            "receipt",
            settled,
            "$.lines[1].quantity",
            Damage::Set("/lines/1/quantity", unsafe_int.clone()),
        ),
        (
            "fractional-quantity",
            "receipt",
            settled,
            "$.lines[0].quantity",
            Damage::Set("/lines/0/quantity", json!(8.5)),
        ),
        (
            "unsafe-corrects-sequence",
            "receipt",
            "fixtures/corrected.json",
            "$.corrects.sequence",
            Damage::Set("/corrects/sequence", unsafe_int.clone()),
        ),
        (
            "malformed-json",
            "receipt",
            held,
            "$",
            Damage::Text("\"sequence\": 3,", "\"sequence\": 3,,"),
        ),
        ("truncated", "receipt", held, "$", Damage::Truncate),
        (
            "receipts-unsafe-sequence",
            "receipts",
            "receipts/req-settled.json",
            "$[1].sequence",
            Damage::Set("/1/sequence", unsafe_int.clone()),
        ),
        (
            "catalog-money-as-number",
            "catalog",
            "catalog.json",
            "$.plans[0].seat_price",
            Damage::Set("/plans/0/seat_price", json!(20)),
        ),
        (
            "quote-unsafe-tokens",
            "quote",
            "quotes/usd20x5.json",
            "$.limits.tokens_per_minute",
            Damage::Set("/limits/tokens_per_minute", unsafe_int),
        ),
        (
            "quote-unknown-tier",
            "quote",
            "quotes/usd20x5.json",
            "$.tier",
            Damage::Set("/tier", json!("usd30")),
        ),
        (
            "error-missing-code",
            "error",
            "errors/unknown-request.json",
            "$.code",
            Damage::Remove("code"),
        ),
        (
            "amount-over-max",
            "receipt",
            settled,
            "$.balance.wallet",
            Damage::Set("/balance/wallet", json!(OVER_MAX)),
        ),
        (
            "amount-over-max-leading-zeros",
            "receipt",
            settled,
            "$.lines[0].unit_price",
            Damage::Set("/lines/0/unit_price", json!(format!("000{OVER_MAX}"))),
        ),
        (
            "receipts-amount-over-max",
            "receipts",
            "receipts/req-settled.json",
            "$[0].held.monthly",
            Damage::Set("/0/held/monthly", json!(OVER_MAX)),
        ),
        (
            "catalog-amount-over-max",
            "catalog",
            "catalog.json",
            "$.models[0].input",
            Damage::Set("/models/0/input", json!(OVER_MAX)),
        ),
        (
            "quote-amount-oversized",
            "quote",
            "quotes/usd100x6.json",
            "$.price",
            Damage::Set("/price", json!("9999999999999999999999.000000000000")),
        ),
    ]
}

/// One picodollar more than `Amount::MAX`.
const OVER_MAX: &str = "9223372.036854775808";

pub fn read_tree(dir: &Path) -> std::io::Result<BTreeMap<String, Vec<u8>>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                walk(root, &path, out)?;
            } else {
                let relative = path.strip_prefix(root).expect("walked under root");
                let name = relative
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                out.insert(name, std::fs::read(&path)?);
            }
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    if dir.exists() {
        walk(dir, dir, &mut out)?;
    }
    Ok(out)
}

type Lists = Vec<(&'static str, Receipts)>;

fn fixtures() -> (Vec<(&'static str, Receipt)>, Lists) {
    let tmp = tempfile::tempdir().expect("temp dir");
    let store = Store {
        dir: tmp.path().to_path_buf(),
        wait: Duration::from_secs(5),
        clock: || FIXTURE_CLOCK_MS,
    };
    let account = AccountId::parse(FIXTURE_ACCOUNT).expect("valid account");
    let mut l = store.open(&account).expect("open fixture ledger");
    let deepseek = || Item::Model {
        model: "deepseek-v4.1-flash-1214".into(),
    };

    l.credit(
        &evt("evt-grant-monthly"),
        &Credit {
            source: Source::Monthly,
            amount: usd("1.000000000000"),
        },
    )
    .expect("grant monthly fixture credit");
    l.credit(
        &evt("evt-topup-wallet"),
        &Credit {
            source: Source::Wallet,
            amount: usd("5.000000000000"),
        },
    )
    .expect("grant wallet fixture credit");

    let held = hold(&mut l, "req-held", deepseek(), "0.010000000000");

    hold(&mut l, "req-settled", deepseek(), "0.010000000000");
    let usage = Usage::Tokens {
        input: 8,
        output: 26_310,
        cached: 300,
    };
    let settled = l
        .settle(&req("req-settled"), &evt("evt-settled"), &usage)
        .expect("settle fixture hold");

    hold(
        &mut l,
        "req-released",
        Item::Machine {
            size: MachineSize::Default,
        },
        "0.100000000000",
    );
    let released = l
        .release(
            &req("req-released"),
            &evt("evt-released"),
            ReleaseReason::NotDispatched,
        )
        .expect("release fixture hold");

    hold(
        &mut l,
        "req-pending",
        Item::Model {
            model: "qwen3.8-27b".into(),
        },
        "0.050000000000",
    );
    let pending = l
        .mark_pending(
            &req("req-pending"),
            &evt("evt-pending"),
            PendingReason::UsageUnknown,
        )
        .expect("mark fixture hold pending");

    let denied = hold(&mut l, "req-denied", deepseek(), "100.000000000000");

    hold(&mut l, "req-corrected", deepseek(), "0.010000000000");
    let usage = Usage::Tokens {
        input: 4_000,
        output: 1_000,
        cached: 0,
    };
    l.settle(&req("req-corrected"), &evt("evt-corrected-settle"), &usage)
        .expect("settle corrected fixture hold");
    let refund = Correction {
        refund: usd("0.000760000000"),
        reason: CorrectionReason::BillingError,
    };
    let corrected = l
        .correct(&req("req-corrected"), &evt("evt-corrected"), &refund)
        .expect("correct fixture receipt");

    hold(
        &mut l,
        "req-split",
        Item::Machine {
            size: MachineSize::Large,
        },
        "2.000000000000",
    );
    let settled_split = l
        .settle(
            &req("req-split"),
            &evt("evt-split"),
            &Usage::MachineSeconds(18_000),
        )
        .expect("settle split fixture hold");

    // "." and ".." come last, so every receipt above keeps its sequence and balance.
    hold(&mut l, ".", deepseek(), "0.010000000000");
    let usage = Usage::Tokens {
        input: 12,
        output: 400,
        cached: 0,
    };
    l.settle(&req("."), &evt("evt-dot-settled"), &usage)
        .expect("settle dot fixture hold");
    hold(
        &mut l,
        "..",
        Item::Machine {
            size: MachineSize::Default,
        },
        "0.200000000000",
    );
    l.release(
        &req(".."),
        &evt("evt-dot-dot-released"),
        ReleaseReason::NotDispatched,
    )
    .expect("release dot-dot fixture hold");

    let lists = [
        "req-held",
        "req-settled",
        "req-split",
        "req-released",
        "req-pending",
        "req-denied",
        "req-corrected",
        ".",
        "..",
    ]
    .map(|request| {
        (
            request,
            Receipts(l.receipts(&req(request)).expect("read fixture receipts")),
        )
    })
    .into();
    let receipts = vec![
        ("held", held),
        ("settled", settled),
        ("settled-split", settled_split),
        ("released", released),
        ("pending", pending),
        ("denied", denied),
        ("corrected", corrected),
    ];
    (receipts, lists)
}

fn hold(ledger: &mut Ledger, request: &str, item: Item, max: &str) -> Receipt {
    let hold = Hold {
        price_version: PRICE_VERSION.into(),
        item,
        max: usd(max),
    };
    ledger
        .hold(&req(request), &hold)
        .expect("record fixture hold")
}

fn pretty<T: Serialize + ?Sized>(value: &T) -> Vec<u8> {
    let mut bytes = serde_json::to_vec_pretty(value).expect("contract values serialize");
    bytes.push(b'\n');
    bytes
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn usd(s: &str) -> Amount {
    Amount::parse(s).expect("valid amount")
}

fn req(s: &str) -> RequestKey {
    RequestKey::parse(s).expect("valid request key")
}

fn evt(s: &str) -> EventKey {
    EventKey::parse(s).expect("valid event key")
}
