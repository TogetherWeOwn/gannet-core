#![allow(clippy::unwrap_used)]

mod common;

use std::sync::{Arc, Barrier};
use std::time::Duration;

use common::*;
use gannet_core::catalog::Usage;
use gannet_core::ledger::{Correction, LedgerError, OpenError};
use gannet_core::receipt::{
    Balance, CorrectionReason, DenyReason, PendingReason, ReleaseReason, RequestKey, Status,
};

const FINAL_USAGE: Usage = Usage::Tokens {
    input: 8,
    output: 26_310,
    cached: 300,
};
const CENT: &str = "0.010000000000";
const ZERO: &str = "0.000000000000";

fn balance(monthly: &str, wallet: &str, held: &str, spendable: &str) -> Balance {
    Balance {
        monthly: usd(monthly),
        wallet: usd(wallet),
        held: usd(held),
        spendable: usd(spendable),
    }
}

fn settlements(receipts: &[gannet_core::receipt::Receipt]) -> usize {
    receipts
        .iter()
        .filter(|r| matches!(r.status, Status::Settled { .. }))
        .count()
}

fn race_for_the_final_cent(t: &TestStore, racers: usize) -> RequestKey {
    t.open("acct_a")
        .credit(&evt("grant"), &monthly(CENT))
        .unwrap();

    let barrier = Arc::new(Barrier::new(racers));
    let racers: Vec<_> = (0..racers)
        .map(|i| {
            let (dir, barrier) = (t.dir().to_path_buf(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                let mut ledger = at(&dir, Duration::from_secs(5))
                    .open(&acct("acct_a"))
                    .unwrap();
                ledger
                    .hold(&req(&format!("req-{i}")), &model_hold(CENT))
                    .unwrap()
            })
        })
        .collect();
    let receipts: Vec<_> = racers.into_iter().map(|h| h.join().unwrap()).collect();

    let winners: Vec<_> = receipts
        .iter()
        .filter(|r| matches!(r.status, Status::Held { .. }))
        .collect();
    assert_eq!(winners.len(), 1, "{receipts:#?}");
    let denied = Status::Denied {
        reason: DenyReason::InsufficientFunds,
        required: usd(CENT),
        spendable: usd(ZERO),
    };
    assert_eq!(
        receipts.iter().filter(|r| r.status == denied).count(),
        receipts.len() - 1,
        "{receipts:#?}"
    );
    assert_eq!(
        t.open("acct_a").balance().unwrap(),
        balance(ZERO, ZERO, CENT, ZERO)
    );
    winners[0].request.clone()
}

#[test]
fn final_credit_race_has_one_winner_and_one_settlement() {
    let t = TestStore::new("final_credit_race_has_one_winner_and_one_settlement");
    let winner = race_for_the_final_cent(&t, 8);

    let mut ledger = t.open("acct_a");
    let first = ledger
        .settle(&winner, &evt("done-1"), &FINAL_USAGE)
        .unwrap();
    let Status::Settled { charged, .. } = &first.status else {
        panic!("{first:?}")
    };
    assert_eq!(charged.total, usd(CENT));
    let second = ledger
        .settle(&winner, &evt("done-1"), &FINAL_USAGE)
        .unwrap();
    assert_eq!(json(&second), json(&first));
    drop(ledger);

    let mut ledger = t.open("acct_a");
    let third = ledger
        .settle(&winner, &evt("done-1"), &FINAL_USAGE)
        .unwrap();
    assert_eq!(json(&third), json(&first));
    assert_eq!(settlements(&ledger.receipts(&winner).unwrap()), 1);
    assert_eq!(ledger.balance().unwrap(), balance(ZERO, ZERO, ZERO, ZERO));
}

#[test]
fn duplicate_completion_settles_once() {
    let t = TestStore::new("duplicate_completion_settles_once");
    let fund = |account: &str| {
        let mut ledger = t.open(account);
        ledger
            .credit(&evt("grant"), &monthly("0.020000000000"))
            .unwrap();
        ledger.hold(&req("req-win"), &model_hold(CENT)).unwrap();
        ledger
            .hold(&req("req-bystander"), &model_hold(CENT))
            .unwrap();
    };
    let after = balance(ZERO, ZERO, CENT, ZERO);

    fund("acct_serial");
    let mut ledger = t.open("acct_serial");
    let first = ledger
        .settle(&req("req-win"), &evt("done-1"), &FINAL_USAGE)
        .unwrap();
    let duplicate = ledger.settle(&req("req-win"), &evt("done-2"), &FINAL_USAGE);
    assert_eq!(
        settlements(&ledger.receipts(&req("req-win")).unwrap()),
        1,
        "duplicate debit"
    );
    assert_eq!(ledger.balance().unwrap(), after);
    assert_eq!(json(&duplicate.unwrap()), json(&first));
    drop(ledger);

    fund("acct_concurrent");
    let barrier = Arc::new(Barrier::new(2));
    let deliveries: Vec<_> = ["done-1", "done-2"]
        .into_iter()
        .map(|event| {
            let (dir, barrier) = (t.dir().to_path_buf(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                let mut ledger = at(&dir, Duration::from_secs(5))
                    .open(&acct("acct_concurrent"))
                    .unwrap();
                ledger.settle(&req("req-win"), &evt(event), &FINAL_USAGE)
            })
        })
        .collect();
    let results: Vec<_> = deliveries.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(
        count_kind(&t, "acct_concurrent", "settle"),
        1,
        "duplicate debit"
    );
    assert_eq!(t.open("acct_concurrent").balance().unwrap(), after);
    let results: Vec<_> = results.into_iter().map(|r| json(&r.unwrap())).collect();
    assert_eq!(results[0], results[1]);
}

