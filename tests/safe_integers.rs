#![allow(clippy::unwrap_used)]

mod common;

use common::*;
use gannet_core::catalog::{Catalog, Line, Meter, Per, Usage};
use gannet_core::int::MAX_SAFE;
use gannet_core::ledger::{LedgerError, Store};
use gannet_core::money::Amount;
use gannet_core::receipt::Receipt;

const UNSAFE: u64 = MAX_SAFE + 2;

fn cached(n: u64) -> Usage {
    Usage::Tokens {
        input: 0,
        output: 0,
        cached: n,
    }
}

fn seed_next_sequence(t: &TestStore, account: &str, next: u64) {
    let conn = rusqlite::Connection::open(t.file(account)).unwrap();
    conn.execute(
        "INSERT INTO entry (seq, event_key, fingerprint, kind, monthly_available, monthly_held,
                            wallet_available, wallet_held, recorded_at_ms)
         VALUES (?1, 'seed', 'seed', 'credit', 0, 0, 0, 0, 0)",
        [next as i64 - 1],
    )
    .unwrap();
}

#[test]
fn an_unsafe_usage_quantity_is_refused_before_settling() {
    let t = TestStore::new("an_unsafe_usage_quantity_is_refused_before_settling");
    let mut ledger = t.open("acct_a");
    ledger
        .credit(&evt("grant"), &monthly("1.000000000000"))
        .unwrap();
    ledger
        .hold(&req("req-1"), &model_hold("0.010000000000"))
        .unwrap();
    drop(ledger);
    let before = t.dump("acct_a");

    for quantity in [UNSAFE, u64::MAX] {
        let settled = t
            .open("acct_a")
            .settle(&req("req-1"), &evt("done-1"), &cached(quantity));
        assert!(
            matches!(settled, Err(LedgerError::UnsafeInteger)),
            "{settled:?}"
        );
        assert_eq!(t.dump("acct_a"), before);
    }

    let settled = t
        .open("acct_a")
        .settle(&req("req-1"), &evt("done-1"), &cached(300))
        .unwrap();
    assert_eq!(count_kind(&t, "acct_a", "settle"), 1);
    assert_eq!(json(&settled).matches("\"quantity\":300").count(), 1);
}

#[test]
fn the_pricing_function_never_builds_an_unsafe_line() {
    let one_pico = Amount::from_pico(1).unwrap();
    let line = Line::price(Meter::CachedTokens, MAX_SAFE, one_pico, Per::MillionTokens).unwrap();
    assert_eq!(line.quantity.get(), MAX_SAFE);
    assert!(Line::price(Meter::CachedTokens, UNSAFE, one_pico, Per::MillionTokens).is_err());
    assert!(Catalog::current().models.iter().all(|m| {
        let item = gannet_core::catalog::Item::Model {
            model: m.id.clone(),
        };
        Catalog::current().price(&item, &cached(UNSAFE)).is_err()
    }));
}

#[test]
fn the_last_safe_sequence_is_issued_and_the_next_is_refused() {
    let t = TestStore::new("the_last_safe_sequence_is_issued_and_the_next_is_refused");
    t.open("acct_a")
        .credit(&evt("grant"), &monthly("1.000000000000"))
        .unwrap();
    seed_next_sequence(&t, "acct_a", MAX_SAFE);

    let mut ledger = t.open("acct_a");
    let last = ledger
        .hold(&req("req-last"), &model_hold("0.010000000000"))
        .unwrap();
    assert_eq!(last.sequence.get(), MAX_SAFE);
    let balance = ledger.balance().unwrap();
    drop(ledger);
    let before = t.dump("acct_a");

    let mut ledger = t.open("acct_a");
    for refused in [
        ledger.hold(&req("req-next"), &model_hold("0.010000000000")),
        ledger.hold(&req("req-denied"), &model_hold("100.000000000000")),
        ledger.settle(&req("req-last"), &evt("done-last"), &cached(300)),
    ] {
        assert!(
            matches!(refused, Err(LedgerError::UnsafeInteger)),
            "{refused:?}"
        );
    }
    assert_eq!(ledger.balance().unwrap(), balance);
    assert_eq!(
        ledger.receipts(&req("req-last")).unwrap(),
        vec![last.clone()]
    );
    assert!(matches!(
        ledger.hold(&req("req-last"), &model_hold("0.010000000000")),
        Ok(replay) if replay == last
    ));
    drop(ledger);
    assert_eq!(t.dump("acct_a"), before);
}

#[test]
fn a_clock_past_the_limit_refuses_the_receipt() {
    for (name, clock) in [
        ("future", (|| MAX_SAFE as i64 + 1) as fn() -> i64),
        ("past", || -(MAX_SAFE as i64) - 1),
    ] {
        let t = TestStore::new(&format!(
            "a_clock_past_the_limit_refuses_the_receipt_{name}"
        ));
        t.open("acct_a")
            .credit(&evt("grant"), &monthly("1.000000000000"))
            .unwrap();
        let before = t.dump("acct_a");
        let skewed = Store {
            clock,
            ..at(t.dir(), std::time::Duration::from_secs(5))
        };
        let held = skewed
            .open(&acct("acct_a"))
            .unwrap()
            .hold(&req("req-1"), &model_hold("0.010000000000"));
        assert!(matches!(held, Err(LedgerError::UnsafeInteger)), "{held:?}");
        assert_eq!(t.dump("acct_a"), before);
    }
}

#[test]
fn receipts_with_unsafe_integers_never_deserialize() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("contract/v1/fixtures");
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
    let held = read("held.json");
    let settled = read("settled.json");
    let corrected = read("corrected.json");
    for (fixture, field, safe) in [
        (&held, "\"sequence\": 3,", "3"),
        (&held, "\"recorded_at_ms\": 1797573600000,", "1797573600000"),
        (&settled, "\"quantity\": 26310,", "26310"),
        (&corrected, "\"sequence\": 12\n", "12"),
    ] {
        assert_eq!(fixture.matches(field).count(), 1, "{field}");
        let with = |n: &str| fixture.replace(field, &field.replace(safe, n));
        assert!(serde_json::from_str::<Receipt>(&with(&MAX_SAFE.to_string())).is_ok());
        for unsafe_value in [
            UNSAFE.to_string(),
            (MAX_SAFE + 1).to_string(),
            format!("-{UNSAFE}"),
        ] {
            let parsed = serde_json::from_str::<Receipt>(&with(&unsafe_value));
            assert!(parsed.is_err(), "{field} = {unsafe_value} was accepted");
        }
    }
}
