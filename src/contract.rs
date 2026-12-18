use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::catalog::{Catalog, Item, MachineSize, PRICE_VERSION, Usage};
use crate::ledger::{Correction, Credit, Hold, Ledger, Source, Store};
use crate::money::Amount;
use crate::receipt::{
    AccountId, CorrectionReason, EventKey, PendingReason, Receipt, ReleaseReason, RequestKey,
};

pub const FIXTURE_CLOCK_MS: i64 = 1_797_573_600_000;
pub const FIXTURE_ACCOUNT: &str = "acct_fixture";

pub fn generate() -> Vec<(String, Vec<u8>)> {
    let mut files = BTreeMap::new();
    files.insert(
        "receipt.schema.json".to_owned(),
        pretty(&schemars::schema_for!(Receipt)),
    );
    files.insert(
        "catalog.schema.json".to_owned(),
        pretty(&schemars::schema_for!(Catalog)),
    );
    files.insert("catalog.json".to_owned(), pretty(Catalog::current()));
    for (name, receipt) in fixtures() {
        files.insert(format!("fixtures/{name}.json"), pretty(&receipt));
    }
    let sums: String = files
        .iter()
        .map(|(path, bytes)| format!("{}  {path}\n", hex(&Sha256::digest(bytes))))
        .collect();
    files.insert("SHA256SUMS".to_owned(), sums.into_bytes());
    files.into_iter().collect()
}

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

fn fixtures() -> Vec<(&'static str, Receipt)> {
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
    .unwrap();
    l.credit(
        &evt("evt-topup-wallet"),
        &Credit {
            source: Source::Wallet,
            amount: usd("5.000000000000"),
        },
    )
    .unwrap();

    let held = hold(&mut l, "req-held", deepseek(), "0.010000000000");

    hold(&mut l, "req-settled", deepseek(), "0.010000000000");
    let usage = Usage::Tokens {
        input: 8,
        output: 26_310,
        cached: 300,
    };
    let settled = l
        .settle(&req("req-settled"), &evt("evt-settled"), &usage)
        .unwrap();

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
        .unwrap();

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
        .unwrap();

    let denied = hold(&mut l, "req-denied", deepseek(), "100.000000000000");

    hold(&mut l, "req-corrected", deepseek(), "0.010000000000");
    let usage = Usage::Tokens {
        input: 4_000,
        output: 1_000,
        cached: 0,
    };
    l.settle(&req("req-corrected"), &evt("evt-corrected-settle"), &usage)
        .unwrap();
    let refund = Correction {
        refund: usd("0.000760000000"),
        reason: CorrectionReason::BillingError,
    };
    let corrected = l
        .correct(&req("req-corrected"), &evt("evt-corrected"), &refund)
        .unwrap();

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
        .unwrap();

    vec![
        ("held", held),
        ("settled", settled),
        ("settled-split", settled_split),
        ("released", released),
        ("pending", pending),
        ("denied", denied),
        ("corrected", corrected),
    ]
}

fn hold(ledger: &mut Ledger, request: &str, item: Item, max: &str) -> Receipt {
    let hold = Hold {
        price_version: PRICE_VERSION.into(),
        item,
        max: usd(max),
    };
    ledger.hold(&req(request), &hold).unwrap()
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