#[test]
fn reused_keys_with_different_payloads_conflict_without_writing() {
    let t = TestStore::new("reused_keys_with_different_payloads_conflict_without_writing");
    let mut ledger = t.open("acct_a");
    ledger
        .credit(&evt("grant"), &monthly("1.000000000000"))
        .unwrap();
    ledger.hold(&req("req-1"), &model_hold(CENT)).unwrap();
    ledger
        .settle(&req("req-1"), &evt("done-1"), &FINAL_USAGE)
        .unwrap();
    let denied = ledger
        .hold(&req("req-2"), &model_hold("5.000000000000"))
        .unwrap();
    assert!(matches!(denied.status, Status::Denied { .. }));
    ledger
        .hold(&req("req-3"), &model_hold("0.001000000000"))
        .unwrap();
    drop(ledger);
    let before = t.dump("acct_a");

    let mut ledger = t.open("acct_a");
    let other_max = ledger.hold(&req("req-1"), &model_hold("0.020000000000"));
    assert!(
        matches!(other_max, Err(LedgerError::Conflict)),
        "{other_max:?}"
    );
    let other_usage = Usage::Tokens {
        input: 8,
        output: 26_309,
        cached: 300,
    };
    let other_settle = ledger.settle(&req("req-1"), &evt("done-1"), &other_usage);
    assert!(
        matches!(other_settle, Err(LedgerError::Conflict)),
        "{other_settle:?}"
    );

    let done = evt("done-1");
    let refund = Correction {
        refund: usd(CENT),
        reason: CorrectionReason::BillingError,
    };
    let reused = [
        ledger.settle(&req("req-2"), &done, &FINAL_USAGE),
        ledger.release(&req("req-2"), &done, ReleaseReason::NotDispatched),
        ledger.mark_pending(&req("req-2"), &done, PendingReason::UsageUnknown),
        ledger.correct(&req("req-2"), &done, &refund),
        ledger.settle(&req("req-3"), &done, &FINAL_USAGE),
    ];
    for answer in reused {
        assert!(matches!(answer, Err(LedgerError::Conflict)), "{answer:?}");
    }
    drop(ledger);
    assert_eq!(t.dump("acct_a"), before);
}

#[test]
fn a_pending_report_racing_its_settlement_keeps_its_answer() {
    let mut pending_first = 0;
    for round in 0..24 {
        let t = TestStore::new(&format!("pending_race_{round}"));
        let mut ledger = t.open("acct_a");
        ledger.credit(&evt("grant"), &monthly(CENT)).unwrap();
        ledger.hold(&req("req-1"), &model_hold(CENT)).unwrap();
        drop(ledger);

        let barrier = Arc::new(Barrier::new(2));
        let open = |dir: std::path::PathBuf, barrier: Arc<Barrier>| {
            barrier.wait();
            at(&dir, Duration::from_secs(5))
                .open(&acct("acct_a"))
                .unwrap()
        };
        let (dir, gate) = (t.dir().to_path_buf(), barrier.clone());
        let reporter = std::thread::spawn(move || {
            open(dir, gate)
                .mark_pending(&req("req-1"), &evt("lost-1"), PendingReason::UsageUnknown)
                .unwrap()
        });
        let (dir, gate) = (t.dir().to_path_buf(), barrier);
        let settler = std::thread::spawn(move || {
            open(dir, gate)
                .settle(&req("req-1"), &evt("done-1"), &FINAL_USAGE)
                .unwrap()
        });
        let (reported, settled) = (reporter.join().unwrap(), settler.join().unwrap());
        if matches!(reported.status, Status::Pending { .. }) {
            pending_first += 1;
        } else {
            assert_eq!(json(&reported), json(&settled), "round {round}");
        }

        let mut ledger = t.open("acct_a");
        let replayed = ledger
            .mark_pending(&req("req-1"), &evt("lost-1"), PendingReason::UsageUnknown)
            .unwrap();
        assert_eq!(json(&replayed), json(&reported), "round {round}");
        let resettled = ledger
            .settle(&req("req-1"), &evt("done-1"), &FINAL_USAGE)
            .unwrap();
        assert_eq!(json(&resettled), json(&settled), "round {round}");
        assert_eq!(ledger.balance().unwrap(), balance(ZERO, ZERO, ZERO, ZERO));
        drop(ledger);
        assert_eq!(count_kind(&t, "acct_a", "settle"), 1, "round {round}");
        assert_eq!(
            count_kind(&t, "acct_a", "pending"),
            usize::from(matches!(reported.status, Status::Pending { .. })),
            "round {round}"
        );
    }
    assert!(
        pending_first > 0,
        "no round recorded the pending report first"
    );
}

