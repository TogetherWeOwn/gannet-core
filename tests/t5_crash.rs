#![allow(clippy::unwrap_used)]

mod common;

use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use common::*;
use gannet_core::access::{
    AccessError, Account, AccountKind, Accounts, Actor, ApiKey, DisplayName, Role, Scope, UserId,
};
use gannet_core::catalog::Usage;
use gannet_core::ledger::Correction;
use gannet_core::receipt::CorrectionReason;

const CRASH_DIR: &str = "GANNET_T5_CRASH_DIR";
const CRASH_AT: &str = "GANNET_T5_CRASH_AT";
const TEAM: &str = "team-crash";
const FUNDING: &str = "1.000000000000";
const CENT: &str = "0.010000000000";
const REFUND: &str = "0.004000000000";
const FINAL_USAGE: Usage = Usage::Tokens {
    input: 8,
    output: 26_310,
    cached: 300,
};

static ARMED: AtomicBool = AtomicBool::new(false);
static CALLS: AtomicUsize = AtomicUsize::new(0);
static CRASH_CALL: AtomicUsize = AtomicUsize::new(usize::MAX);

fn crash_clock() -> i64 {
    if ARMED.load(Ordering::SeqCst)
        && CALLS.fetch_add(1, Ordering::SeqCst) == CRASH_CALL.load(Ordering::SeqCst)
    {
        let pid = std::process::id().to_string();
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &pid])
            .status();
        loop {
            std::thread::park();
        }
    }
    NOW_MS
}

fn accounts_at(dir: &Path, clock: fn() -> i64) -> Accounts {
    Accounts {
        dir: dir.to_path_buf(),
        wait: Duration::from_secs(5),
        clock,
    }
}

fn user(s: &str) -> UserId {
    UserId::parse(s).unwrap()
}

fn lifecycle(account: &mut Account, key: &ApiKey) {
    account.hold(key, &req("req-1"), &model_hold(CENT)).unwrap();
    account
        .settle(&req("req-1"), &evt("done-1"), &FINAL_USAGE)
        .unwrap();
    let refund = Correction {
        refund: usd(REFUND),
        reason: CorrectionReason::BillingError,
    };
    account
        .correct(&req("req-1"), &evt("fix-1"), &refund)
        .unwrap();
}

#[test]
#[ignore = "child process of crash_at_every_commit_keeps_spend_equal_to_the_ledger"]
fn t5_crash_child() {
    let dir = std::env::var_os(CRASH_DIR).expect("run by the crash sweep");
    let at = std::env::var(CRASH_AT).unwrap().parse().unwrap();
    CRASH_CALL.store(at, Ordering::SeqCst);
    let mut account = accounts_at(dir.as_ref(), crash_clock)
        .open(&acct(TEAM))
        .unwrap();
    let key = key(&mut account);
    ARMED.store(true, Ordering::SeqCst);
    lifecycle(&mut account, &key);
}

fn key(account: &mut Account) -> ApiKey {
    account
        .issue_key(&user("mia"), Scope::All)
        .unwrap()
        .token
        .key()
}

fn setup(dir: &Path) {
    std::fs::create_dir(dir).unwrap();
    let mut account = accounts_at(dir, clock)
        .create(
            &acct(TEAM),
            AccountKind::Team,
            &user("own"),
            &DisplayName::parse("Crash Test").unwrap(),
        )
        .unwrap();
    account
        .add_member(&user("own"), &user("mia"), Role::Member)
        .unwrap();
    account
        .set_member_cap(&user("own"), &user("mia"), Some(usd(CENT)))
        .unwrap();
    account.credit(&evt("grant"), &monthly(FUNDING)).unwrap();
}

fn assert_spend_is_ledger_exposure(account: &Account, at: usize) {
    let spendable = account
        .balance(Actor::User(&user("own")))
        .unwrap()
        .spendable;
    let exposed = usd(FUNDING).checked_sub(spendable).unwrap();
    let report = account.spend(&user("own")).unwrap();
    assert_eq!(report.account_spent, exposed, "crash at {at}");
    let mia = report.members.iter().find(|m| m.user == user("mia"));
    assert_eq!(mia.unwrap().spent, exposed, "crash at {at}");
}

fn count(dir: &Path, kind: &str) -> usize {
    let conn = rusqlite::Connection::open(dir.join(format!("{TEAM}.sqlite"))).unwrap();
    conn.query_row("SELECT COUNT(*) FROM entry WHERE kind = ?1", [kind], |r| {
        r.get::<_, i64>(0)
    })
    .unwrap() as usize
}

#[test]
fn crash_at_every_commit_keeps_spend_equal_to_the_ledger() {
    let t = TestStore::new("crash_at_every_commit_keeps_spend_equal_to_the_ledger");
    let mut crashes = 0;
    for at in 0.. {
        assert!(at < 100, "the child never finished");
        let dir = t.dir().join(format!("crash-{at}"));
        setup(&dir);
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "t5_crash_child", "--ignored", "--nocapture"])
            .env(CRASH_DIR, &dir)
            .env(CRASH_AT, at.to_string())
            .output()
            .unwrap();
        let crashed = match child.status.signal() {
            Some(9) => true,
            None if child.status.success() => false,
            _ => panic!("{child:?}"),
        };

        let account = accounts_at(&dir, clock).open(&acct(TEAM)).unwrap();
        assert_spend_is_ledger_exposure(&account, at);
        drop(account);
        assert!(count(&dir, "hold") <= 1, "crash at {at}");

        let mut account = accounts_at(&dir, clock).open(&acct(TEAM)).unwrap();
        let key = key(&mut account);
        lifecycle(&mut account, &key);
        assert_spend_is_ledger_exposure(&account, at);
        let over = account.hold(&key, &req("req-2"), &model_hold(CENT));
        let AccessError::MemberCapReached {
            cap,
            spent,
            required,
        } = over.unwrap_err()
        else {
            panic!("crash at {at}: the member cap is gone");
        };
        assert_eq!(
            (cap, spent, required),
            (usd(CENT), usd("0.006000000000"), usd(CENT)),
            "crash at {at}"
        );
        drop(account);
        let entries = ["hold", "settle", "correct"].map(|kind| count(&dir, kind));
        assert_eq!(entries, [1, 1, 1], "crash at {at}");

        if !crashed {
            break;
        }
        crashes += 1;
    }
    assert!(
        crashes >= 3,
        "the hold, settlement and correction each commit to the ledger, so each must be a crash point"
    );
}
