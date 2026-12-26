#![allow(clippy::unwrap_used)]

mod common;

use common::*;
use gannet_core::catalog::{
    Catalog, Item, Line, MachineSize, Meter, PRICE_VERSION, Per, PriceError, Usage,
};
use gannet_core::int::MAX_SAFE;
use gannet_core::ledger::{Correction, Credit, Hold, Ledger, LedgerError, OpenError, Source};
use gannet_core::money::Amount;
use gannet_core::receipt::{
    Balance, CorrectionReason, Corrects, DenyReason, PendingReason, Receipt, ReleaseReason, Split,
    Status,
};

const BURST_BANDS_BP: [u128; 4] = [10_000, 11_000, 12_500, 15_000];

fn machine_hold(max: &str) -> Hold {
    Hold {
        price_version: PRICE_VERSION.into(),
        item: Item::Machine {
            size: MachineSize::Default,
        },
        max: usd(max),
    }
}

fn tokens(input: u64, output: u64, cached: u64) -> Usage {
    Usage::Tokens {
        input,
        output,
        cached,
    }
}

fn split(monthly: &str, wallet: &str) -> Split {
    Split::new(usd(monthly), usd(wallet)).unwrap()
}

fn balance(monthly: &str, wallet: &str, held: &str) -> Balance {
    let (monthly, wallet) = (usd(monthly), usd(wallet));
    Balance {
        monthly,
        wallet,
        held: usd(held),
        spendable: monthly.checked_add(wallet).unwrap(),
    }
}

fn charged(receipt: &Receipt) -> Split {
    match &receipt.status {
        Status::Settled { charged, .. } => *charged,
        other => panic!("not settled: {other:?}"),
    }
}

fn settle_once(ledger: &mut Ledger, request: &str, hold: Hold, usage: Usage) -> Receipt {
    ledger.hold(&req(request), &hold).unwrap();
    ledger
        .settle(&req(request), &evt(&format!("{request}-done")), &usage)
        .unwrap()
}

#[test]
fn one_call_costs_the_same_every_time() {
    let t = TestStore::new("one_call_costs_the_same_every_time");
    let mut ledger = t.open("acct_a");
    ledger
        .credit(&evt("grant"), &monthly("1.000000000000"))
        .unwrap();
    let call = tokens(4_000, 1_000, 0);
    let receipts: Vec<Receipt> = (0..1_000)
        .map(|i| {
            settle_once(
                &mut ledger,
                &format!("req-{i}"),
                model_hold("0.000760000000"),
                call,
            )
        })
        .collect();

    assert!(
        receipts
            .iter()
            .all(|r| charged(r).total == usd("0.000760000000"))
    );
    let summed = receipts
        .iter()
        .try_fold(Amount::ZERO, |sum, r| sum.checked_add(charged(r).total));
    assert_eq!(summed, Ok(usd("0.760000000000")));
    assert_eq!(
        ledger.balance().unwrap(),
        balance("0.240000000000", "0.000000000000", "0.000000000000")
    );

    let cached = settle_once(
        &mut ledger,
        "req-cached",
        model_hold("0.000000004800"),
        tokens(0, 0, 1),
    );
    assert_eq!(charged(&cached).total.to_string(), "0.000000004800");

    for (quantity, safe) in [
        (9_007_199_254_740_991, true),
        (9_007_199_254_740_992, false),
    ] {
        let priced = Line::price(
            Meter::CachedTokens,
            quantity,
            usd("0.000000000001"),
            Per::MillionTokens,
        );
        if safe {
            let wire = serde_json::to_value(priced.unwrap()).unwrap();
            assert_eq!(
                wire["quantity"],
                serde_json::json!(9_007_199_254_740_991_u64)
            );
            assert_eq!(wire["amount"], "0.009007199254");
        } else {
            assert!(
                matches!(priced, Err(PriceError::UnsafeInteger(_))),
                "{quantity}: {priced:?}"
            );
        }
    }
}