#[test]
fn released_cent_returns_once() {
    let t = TestStore::new("released_cent_returns_once");
    let request = race_for_the_final_cent(&t, 2);
    let mut ledger = t.open("acct_a");

    let released = ledger
        .release(&request, &evt("not-sent"), ReleaseReason::NotDispatched)
        .unwrap();
    let full = balance(CENT, ZERO, ZERO, CENT);
    assert_eq!(ledger.balance().unwrap(), full);
    let replay = ledger
        .release(&request, &evt("not-sent"), ReleaseReason::NotDispatched)
        .unwrap();
    assert_eq!(json(&replay), json(&released));
    let again = ledger
        .release(&request, &evt("not-sent-2"), ReleaseReason::NotDispatched)
        .unwrap();
    assert_eq!(json(&again), json(&released));
    let late = ledger
        .settle(&request, &evt("done-1"), &FINAL_USAGE)
        .unwrap();
    assert_eq!(json(&late), json(&released));
    assert_eq!(ledger.balance().unwrap(), full);
    assert_eq!(ledger.receipts(&request).unwrap().len(), 2);
}

#[test]
fn accounts_are_isolated() {
    let t = TestStore::new("accounts_are_isolated");
    let mut b = t.open("acct_b");
    b.credit(&evt("grant"), &monthly("5.000000000000")).unwrap();
    b.hold(&req("req-1"), &model_hold("1.000000000000"))
        .unwrap();
    let (b_balance, b_receipts) = (b.balance().unwrap(), b.receipts(&req("req-1")).unwrap());
    drop(b);

    let mut a = t.open("acct_a");
    a.credit(&evt("grant"), &monthly(CENT)).unwrap();
    a.hold(&req("req-1"), &model_hold(CENT)).unwrap();
    a.settle(&req("req-1"), &evt("done-1"), &FINAL_USAGE)
        .unwrap();
    a.hold(&req("req-2"), &model_hold(CENT)).unwrap();
    drop(a);

    let b = t.open("acct_b");
    assert_eq!(b.balance().unwrap(), b_balance);
    assert_eq!(b.receipts(&req("req-1")).unwrap(), b_receipts);
    assert!(b.receipts(&req("req-2")).unwrap().is_empty());
    drop(b);

    std::fs::copy(t.file("acct_a"), t.file("acct_c")).unwrap();
    assert!(matches!(
        t.store.open(&acct("acct_c")),
        Err(OpenError::WrongAccount)
    ));
}

#[test]
fn second_writer_waits_then_fails_busy() {
    let t = TestStore::new("second_writer_waits_then_fails_busy");
    let impatient = at(t.dir(), Duration::from_millis(100));
    let created = t.open("acct_a");
    let second = impatient.open(&acct("acct_a"));
    assert!(
        matches!(second, Err(OpenError::WriterBusy)),
        "{:?}",
        second.err()
    );
    drop(created);
    let reopened = t.open("acct_a");
    let second = impatient.open(&acct("acct_a"));
    assert!(
        matches!(second, Err(OpenError::WriterBusy)),
        "{:?}",
        second.err()
    );
    drop(reopened);
    assert!(impatient.open(&acct("acct_a")).is_ok());
}

const CRASH_DIR: &str = "GANNET_CRASH_DIR";

#[test]
#[ignore = "child process of crash_restart_keeps_the_hold"]
fn crash_child() {
    let dir = std::env::var_os(CRASH_DIR).expect("run by crash_restart_keeps_the_hold");
    let mut ledger = at(dir.as_ref(), Duration::from_secs(5))
        .open(&acct("acct_a"))
        .unwrap();
    ledger.hold(&req("req-1"), &model_hold(CENT)).unwrap();
    std::process::abort();
}

#[test]
fn crash_restart_keeps_the_hold() {
    let t = TestStore::new("crash_restart_keeps_the_hold");
    t.open("acct_a")
        .credit(&evt("grant"), &monthly(CENT))
        .unwrap();

    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash_child", "--ignored", "--nocapture"])
        .env(CRASH_DIR, t.dir())
        .output()
        .unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(
        child.status.signal(),
        Some(6),
        "the child must abort: {child:?}"
    );

    let mut ledger = t.open("acct_a");
    assert_eq!(ledger.balance().unwrap(), balance(ZERO, ZERO, CENT, ZERO));
    let settled = ledger
        .settle(&req("req-1"), &evt("done-1"), &FINAL_USAGE)
        .unwrap();
    drop(ledger);
    let mut ledger = t.open("acct_a");
    let replay = ledger
        .settle(&req("req-1"), &evt("done-1"), &FINAL_USAGE)
        .unwrap();
    assert_eq!(json(&replay), json(&settled));
    assert_eq!(ledger.balance().unwrap(), balance(ZERO, ZERO, ZERO, ZERO));
}