#[test]
fn every_catalog_rate_is_whole_picodollars_in_every_burst_band() {
    let catalog = Catalog::current();
    for model in &catalog.models {
        for rate in [model.input, model.output, model.cached] {
            for bp in BURST_BANDS_BP {
                let scaled = u128::from(rate.pico()) * bp;
                assert_eq!(
                    scaled % (10_000 * 1_000_000),
                    0,
                    "{} {rate} at {bp} bp",
                    model.id
                );
            }
        }
    }
    for machine in &catalog.machines {
        for bp in BURST_BANDS_BP {
            let scaled = u128::from(machine.hourly.pico()) * bp;
            assert_eq!(scaled % 10_000, 0, "{:?} at {bp} bp", machine.size);
        }
    }
}

#[test]
fn balances_past_two_to_the_53_stay_exact_through_storage_and_replay() {
    let as_js_number = |s: &str| usd(s).pico() as f64 as u64;
    assert_eq!(as_js_number("9007.199254740995"), 9_007_199_254_740_996);
    assert_eq!(as_js_number("12500.000000000001"), 12_500_000_000_000_000);

    for (credit, remaining) in [
        ("9007.199254740995", "9007.199254736195"),
        ("12500.000000000000", "12499.999999995200"),
        ("12500.000000000001", "12499.999999995201"),
    ] {
        let t = TestStore::new(&format!("large_balance_{credit}"));
        t.open("acct_a")
            .credit(&evt("grant"), &monthly(credit))
            .unwrap();
        let mut ledger = t.open("acct_a");
        assert_eq!(
            ledger.balance().unwrap(),
            balance(credit, "0.000000000000", "0.000000000000")
        );

        let receipt = settle_once(
            &mut ledger,
            "cached",
            model_hold("0.000000004800"),
            tokens(0, 0, 1),
        );
        let wire: serde_json::Value = serde_json::from_str(&json(&receipt)).unwrap();
        assert_eq!(wire["charged"]["total"], "0.000000004800", "{credit}");
        assert_eq!(wire["balance"]["monthly"], remaining, "{credit}");
        assert_eq!(wire["balance"]["spendable"], remaining, "{credit}");
        drop(ledger);

        let mut ledger = t.open("acct_a");
        let replay = ledger
            .settle(&req("cached"), &evt("cached-done"), &tokens(0, 0, 1))
            .unwrap();
        assert_eq!(json(&replay), json(&receipt));
        assert_eq!(
            ledger.balance().unwrap(),
            balance(remaining, "0.000000000000", "0.000000000000")
        );
        drop(ledger);
        assert_eq!(count_kind(&t, "acct_a", "settle"), 1);
    }
}

#[test]
fn overflow_is_an_error_and_writes_nothing() {
    let t = TestStore::new("overflow_is_an_error_and_writes_nothing");
    let mut ledger = t.open("acct_a");
    ledger
        .credit(&evt("grant"), &monthly("1.000000000000"))
        .unwrap();
    ledger
        .hold(&req("req-1"), &model_hold("0.010000000000"))
        .unwrap();
    drop(ledger);
    let before = t.dump("acct_a");

    let huge = t
        .open("acct_a")
        .settle(&req("req-1"), &evt("done-1"), &tokens(0, MAX_SAFE, 0));
    assert!(matches!(huge, Err(LedgerError::Overflow)), "{huge:?}");
    assert_eq!(t.dump("acct_a"), before);

    let topup = Credit {
        source: Source::Monthly,
        amount: Amount::MAX,
    };
    let past_max = t.open("acct_a").credit(&evt("topup"), &topup);
    assert!(
        matches!(past_max, Err(LedgerError::Overflow)),
        "{past_max:?}"
    );
    assert_eq!(t.dump("acct_a"), before);

    assert!(Amount::parse("9223372.036854775808").is_err());
    assert_eq!(t.dump("acct_a"), before);
}

#[test]
fn machine_seconds_floor_per_line() {
    let t = TestStore::new("machine_seconds_floor_per_line");
    let mut ledger = t.open("acct_a");
    ledger
        .credit(&evt("grant"), &monthly("1.000000000000"))
        .unwrap();
    let one = settle_once(
        &mut ledger,
        "req-1s",
        machine_hold("0.000027777777"),
        Usage::MachineSeconds(1),
    );
    assert_eq!(charged(&one).total.to_string(), "0.000027777777");
    let hour = settle_once(
        &mut ledger,
        "req-1h",
        machine_hold("0.100000000000"),
        Usage::MachineSeconds(3_600),
    );
    let Status::Settled { lines, .. } = &hour.status else {
        panic!()
    };
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].amount.to_string(), "0.100000000000");
}

#[test]
fn monthly_allowance_is_spent_before_the_wallet() {
    let t = TestStore::new("monthly_allowance_is_spent_before_the_wallet");
    let fund_and_spend_ai = |ledger: &mut Ledger| {
        ledger
            .credit(&evt("grant"), &monthly("20.000000000000"))
            .unwrap();
        ledger
            .credit(&evt("topup"), &wallet("1.000000000000"))
            .unwrap();
        let ai = settle_once(
            ledger,
            "req-ai",
            model_hold("12.000000000000"),
            tokens(120_000_000, 0, 125_000_000),
        );
        let Status::Settled { lines, .. } = &ai.status else {
            panic!()
        };
        let amounts: Vec<String> = lines.iter().map(|l| l.amount.to_string()).collect();
        assert_eq!(amounts, ["11.400000000000", "0.600000000000"]);
        assert_eq!(charged(&ai), split("12.000000000000", "0.000000000000"));
    };

    let mut a = t.open("acct_a");
    fund_and_spend_ai(&mut a);
    let eighty = settle_once(
        &mut a,
        "req-80h",
        machine_hold("8.000000000000"),
        Usage::MachineSeconds(288_000),
    );
    assert_eq!(charged(&eighty), split("8.000000000000", "0.000000000000"));
    assert_eq!(
        a.balance().unwrap(),
        balance("0.000000000000", "1.000000000000", "0.000000000000")
    );
    let two = settle_once(
        &mut a,
        "req-2h",
        machine_hold("0.200000000000"),
        Usage::MachineSeconds(7_200),
    );
    assert_eq!(charged(&two), split("0.000000000000", "0.200000000000"));
    assert_eq!(
        a.balance().unwrap(),
        balance("0.000000000000", "0.800000000000", "0.000000000000")
    );

    let mut b = t.open("acct_b");
    fund_and_spend_ai(&mut b);
    let long = settle_once(
        &mut b,
        "req-82h",
        machine_hold("8.200000000000"),
        Usage::MachineSeconds(295_200),
    );
    assert_eq!(charged(&long), split("8.000000000000", "0.200000000000"));
    let replay = b
        .settle(
            &req("req-82h"),
            &evt("req-82h-done"),
            &Usage::MachineSeconds(295_200),
        )
        .unwrap();
    assert_eq!(json(&replay), json(&long));
}

#[test]
fn maximum_reservation_released_before_dispatch_restores_the_balance() {
    let t = TestStore::new("maximum_reservation_released_before_dispatch_restores_the_balance");
    let mut ledger = t.open("acct_a");
    ledger
        .credit(&evt("grant"), &monthly("20.000000000000"))
        .unwrap();
    ledger
        .credit(&evt("topup"), &wallet("1.000000000000"))
        .unwrap();
    let before = ledger.balance().unwrap();

    ledger
        .hold(&req("req-max"), &machine_hold("21.000000000000"))
        .unwrap();
    let released = ledger
        .release(
            &req("req-max"),
            &evt("not-sent"),
            ReleaseReason::NotDispatched,
        )
        .unwrap();
    assert_eq!(
        released.status,
        Status::Released {
            reason: ReleaseReason::NotDispatched,
            released: split("20.000000000000", "1.000000000000")
        }
    );
    assert_eq!(ledger.balance().unwrap(), before);
    let receipts = ledger.receipts(&req("req-max")).unwrap();
    assert!(
        !receipts
            .iter()
            .any(|r| matches!(r.status, Status::Settled { .. }))
    );
}

#[test]
fn correction_links_the_settlement_and_refunds_once() {
    let t = TestStore::new("correction_links_the_settlement_and_refunds_once");
    let mut ledger = t.open("acct_a");
    ledger
        .credit(&evt("grant"), &monthly("0.005000000000"))
        .unwrap();
    ledger
        .credit(&evt("topup"), &wallet("1.000000000000"))
        .unwrap();
    let before = ledger.balance().unwrap();
    let wrong = settle_once(
        &mut ledger,
        "req-1",
        model_hold("0.010000000000"),
        tokens(80_000, 0, 0),
    );
    assert_eq!(charged(&wrong), split("0.005000000000", "0.002600000000"));

    let refund = Correction {
        refund: usd("0.007600000000"),
        reason: CorrectionReason::BillingError,
    };
    let corrected = ledger
        .correct(&req("req-1"), &evt("fix-1"), &refund)
        .unwrap();
    assert_eq!(
        corrected.status,
        Status::Corrected {
            reason: CorrectionReason::BillingError,
            corrects: Corrects {
                event: evt("req-1-done"),
                sequence: wrong.sequence
            },
            refunded: split("0.005000000000", "0.002600000000"),
        }
    );
    assert_eq!(ledger.balance().unwrap(), before);
    assert_eq!(
        json(
            &ledger
                .correct(&req("req-1"), &evt("fix-1"), &refund)
                .unwrap()
        ),
        json(&corrected)
    );

    let one_more = Correction {
        refund: usd("0.000000000001"),
        reason: CorrectionReason::BillingError,
    };
    let past = ledger.correct(&req("req-1"), &evt("fix-2"), &one_more);
    assert!(
        matches!(past, Err(LedgerError::CorrectionExceedsCharge)),
        "{past:?}"
    );
    ledger
        .hold(&req("req-2"), &model_hold("0.001000000000"))
        .unwrap();
    let unsettled = ledger.correct(&req("req-2"), &evt("fix-3"), &one_more);
    assert!(
        matches!(unsettled, Err(LedgerError::NotSettled)),
        "{unsettled:?}"
    );

    let receipts = ledger.receipts(&req("req-1")).unwrap();
    assert_eq!(receipts.len(), 3);
    assert_eq!(json(&receipts[1]), json(&wrong));
    assert_eq!(json(&receipts[2]), json(&corrected));
}

#[test]
fn pending_keeps_the_hold_until_reconciled() {
    let t = TestStore::new("pending_keeps_the_hold_until_reconciled");
    let mut ledger = t.open("acct_a");
    ledger
        .credit(&evt("grant"), &monthly("1.000000000000"))
        .unwrap();
    ledger
        .hold(&req("req-1"), &model_hold("0.010000000000"))
        .unwrap();

    let pending = ledger
        .mark_pending(&req("req-1"), &evt("lost-1"), PendingReason::UsageUnknown)
        .unwrap();
    assert_eq!(
        pending.status,
        Status::Pending {
            reason: PendingReason::UsageUnknown,
            disputed: split("0.010000000000", "0.000000000000")
        }
    );
    assert_eq!(
        pending.balance,
        balance("0.990000000000", "0.000000000000", "0.010000000000")
    );
    let replay = ledger
        .mark_pending(&req("req-1"), &evt("lost-1"), PendingReason::UsageUnknown)
        .unwrap();
    assert_eq!(json(&replay), json(&pending));
    let other = ledger
        .mark_pending(&req("req-1"), &evt("lost-2"), PendingReason::UsageUnknown)
        .unwrap();
    assert_eq!(json(&other), json(&pending));

    let settled = ledger
        .settle(&req("req-1"), &evt("reconciled"), &tokens(4_000, 1_000, 0))
        .unwrap();
    assert_eq!(charged(&settled).total, usd("0.000760000000"));
    assert_eq!(
        settled.balance,
        balance("0.999240000000", "0.000000000000", "0.000000000000")
    );

    ledger
        .hold(&req("req-2"), &model_hold("0.010000000000"))
        .unwrap();
    ledger
        .mark_pending(&req("req-2"), &evt("lost-3"), PendingReason::UsageUnknown)
        .unwrap();
    let released = ledger
        .release(
            &req("req-2"),
            &evt("no-charge"),
            ReleaseReason::ReconciledNoCharge,
        )
        .unwrap();
    assert_eq!(
        released.status,
        Status::Released {
            reason: ReleaseReason::ReconciledNoCharge,
            released: split("0.010000000000", "0.000000000000")
        }
    );
    assert_eq!(
        ledger.balance().unwrap(),
        balance("0.999240000000", "0.000000000000", "0.000000000000")
    );
}

#[test]
fn a_pending_event_replays_its_own_receipt_after_resolution() {
    let t = TestStore::new("a_pending_event_replays_its_own_receipt_after_resolution");
    let pending = |ledger: &mut Ledger, request: &str, event: &str| {
        ledger.mark_pending(&req(request), &evt(event), PendingReason::UsageUnknown)
    };
    let mut ledger = t.open("acct_a");
    ledger
        .credit(&evt("grant"), &monthly("1.000000000000"))
        .unwrap();
    ledger
        .hold(&req("req-1"), &model_hold("0.010000000000"))
        .unwrap();
    let lost_1 = pending(&mut ledger, "req-1", "lost-1").unwrap();
    let settled = ledger
        .settle(&req("req-1"), &evt("reconciled"), &tokens(4_000, 1_000, 0))
        .unwrap();
    ledger
        .hold(&req("req-2"), &model_hold("0.010000000000"))
        .unwrap();
    let lost_3 = pending(&mut ledger, "req-2", "lost-3").unwrap();
    let released = ledger
        .release(
            &req("req-2"),
            &evt("no-charge"),
            ReleaseReason::ReconciledNoCharge,
        )
        .unwrap();
    let resolved = [
        ("req-1", "lost-1", &lost_1, &settled),
        ("req-2", "lost-3", &lost_3, &released),
    ];
    for (request, event, original, outcome) in resolved {
        assert_eq!(
            json(&pending(&mut ledger, request, event).unwrap()),
            json(original),
            "{event} replays its own receipt"
        );
        assert_eq!(
            json(&pending(&mut ledger, request, &format!("{event}-new")).unwrap()),
            json(outcome),
            "a new event for {request} sees the final outcome"
        );
    }
    drop(ledger);
    let before = t.dump("acct_a");

    let mut ledger = t.open("acct_a");
    for (request, event, original, outcome) in resolved {
        for _ in 0..2 {
            assert_eq!(
                json(&pending(&mut ledger, request, event).unwrap()),
                json(original),
                "{event} replays its own receipt after reopen"
            );
            assert_eq!(
                json(&pending(&mut ledger, request, &format!("{event}-new")).unwrap()),
                json(outcome),
                "a new event for {request} sees the final outcome after reopen"
            );
        }
    }
    let conflict = pending(&mut ledger, "req-2", "lost-1");
    assert!(
        matches!(conflict, Err(LedgerError::Conflict)),
        "{conflict:?}"
    );
    let conflict = pending(&mut ledger, "req-1", "lost-3");
    assert!(
        matches!(conflict, Err(LedgerError::Conflict)),
        "{conflict:?}"
    );
    drop(ledger);
    assert_eq!(t.dump("acct_a"), before, "replays write nothing");
}

#[test]
fn denial_is_persisted_and_replayed() {
    let t = TestStore::new("denial_is_persisted_and_replayed");
    let mut ledger = t.open("acct_a");
    ledger
        .credit(&evt("grant"), &monthly("0.010000000000"))
        .unwrap();
    let denied = ledger
        .hold(&req("req-1"), &model_hold("0.020000000000"))
        .unwrap();
    assert_eq!(
        denied.status,
        Status::Denied {
            reason: DenyReason::InsufficientFunds,
            required: usd("0.020000000000"),
            spendable: usd("0.010000000000"),
        }
    );
    ledger
        .credit(&evt("topup"), &wallet("1.000000000000"))
        .unwrap();
    let replay = ledger
        .hold(&req("req-1"), &model_hold("0.020000000000"))
        .unwrap();
    assert_eq!(json(&replay), json(&denied));
    drop(ledger);
    assert_eq!(count_kind(&t, "acct_a", "deny"), 1);
}

#[test]
fn newer_schema_is_never_opened() {
    let t = TestStore::new("newer_schema_is_never_opened");
    t.open("acct_a");
    let newer = tempfile::tempdir().unwrap();
    let copy = newer.path().join("acct_a.sqlite");
    std::fs::copy(t.file("acct_a"), &copy).unwrap();
    rusqlite::Connection::open(&copy)
        .unwrap()
        .pragma_update(None, "user_version", 2)
        .unwrap();
    let opened = at(newer.path(), std::time::Duration::from_secs(1)).open(&acct("acct_a"));
    assert!(
        matches!(opened, Err(OpenError::SchemaTooNew)),
        "{:?}",
        opened.err()
    );
}
