#![allow(clippy::unwrap_used)]

mod common;

use std::collections::BTreeSet;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

use common::*;
use gannet_core::access::policy::{self, BurstAsk};
use gannet_core::access::{
    AccessError, Account, AccountKind, Accounts, Actor, ApiKey, DisplayName, MemberSpend, Refusal,
    Role, Scope, UserId,
};
use gannet_core::catalog::{Item, MachineSize, PRICE_VERSION, Usage};
use gannet_core::ledger::{Credit, Hold, LedgerError};
use gannet_core::money::Amount;
use gannet_core::receipt::{PendingReason, Receipt, ReleaseReason, RequestKey, Status};

const CENT: &str = "0.010000000000";
const FUNDING: &str = "1.000000000000";
const FINAL_USAGE: Usage = Usage::Tokens {
    input: 8,
    output: 26_310,
    cached: 300,
};

fn accounts_at(dir: &Path, clock: fn() -> i64) -> Accounts {
    Accounts {
        dir: dir.to_path_buf(),
        wait: Duration::from_secs(60),
        clock,
    }
}

fn accounts(t: &TestStore) -> Accounts {
    accounts_at(t.dir(), clock)
}

fn user(s: &str) -> UserId {
    UserId::parse(s).unwrap()
}

fn team(accounts: &Accounts, id: &str, owner: &str, members: &[&str], funding: Credit) -> Account {
    let mut account = accounts
        .create(
            &acct(id),
            AccountKind::Team,
            &user(owner),
            &DisplayName::parse("Acme Robotics").unwrap(),
        )
        .unwrap();
    for member in members {
        account
            .add_member(&user(owner), &user(member), Role::Member)
            .unwrap();
    }
    account.credit(&evt("grant"), &funding).unwrap();
    account
}

fn key(account: &mut Account, holder: &str) -> ApiKey {
    account
        .issue_key(&user(holder), Scope::All)
        .unwrap()
        .token
        .key()
}

fn cents(n: u64) -> Amount {
    Amount::from_pico(n * usd(CENT).pico()).unwrap()
}

fn machine_hold(max: &str) -> Hold {
    Hold {
        price_version: PRICE_VERSION.into(),
        item: Item::Machine {
            size: MachineSize::Default,
        },
        max: usd(max),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Job {
    Machine,
    Model,
}

const JOBS: [Job; 2] = [Job::Machine, Job::Model];

impl Job {
    fn hold(self) -> Hold {
        match self {
            Job::Machine => machine_hold(CENT),
            Job::Model => model_hold(CENT),
        }
    }

    fn usage(self) -> Usage {
        match self {
            Job::Machine => Usage::MachineSeconds(60),
            Job::Model => FINAL_USAGE,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    Hold,
    Pending,
    End,
    Settle,
    Release(ReleaseReason),
}

/// Each op on a request uses one fixed event key, so running it again is a replay.
fn apply(account: &mut Account, key: &ApiKey, job: Job, request: &str, op: Op) {
    let (r, event) = (req(request), |name: &str| evt(&format!("{request}-{name}")));
    match op {
        Op::Hold => held(account.hold(key, &r, &job.hold())),
        Op::Pending => {
            account
                .mark_pending(&r, &event("pending"), PendingReason::UsageUnknown)
                .unwrap();
        }
        Op::End => account.confirm_end(&r).unwrap(),
        Op::Settle => {
            account.settle(&r, &event("settle"), &job.usage()).unwrap();
        }
        Op::Release(reason) => {
            account.release(&r, &event("release"), reason).unwrap();
        }
    }
}

fn is_held(result: &Result<Receipt, AccessError>) -> bool {
    matches!(
        result,
        Ok(Receipt {
            status: Status::Held { .. },
            ..
        })
    )
}

fn held(result: Result<Receipt, AccessError>) {
    assert!(is_held(&result), "{result:?}");
}

fn jobs_refused<T: std::fmt::Debug>(result: Result<T, AccessError>, limit: u32, running: u32) {
    match result {
        Err(AccessError::Refused(refusal)) => {
            assert_eq!(refusal, Refusal::Jobs { limit, running })
        }
        other => panic!("{other:?}"),
    }
}

fn member_cap_refused<T: std::fmt::Debug>(
    result: Result<T, AccessError>,
    cap: Amount,
    spent: Amount,
) {
    match result {
        Err(AccessError::MemberCapReached {
            cap: c,
            spent: s,
            required,
        }) => assert_eq!((c, s, required), (cap, spent, cents(1))),
        other => panic!("{other:?}"),
    }
}

fn account_cap_refused<T: std::fmt::Debug>(result: Result<T, AccessError>) {
    assert!(
        matches!(result, Err(AccessError::AccountCapReached)),
        "{result:?}"
    );
}

fn unauthenticated<T: std::fmt::Debug>(result: Result<T, AccessError>) {
    assert!(
        matches!(result, Err(AccessError::Unauthenticated)),
        "{result:?}"
    );
}

fn not_found<T: std::fmt::Debug>(result: Result<T, AccessError>) {
    assert!(matches!(result, Err(AccessError::NotFound)), "{result:?}");
}

fn forbidden<T: std::fmt::Debug>(result: Result<T, AccessError>) {
    assert!(matches!(result, Err(AccessError::Forbidden)), "{result:?}");
}

fn seat(account: &Account, owner: &str, member: &str) -> MemberSpend {
    let report = account.spend(&user(owner)).unwrap();
    report
        .members
        .into_iter()
        .find(|m| m.user == user(member))
        .unwrap_or_else(|| panic!("{member} is not in the report"))
}

fn controls(seat: &MemberSpend) -> (Option<u32>, u32, bool) {
    (seat.jobs, seat.running, seat.may_burst)
}

fn unrecorded(account: &Account, owner: &str, request: &RequestKey) {
    let receipts = account
        .receipts(Actor::User(&user(owner)), request)
        .unwrap();
    assert!(receipts.is_empty(), "{receipts:?}");
}

/// The ledger's receipts for one request, by status.
fn statuses(account: &Account, request: &str) -> Vec<&'static str> {
    account
        .receipts(Actor::User(&user("own")), &req(request))
        .unwrap()
        .iter()
        .map(|r| match r.status {
            Status::Held { .. } => "held",
            Status::Pending { .. } => "pending",
            Status::Settled { .. } => "settled",
            Status::Released { .. } => "released",
            Status::Denied { .. } => "denied",
            Status::Corrected { .. } => "corrected",
        })
        .collect()
}

/// What the ledger still holds or has charged: every credit came from `FUNDING`.
fn ledger_exposure(account: &Account) -> Amount {
    let spendable = account
        .balance(Actor::User(&user("own")))
        .unwrap()
        .spendable;
    usd(FUNDING).checked_sub(spendable).unwrap()
}

#[test]
fn only_owners_set_job_limits_and_burst_grants() {
    let t = TestStore::new("only_owners_set_job_limits_and_burst_grants");
    let accounts = accounts(&t);
    let mut a = team(
        &accounts,
        "team-owner-a",
        "own",
        &["mia", "max"],
        monthly("1.000000000000"),
    );
    drop(team(
        &accounts,
        "team-owner-b",
        "bob",
        &["mia"],
        monthly("1.000000000000"),
    ));
    let (own, mia, max, bob) = (user("own"), user("mia"), user("max"), user("bob"));

    for target in [&mia, &max] {
        forbidden(a.set_member_jobs(&mia, target, Some(5)));
        forbidden(a.set_member_burst(&mia, target, true));
        not_found(a.set_member_jobs(&bob, target, Some(5)));
        not_found(a.set_member_burst(&bob, target, true));
    }
    for target in ["mia", "max", "own"] {
        assert_eq!(
            controls(&seat(&a, "own", target)),
            (None, 0, target == "own")
        );
    }

    not_found(a.set_member_jobs(&own, &user("ghost"), Some(1)));
    not_found(a.set_member_burst(&own, &user("ghost"), true));
    a.remove_member(&own, &max).unwrap();
    not_found(a.set_member_jobs(&own, &max, Some(1)));
    not_found(a.set_member_burst(&own, &max, true));

    a.set_member_jobs(&own, &mia, Some(2)).unwrap();
    a.set_member_burst(&own, &mia, true).unwrap();
    let k = key(&mut a, "mia");
    held(a.hold(&k, &req("req-1"), &model_hold(CENT)));
    assert_eq!(controls(&seat(&a, "own", "mia")), (Some(2), 1, true));
    assert_eq!(controls(&seat(&a, "own", "own")), (None, 0, true));
    assert!(a.may_burst(&k).unwrap());

    let uma = user("uma");
    let mut p = accounts
        .create(
            &acct("acct-uma"),
            AccountKind::Personal,
            &uma,
            &DisplayName::parse("Uma").unwrap(),
        )
        .unwrap();
    p.credit(&evt("grant"), &monthly("1.000000000000")).unwrap();
    p.set_member_jobs(&uma, &uma, Some(1)).unwrap();
    let k = key(&mut p, "uma");
    held(p.hold(&k, &req("req-1"), &model_hold(CENT)));
    jobs_refused(p.hold(&k, &req("req-2"), &model_hold(CENT)), 1, 1);
    assert_eq!(controls(&seat(&p, "uma", "uma")), (Some(1), 1, true));
}

fn race(
    writer: &Arc<Mutex<Account>>,
    key: &ApiKey,
    prefix: &str,
    hold: &Hold,
    limit: u32,
) -> Vec<(RequestKey, bool)> {
    let barrier = Arc::new(Barrier::new(12));
    let racers: Vec<_> = (0..12)
        .map(|i| {
            let (writer, key, barrier, hold) =
                (writer.clone(), key.clone(), barrier.clone(), hold.clone());
            let request = req(&format!("{prefix}-{i}"));
            std::thread::spawn(move || {
                barrier.wait();
                let result = writer.lock().unwrap().hold(&key, &request, &hold);
                let ok = is_held(&result);
                if !ok {
                    jobs_refused(result, limit, limit);
                }
                (request, ok)
            })
        })
        .collect();
    racers.into_iter().map(|r| r.join().unwrap()).collect()
}

#[test]
fn concurrent_holds_admit_exactly_the_limit() {
    let t = TestStore::new("concurrent_holds_admit_exactly_the_limit");
    let mut a = team(
        &accounts(&t),
        "team-limit",
        "own",
        &["mia"],
        monthly("1.000000000000"),
    );
    a.set_member_jobs(&user("own"), &user("mia"), Some(3))
        .unwrap();
    let k = key(&mut a, "mia");
    let writer = Arc::new(Mutex::new(a));

    let first = race(&writer, &k, "first", &model_hold(CENT), 3);
    let admitted: Vec<_> = first.iter().filter(|(_, ok)| *ok).collect();
    assert_eq!(admitted.len(), 3, "{first:?}");
    {
        let a = writer.lock().unwrap();
        for (request, _) in first.iter().filter(|(_, ok)| !*ok) {
            unrecorded(&a, "own", request);
        }
        assert_eq!(a.balance(Actor::User(&user("own"))).unwrap().held, cents(3));
        assert_eq!(controls(&seat(&a, "own", "mia")), (Some(3), 3, false));
    }

    writer
        .lock()
        .unwrap()
        .release(
            &admitted[0].0,
            &evt("release-first"),
            ReleaseReason::NotDispatched,
        )
        .unwrap();
    let second = race(&writer, &k, "second", &model_hold(CENT), 3);
    assert_eq!(second.iter().filter(|(_, ok)| *ok).count(), 1, "{second:?}");
    drop(Arc::into_inner(writer).unwrap().into_inner().unwrap());
    assert_eq!(count_kind(&t, "team-limit", "hold"), 4);
    assert_eq!(count_kind(&t, "team-limit", "deny"), 0);
    assert_eq!(count_kind(&t, "team-limit", "release"), 1);
}

#[test]
fn a_member_at_its_limit_blocks_no_other_seat_or_team() {
    let t = TestStore::new("a_member_at_its_limit_blocks_no_other_seat_or_team");
    let accounts = accounts(&t);
    let mut a = team(
        &accounts,
        "team-seat-a",
        "own",
        &["mia", "max"],
        monthly("1.000000000000"),
    );
    let mut b = team(
        &accounts,
        "team-seat-b",
        "own",
        &["mia", "max"],
        monthly("1.000000000000"),
    );
    let (own, mia) = (user("own"), user("mia"));
    a.set_member_jobs(&own, &mia, Some(1)).unwrap();
    a.set_member_burst(&own, &mia, true).unwrap();
    let (a_mia, a_max) = (key(&mut a, "mia"), key(&mut a, "max"));
    let b_mia = key(&mut b, "mia");

    held(a.hold(&a_mia, &req("mia-1"), &model_hold(CENT)));
    jobs_refused(a.hold(&a_mia, &req("mia-2"), &model_hold(CENT)), 1, 1);
    for n in 1..=3 {
        held(a.hold(&a_max, &req(&format!("max-{n}")), &model_hold(CENT)));
    }
    for n in 1..=3 {
        held(b.hold(&b_mia, &req(&format!("mia-{n}")), &model_hold(CENT)));
    }
    assert!(a.may_burst(&a_mia).unwrap());
    assert!(!b.may_burst(&b_mia).unwrap());
    assert_eq!(controls(&seat(&a, "own", "mia")), (Some(1), 1, true));
    assert_eq!(controls(&seat(&a, "own", "max")), (None, 3, false));
    assert_eq!(controls(&seat(&b, "own", "mia")), (None, 3, false));

    a.set_member_jobs(&own, &mia, Some(0)).unwrap();
    held(b.hold(&b_mia, &req("mia-4"), &model_hold(CENT)));
    jobs_refused(a.hold(&a_mia, &req("mia-3"), &model_hold(CENT)), 0, 1);
    unauthenticated(b.hold(&a_mia, &req("mia-5"), &model_hold(CENT)));
    unauthenticated(b.may_burst(&a_mia));
}

#[test]
fn a_hot_account_keeps_every_member_within_its_limit_and_caps() {
    let t = TestStore::new("a_hot_account_keeps_every_member_within_its_limit_and_caps");
    let accounts = accounts(&t);
    let members = ["m0", "m1", "m2", "m3"];
    let limits = [1u32, 2, 3, 4];
    let caps = [5u64, 5, 5, 3];
    let mut account = team(
        &accounts,
        "team-hot",
        "own",
        &members,
        monthly("1.000000000000"),
    );
    let own = user("own");
    for i in 0..4 {
        account
            .set_member_jobs(&own, &user(members[i]), Some(limits[i]))
            .unwrap();
        account
            .set_member_cap(&own, &user(members[i]), Some(cents(caps[i])))
            .unwrap();
    }
    account.set_account_cap(&own, Some(cents(8))).unwrap();
    let keys: Vec<ApiKey> = members.iter().map(|m| key(&mut account, m)).collect();
    drop(account);

    let barrier = Arc::new(Barrier::new(32));
    let racers: Vec<_> = (0..32)
        .map(|i| {
            let (dir, barrier, key) = (t.dir().to_path_buf(), barrier.clone(), keys[i % 4].clone());
            std::thread::spawn(move || {
                barrier.wait();
                (0..2)
                    .map(|attempt| {
                        let mut account = accounts_at(&dir, clock).open(&acct("team-hot")).unwrap();
                        let request = req(&format!("r-{i}-{attempt}"));
                        (i % 4, account.hold(&key, &request, &model_hold(CENT)))
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let results: Vec<_> = racers.into_iter().flat_map(|r| r.join().unwrap()).collect();

    let mut admitted = [0u64; 4];
    for (member, result) in results {
        match result {
            r if is_held(&r) => admitted[member] += 1,
            Err(AccessError::Refused(refusal)) => {
                let limit = limits[member];
                assert_eq!(
                    refusal,
                    Refusal::Jobs {
                        limit,
                        running: limit
                    }
                );
            }
            Err(AccessError::MemberCapReached {
                cap,
                spent,
                required,
            }) => {
                assert_eq!(member, 3);
                assert_eq!((cap, spent, required), (cents(3), cents(3), cents(1)));
            }
            Err(AccessError::AccountCapReached) => {}
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(admitted.iter().sum::<u64>(), 8, "{admitted:?}");
    for i in 0..4 {
        assert!(
            admitted[i] <= u64::from(limits[i]).min(caps[i]),
            "{admitted:?}"
        );
    }
    assert_eq!(count_kind(&t, "team-hot", "hold"), 8);

    let account = accounts.open(&acct("team-hot")).unwrap();
    assert_eq!(account.spend(&own).unwrap().account_spent, cents(8));
    for (i, member) in members.iter().enumerate() {
        let seat = seat(&account, "own", member);
        assert_eq!(seat.running as u64, admitted[i], "{member}");
        assert_eq!(seat.spent, cents(admitted[i]), "{member}");
    }
}

#[test]
fn limit_zero_pauses_and_lowering_stops_nothing_that_runs() {
    let t = TestStore::new("limit_zero_pauses_and_lowering_stops_nothing_that_runs");
    let mut a = team(
        &accounts(&t),
        "team-bound",
        "own",
        &["mia"],
        monthly("1.000000000000"),
    );
    let (own, mia) = (user("own"), user("mia"));
    let k = key(&mut a, "mia");
    let hold = |a: &mut Account, r: &str| a.hold(&k, &req(r), &model_hold(CENT));

    a.set_member_jobs(&own, &mia, Some(0)).unwrap();
    jobs_refused(hold(&mut a, "paused"), 0, 0);
    unrecorded(&a, "own", &req("paused"));

    a.set_member_jobs(&own, &mia, Some(3)).unwrap();
    for r in ["run-1", "run-2", "run-3"] {
        held(hold(&mut a, r));
    }
    a.set_member_jobs(&own, &mia, Some(1)).unwrap();
    assert_eq!(controls(&seat(&a, "own", "mia")), (Some(1), 3, false));
    jobs_refused(hold(&mut a, "wait"), 1, 3);
    for (n, r) in ["run-1", "run-2"].iter().enumerate() {
        let settled = a
            .settle(&req(r), &evt(&format!("done-{r}")), &FINAL_USAGE)
            .unwrap();
        assert!(matches!(settled.status, Status::Settled { .. }));
        jobs_refused(hold(&mut a, "wait"), 1, 2 - n as u32);
    }
    a.settle(&req("run-3"), &evt("done-run-3"), &FINAL_USAGE)
        .unwrap();
    held(hold(&mut a, "wait"));

    a.set_member_jobs(&own, &mia, Some(3)).unwrap();
    held(hold(&mut a, "more-1"));
    held(hold(&mut a, "more-2"));
    jobs_refused(hold(&mut a, "more-3"), 3, 3);
    a.set_member_jobs(&own, &mia, None).unwrap();
    held(hold(&mut a, "more-3"));
    assert_eq!(controls(&seat(&a, "own", "mia")), (None, 4, false));
}

#[test]
fn an_unknown_machine_stop_keeps_its_slot_across_a_reopen() {
    let t = TestStore::new("an_unknown_machine_stop_keeps_its_slot_across_a_reopen");
    let accounts = accounts(&t);
    let mut a = team(&accounts, "team-check", "own", &["mia"], monthly(FUNDING));
    a.set_member_jobs(&user("own"), &user("mia"), Some(1))
        .unwrap();
    let k = key(&mut a, "mia");
    held(a.hold(&k, &req("first"), &machine_hold(CENT)));
    jobs_refused(a.hold(&k, &req("second"), &machine_hold(CENT)), 1, 1);
    for _ in 0..2 {
        a.mark_pending(&req("first"), &evt("missing"), PendingReason::UsageUnknown)
            .unwrap();
    }
    drop(a);

    let mut a = accounts.open(&acct("team-check")).unwrap();
    let mia = seat(&a, "own", "mia");
    assert_eq!((mia.running, mia.spent), (1, cents(1)));
    jobs_refused(a.hold(&k, &req("second"), &machine_hold(CENT)), 1, 1);
}

#[test]
fn an_active_or_uncertain_job_blocks_a_replacement_until_its_end_is_confirmed() {
    let t = TestStore::new(
        "an_active_or_uncertain_job_blocks_a_replacement_until_its_end_is_confirmed",
    );
    let accounts = accounts(&t);
    let (own, mia) = (user("own"), user("mia"));
    for job in JOBS {
        let id = format!("team-uncertain-{job:?}").to_lowercase();
        let mut a = team(&accounts, &id, "own", &["mia"], monthly(FUNDING));
        a.set_member_jobs(&own, &mia, Some(1)).unwrap();
        let k = key(&mut a, "mia");
        let first = a.hold(&k, &req("job"), &job.hold()).unwrap();
        let blocked = |a: &mut Account, attempt: &str| {
            jobs_refused(a.hold(&k, &req(attempt), &job.hold()), 1, 1);
            let retry = a.hold(&k, &req("job"), &job.hold()).unwrap();
            assert_eq!(json(&retry), json(&first), "{job:?} {attempt}");
        };

        blocked(&mut a, "while-active");
        drop(a);
        let mut a = accounts.open(&acct(&id)).unwrap();
        blocked(&mut a, "after-restart");
        for event in ["expired", "expired", "expired-again"] {
            a.mark_pending(&req("job"), &evt(event), PendingReason::UsageUnknown)
                .unwrap();
            blocked(&mut a, "after-expiry");
        }
        drop(a);
        let mut a = accounts.open(&acct(&id)).unwrap();
        blocked(&mut a, "after-expiry-and-restart");
        let seat_now = seat(&a, "own", "mia");
        assert_eq!((seat_now.running, seat_now.spent), (1, cents(1)), "{job:?}");

        a.confirm_end(&req("job")).unwrap();
        held(a.hold(&k, &req("after-confirmed-end"), &job.hold()));
        drop(a);
        assert_eq!(count_kind(&t, &id, "hold"), 2, "{job:?}");
        assert_eq!(count_kind(&t, &id, "pending"), 1, "{job:?}");
        assert_eq!(count_kind(&t, &id, "deny"), 0, "{job:?}");
    }
}

#[test]
fn only_a_confirmed_end_a_definitive_non_start_or_a_settlement_frees_a_slot() {
    let t =
        TestStore::new("only_a_confirmed_end_a_definitive_non_start_or_a_settlement_frees_a_slot");
    let accounts = accounts(&t);
    let (own, mia) = (user("own"), user("mia"));
    for job in JOBS {
        let id = format!("team-free-{job:?}").to_lowercase();
        let mut a = team(&accounts, &id, "own", &["mia"], monthly(FUNDING));
        a.set_member_jobs(&own, &mia, Some(1)).unwrap();
        let k = key(&mut a, "mia");
        let blocked =
            |a: &mut Account| jobs_refused(a.hold(&k, &req("waiting"), &job.hold()), 1, 1);
        let frees: [(&str, &[Op]); 4] = [
            ("ended", &[Op::End]),
            (
                "not-dispatched",
                &[Op::Release(ReleaseReason::NotDispatched)],
            ),
            (
                "reconciled",
                &[Op::Pending, Op::Release(ReleaseReason::ReconciledNoCharge)],
            ),
            ("settled", &[Op::Pending, Op::Settle]),
        ];
        for (request, ops) in frees {
            apply(&mut a, &k, job, request, Op::Hold);
            blocked(&mut a);
            for &op in ops {
                apply(&mut a, &k, job, request, op);
                if op == Op::Pending {
                    blocked(&mut a);
                }
            }
        }
        apply(&mut a, &k, job, "last", Op::Hold);
        blocked(&mut a);
        assert!(
            matches!(
                a.confirm_end(&req("waiting")),
                Err(AccessError::Ledger(LedgerError::UnknownRequest))
            ),
            "{job:?}"
        );
        assert_eq!(controls(&seat(&a, "own", "mia")), (Some(1), 1, false));
        drop(a);
        for (kind, n) in [("hold", 5), ("pending", 2), ("release", 2), ("settle", 1)] {
            assert_eq!(count_kind(&t, &id, kind), n, "{job:?} {kind}");
        }
    }
}

#[test]
fn billing_pending_keeps_the_full_hold_against_both_caps() {
    let t = TestStore::new("billing_pending_keeps_the_full_hold_against_both_caps");
    let accounts = accounts(&t);
    let (own, mia) = (user("own"), user("mia"));
    for job in JOBS {
        let id = format!("team-caps-{job:?}").to_lowercase();
        let mut a = team(&accounts, &id, "own", &["mia", "max"], monthly(FUNDING));
        a.set_member_jobs(&own, &mia, Some(1)).unwrap();
        a.set_member_cap(&own, &mia, Some(cents(1))).unwrap();
        let (k, k_max) = (key(&mut a, "mia"), key(&mut a, "max"));
        for op in [Op::Hold, Op::Pending, Op::End] {
            apply(&mut a, &k, job, "job", op);
        }
        let mia_seat = seat(&a, "own", "mia");
        assert_eq!((mia_seat.running, mia_seat.spent), (0, cents(1)), "{job:?}");
        member_cap_refused(
            a.hold(&k, &req("over-member-cap"), &job.hold()),
            cents(1),
            cents(1),
        );
        drop(a);
        let mut a = accounts.open(&acct(&id)).unwrap();
        member_cap_refused(
            a.hold(&k, &req("over-member-cap"), &job.hold()),
            cents(1),
            cents(1),
        );

        a.set_member_cap(&own, &mia, None).unwrap();
        a.set_account_cap(&own, Some(cents(2))).unwrap();
        for op in [Op::Hold, Op::Pending] {
            apply(&mut a, &k_max, job, "max-job", op);
        }
        account_cap_refused(a.hold(&k, &req("over-account-cap"), &job.hold()));
        account_cap_refused(a.hold(&k_max, &req("max-over-account-cap"), &job.hold()));
        let report = a.spend(&own).unwrap();
        assert_eq!(report.account_spent, cents(2), "{job:?}");
        let max_seat = seat(&a, "own", "max");
        assert_eq!((max_seat.running, max_seat.spent), (1, cents(1)), "{job:?}");
        assert_eq!(seat(&a, "own", "mia").running, 0, "{job:?}");
        for r in [
            "over-member-cap",
            "over-account-cap",
            "max-over-account-cap",
        ] {
            unrecorded(&a, "own", &req(r));
        }

        apply(
            &mut a,
            &k,
            job,
            "job",
            Op::Release(ReleaseReason::ReconciledNoCharge),
        );
        held(a.hold(&k, &req("after-release"), &job.hold()));
        assert_eq!(a.spend(&own).unwrap().account_spent, cents(2), "{job:?}");
    }
}

#[test]
fn reconciliation_in_either_order_ends_with_one_resolution_and_a_free_slot() {
    let t =
        TestStore::new("reconciliation_in_either_order_ends_with_one_resolution_and_a_free_slot");
    let accounts = accounts(&t);
    let (own, mia) = (user("own"), user("mia"));
    let orders: [(&str, &[Op], &[&str]); 4] = [
        (
            "pending-end-settle",
            &[Op::Pending, Op::End, Op::Settle],
            &["held", "pending", "settled"],
        ),
        (
            "pending-settle-end",
            &[Op::Pending, Op::Settle, Op::End],
            &["held", "pending", "settled"],
        ),
        (
            "end-pending-reconciled",
            &[
                Op::End,
                Op::Pending,
                Op::Release(ReleaseReason::ReconciledNoCharge),
            ],
            &["held", "pending", "released"],
        ),
        (
            "release-end",
            &[Op::Release(ReleaseReason::NotDispatched), Op::End],
            &["held", "released"],
        ),
    ];
    for job in JOBS {
        let id = format!("team-orders-{job:?}").to_lowercase();
        let mut a = team(&accounts, &id, "own", &["mia"], monthly(FUNDING));
        a.set_member_jobs(&own, &mia, Some(1)).unwrap();
        let k = key(&mut a, "mia");
        for (request, ops, receipts) in orders {
            apply(&mut a, &k, job, request, Op::Hold);
            let mut ended = false;
            for &op in ops {
                apply(&mut a, &k, job, request, op);
                ended |= op != Op::Pending;
                assert_eq!(
                    seat(&a, "own", "mia").running,
                    u32::from(!ended),
                    "{job:?} {request} {op:?}"
                );
                if !ended {
                    jobs_refused(a.hold(&k, &req("replacement"), &job.hold()), 1, 1);
                }
            }
            assert_eq!(statuses(&a, request), receipts, "{job:?} {request}");
        }
        let balance = a.balance(Actor::User(&own)).unwrap();
        assert_eq!(balance.held, Amount::ZERO, "{job:?}");
        assert_eq!(a.spend(&own).unwrap().account_spent, ledger_exposure(&a));
        drop(a);
        for (kind, n) in [("hold", 4), ("pending", 3), ("settle", 2), ("release", 2)] {
            assert_eq!(count_kind(&t, &id, kind), n, "{job:?} {kind}");
        }
    }
}

#[test]
fn replays_add_no_ledger_entries_and_move_running_once() {
    let t = TestStore::new("replays_add_no_ledger_entries_and_move_running_once");
    let accounts = accounts(&t);
    let mut a = team(&accounts, "team-replay", "own", &["mia"], monthly(FUNDING));
    let k = key(&mut a, "mia");
    let plan = [
        (Job::Machine, "machine-1", Op::Pending, 4),
        (Job::Machine, "machine-1", Op::End, 3),
        (Job::Machine, "machine-1", Op::Settle, 3),
        (
            Job::Model,
            "model-1",
            Op::Release(ReleaseReason::NotDispatched),
            2,
        ),
        (Job::Model, "model-1", Op::End, 2),
        (Job::Model, "model-2", Op::Pending, 2),
        (Job::Model, "model-2", Op::Settle, 1),
        (Job::Model, "model-2", Op::End, 1),
        (Job::Machine, "machine-2", Op::End, 0),
        (Job::Machine, "machine-2", Op::Pending, 0),
        (
            Job::Machine,
            "machine-2",
            Op::Release(ReleaseReason::ReconciledNoCharge),
            0,
        ),
    ];
    for (job, request) in [
        (Job::Machine, "machine-1"),
        (Job::Model, "model-1"),
        (Job::Model, "model-2"),
        (Job::Machine, "machine-2"),
    ] {
        apply(&mut a, &k, job, request, Op::Hold);
    }
    assert_eq!(seat(&a, "own", "mia").running, 4);
    for (job, request, op, running) in plan {
        apply(&mut a, &k, job, request, op);
        let receipts: Vec<String> = a
            .receipts(Actor::User(&user("own")), &req(request))
            .unwrap()
            .iter()
            .map(json)
            .collect();
        for restart in [false, true] {
            if restart {
                drop(a);
                a = accounts.open(&acct("team-replay")).unwrap();
            }
            apply(&mut a, &k, job, request, op);
            let now: Vec<String> = a
                .receipts(Actor::User(&user("own")), &req(request))
                .unwrap()
                .iter()
                .map(json)
                .collect();
            assert_eq!(now, receipts, "{request} {op:?}");
            assert_eq!(seat(&a, "own", "mia").running, running, "{request} {op:?}");
        }
    }
    for (job, request, op, _) in plan {
        apply(&mut a, &k, job, request, op);
    }
    assert_eq!(seat(&a, "own", "mia").running, 0);
    assert_eq!(
        a.spend(&user("own")).unwrap().account_spent,
        ledger_exposure(&a)
    );
    drop(a);
    for (kind, n) in [("hold", 4), ("pending", 3), ("settle", 2), ("release", 2)] {
        assert_eq!(count_kind(&t, "team-replay", kind), n, "{kind}");
    }
}

#[test]
fn concurrent_replacements_wait_for_an_uncertain_job_to_end() {
    let t = TestStore::new("concurrent_replacements_wait_for_an_uncertain_job_to_end");
    let mut a = team(
        &accounts(&t),
        "team-race",
        "own",
        &["mia"],
        monthly(FUNDING),
    );
    a.set_member_jobs(&user("own"), &user("mia"), Some(1))
        .unwrap();
    let k = key(&mut a, "mia");
    for op in [Op::Hold, Op::Pending] {
        apply(&mut a, &k, Job::Machine, "uncertain", op);
    }
    let writer = Arc::new(Mutex::new(a));

    let first = race(&writer, &k, "first", &machine_hold(CENT), 1);
    assert!(first.iter().all(|(_, ok)| !ok), "{first:?}");
    {
        let a = writer.lock().unwrap();
        for (request, _) in &first {
            unrecorded(&a, "own", request);
        }
        assert_eq!(controls(&seat(&a, "own", "mia")), (Some(1), 1, false));
    }

    writer
        .lock()
        .unwrap()
        .confirm_end(&req("uncertain"))
        .unwrap();
    let second = race(&writer, &k, "second", &machine_hold(CENT), 1);
    assert_eq!(second.iter().filter(|(_, ok)| *ok).count(), 1, "{second:?}");
    drop(Arc::into_inner(writer).unwrap().into_inner().unwrap());
    assert_eq!(count_kind(&t, "team-race", "hold"), 2);
    assert_eq!(count_kind(&t, "team-race", "deny"), 0);
}

#[test]
fn a_retry_takes_no_second_slot() {
    let t = TestStore::new("a_retry_takes_no_second_slot");
    let mut a = team(
        &accounts(&t),
        "team-retry",
        "own",
        &["mia"],
        monthly("1.000000000000"),
    );
    a.set_member_jobs(&user("own"), &user("mia"), Some(1))
        .unwrap();
    let k = key(&mut a, "mia");

    let first = a.hold(&k, &req("req-1"), &model_hold(CENT)).unwrap();
    let retry = a.hold(&k, &req("req-1"), &model_hold(CENT)).unwrap();
    assert_eq!(json(&retry), json(&first));
    let other = a.hold(&k, &req("req-1"), &model_hold("0.020000000000"));
    assert!(matches!(other, Err(AccessError::Conflict)), "{other:?}");
    assert_eq!(controls(&seat(&a, "own", "mia")), (Some(1), 1, false));
    jobs_refused(a.hold(&k, &req("req-2"), &model_hold(CENT)), 1, 1);

    a.settle(&req("req-1"), &evt("done-1"), &FINAL_USAGE)
        .unwrap();
    a.hold(&k, &req("req-1"), &model_hold(CENT)).unwrap();
    assert_eq!(controls(&seat(&a, "own", "mia")), (Some(1), 0, false));
    held(a.hold(&k, &req("req-2"), &model_hold(CENT)));
    drop(a);
    assert_eq!(count_kind(&t, "team-retry", "hold"), 2);
    assert_eq!(count_kind(&t, "team-retry", "settle"), 1);
}

#[test]
fn removal_drops_the_grant_and_recovery_keeps_both_controls() {
    let t = TestStore::new("removal_drops_the_grant_and_recovery_keeps_both_controls");
    let mut a = team(
        &accounts(&t),
        "team-gone",
        "own",
        &["mia"],
        monthly("1.000000000000"),
    );
    let (own, mia) = (user("own"), user("mia"));
    a.set_member_jobs(&own, &mia, Some(2)).unwrap();
    a.set_member_burst(&own, &mia, true).unwrap();
    let k1 = key(&mut a, "mia");
    held(a.hold(&k1, &req("r1"), &model_hold(CENT)));
    held(a.hold(&k1, &req("r2"), &model_hold(CENT)));

    a.remove_member(&own, &mia).unwrap();
    unauthenticated(a.hold(&k1, &req("r3"), &model_hold(CENT)));
    unauthenticated(a.may_burst(&k1));
    let gone = seat(&a, "own", "mia");
    assert_eq!((gone.active, controls(&gone)), (false, (Some(2), 2, false)));
    a.settle(&req("r1"), &evt("done-r1"), &FINAL_USAGE).unwrap();
    assert_eq!(seat(&a, "own", "mia").running, 1);

    a.add_member(&own, &mia, Role::Member).unwrap();
    assert_eq!(controls(&seat(&a, "own", "mia")), (Some(2), 1, false));
    let k2 = key(&mut a, "mia");
    assert!(!a.may_burst(&k2).unwrap());
    held(a.hold(&k2, &req("r3"), &model_hold(CENT)));
    jobs_refused(a.hold(&k2, &req("r4"), &model_hold(CENT)), 2, 2);
    a.release(&req("r2"), &evt("done-r2"), ReleaseReason::NotDispatched)
        .unwrap();
    held(a.hold(&k2, &req("r4"), &model_hold(CENT)));

    a.set_member_burst(&own, &mia, true).unwrap();
    a.recover(&mia).unwrap();
    unauthenticated(a.hold(&k2, &req("r5"), &model_hold(CENT)));
    unauthenticated(a.may_burst(&k2));
    assert_eq!(controls(&seat(&a, "own", "mia")), (Some(2), 2, true));
    let k3 = key(&mut a, "mia");
    assert!(a.may_burst(&k3).unwrap());
    jobs_refused(a.hold(&k3, &req("r5"), &model_hold(CENT)), 2, 2);
    a.settle(&req("r3"), &evt("done-r3"), &FINAL_USAGE).unwrap();
    held(a.hold(&k3, &req("r5"), &model_hold(CENT)));
}

#[test]
fn the_stored_grant_feeds_the_burst_gate() {
    let t = TestStore::new("the_stored_grant_feeds_the_burst_gate");
    let mut a = team(
        &accounts(&t),
        "team-burst",
        "own",
        &["mia", "max"],
        monthly("1.000000000000"),
    );
    a.set_member_burst(&user("own"), &user("mia"), true)
        .unwrap();
    let (k_own, k_mia, k_max) = (key(&mut a, "own"), key(&mut a, "mia"), key(&mut a, "max"));
    let ask = |a: &Account, k: &ApiKey| BurstAsk {
        permitted: a.may_burst(k).unwrap(),
        allowance: Some(cents(5)),
        used: Amount::ZERO,
        surcharge: cents(1),
        wallet: cents(2),
        spare: true,
    };

    assert_eq!(
        policy::burst(&ask(&a, &k_max)),
        Err(Refusal::BurstNotPermitted)
    );
    assert_eq!(policy::burst(&ask(&a, &k_own)), Ok(()));
    let granted = ask(&a, &k_mia);
    assert_eq!(policy::burst(&granted), Ok(()));
    assert_eq!(
        policy::burst(&BurstAsk {
            used: cents(4),
            ..granted
        }),
        Ok(())
    );
    for (alone, refusal) in [
        (
            BurstAsk {
                allowance: None,
                ..granted
            },
            Refusal::BurstDisabled,
        ),
        (
            BurstAsk {
                wallet: Amount::ZERO,
                ..granted
            },
            Refusal::BurstNeedsWallet,
        ),
        (
            BurstAsk {
                used: cents(5),
                ..granted
            },
            Refusal::BurstCap,
        ),
        (
            BurstAsk {
                spare: false,
                ..granted
            },
            Refusal::BurstNoCapacity,
        ),
    ] {
        assert_eq!(policy::burst(&alone), Err(refusal));
    }

    a.set_member_burst(&user("own"), &user("mia"), false)
        .unwrap();
    assert_eq!(
        policy::burst(&ask(&a, &k_mia)),
        Err(Refusal::BurstNotPermitted)
    );
}

#[test]
fn a_paired_v2_file_with_a_pending_request_opens_with_that_job_running() {
    let t = TestStore::new("a_paired_v2_file_with_a_pending_request_opens_with_that_job_running");
    let accounts = accounts(&t);
    let id = acct("team-old");
    let (own, mia) = (user("own"), user("mia"));
    let mut a = team(&accounts, "team-old", "own", &["mia"], monthly(FUNDING));
    let k = key(&mut a, "mia");
    for job in JOBS {
        for op in [Op::Hold, Op::Pending] {
            apply(&mut a, &k, job, &format!("{job:?}").to_lowercase(), op);
        }
    }
    drop(a);
    accounts.downgrade(&id).unwrap();

    let mut a = accounts.open(&id).unwrap();
    assert_eq!(controls(&seat(&a, "own", "mia")), (None, 2, false));
    a.set_member_jobs(&own, &mia, Some(2)).unwrap();
    jobs_refused(a.hold(&k, &req("replacement"), &machine_hold(CENT)), 2, 2);
    a.confirm_end(&req("machine")).unwrap();
    held(a.hold(&k, &req("replacement"), &machine_hold(CENT)));
    jobs_refused(a.hold(&k, &req("another"), &model_hold(CENT)), 2, 2);
}

fn access_file(t: &TestStore, account: &str) -> rusqlite::Connection {
    rusqlite::Connection::open(t.dir().join(format!("{account}.access.sqlite"))).unwrap()
}

#[test]
fn downgrade_and_reupgrade_keep_credentials_caps_and_spend() {
    let t = TestStore::new("downgrade_and_reupgrade_keep_credentials_caps_and_spend");
    let accounts = accounts(&t);
    let id = acct("team-down");
    let mut a = team(
        &accounts,
        "team-down",
        "own",
        &["mia", "max"],
        monthly(FUNDING),
    );
    let (own, mia, max) = (user("own"), user("mia"), user("max"));
    a.set_account_cap(&own, Some(cents(50))).unwrap();
    a.set_member_cap(&own, &mia, Some(cents(5))).unwrap();
    let (k_mia, k_max) = (key(&mut a, "mia"), key(&mut a, "max"));
    apply(&mut a, &k_mia, Job::Model, "open", Op::Hold);
    for op in [Op::Hold, Op::Pending] {
        apply(&mut a, &k_mia, Job::Machine, "pending", op);
    }
    for op in [Op::Hold, Op::Settle] {
        apply(&mut a, &k_max, Job::Machine, "settled", op);
    }
    let compatible = a.spend(&own).unwrap();
    let receipts = a.receipts(Actor::Key(&k_max), &req("settled")).unwrap();
    drop(a);
    accounts.downgrade(&id).unwrap();
    let pair = || {
        [t.dir().join("team-down.access.sqlite"), t.file("team-down")]
            .map(|path| std::fs::read(path).unwrap())
    };
    let v2 = pair();
    accounts.downgrade(&id).unwrap();
    assert_eq!(pair(), v2);
    let mut a = accounts.open(&id).unwrap();
    assert_eq!(a.spend(&own).unwrap(), compatible);
    assert_eq!(
        a.receipts(Actor::Key(&k_max), &req("settled")).unwrap(),
        receipts
    );
    assert!(!a.may_burst(&k_mia).unwrap());
    assert!(!a.may_burst(&k_max).unwrap());

    // Each new field independently prevents a downgrade, even a zero job limit.
    let refuse = |a: Account| {
        let before = a.spend(&own).unwrap();
        drop(a);
        let bytes = pair();
        assert!(matches!(
            accounts.downgrade(&id),
            Err(AccessError::UnsafeDowngrade)
        ));
        assert_eq!(pair(), bytes);
        let a = accounts.open(&id).unwrap();
        assert_eq!(a.spend(&own).unwrap(), before);
        a
    };
    a.set_member_jobs(&own, &max, Some(0)).unwrap();
    a = refuse(a);
    a.set_member_jobs(&own, &max, None).unwrap();
    a.set_member_burst(&own, &mia, true).unwrap();
    a = refuse(a);
    a.set_member_burst(&own, &mia, false).unwrap();
    for op in [Op::Hold, Op::Pending, Op::End] {
        apply(&mut a, &k_mia, Job::Model, "ended", op);
    }
    a = refuse(a);
    a.set_member_jobs(&own, &mia, Some(3)).unwrap();
    a.set_member_jobs(&own, &max, Some(1)).unwrap();
    a.set_member_burst(&own, &mia, true).unwrap();
    let mut a = refuse(a);
    assert_eq!(controls(&seat(&a, "own", "mia")), (Some(3), 2, true));
    assert!(a.may_burst(&k_mia).unwrap());
    assert!(!a.may_burst(&k_max).unwrap());
    a.confirm_end(&req("ended")).unwrap();
    held(a.hold(&k_mia, &req("replacement"), &model_hold(CENT)));
    jobs_refused(a.hold(&k_mia, &req("another"), &model_hold(CENT)), 3, 3);
    drop(a);

    access_file(&t, "team-down")
        .pragma_update(None, "user_version", 4)
        .unwrap();
    let access = std::fs::read(t.dir().join("team-down.access.sqlite")).unwrap();
    assert!(matches!(
        accounts.downgrade(&id),
        Err(AccessError::SchemaTooNew)
    ));
    assert!(matches!(
        accounts.open(&id).map(|a| a.id().clone()),
        Err(AccessError::SchemaTooNew)
    ));
    assert_eq!(
        std::fs::read(t.dir().join("team-down.access.sqlite")).unwrap(),
        access
    );
    not_found(accounts.downgrade(&acct("team-ghost")));
    assert!(!t.dir().join("team-ghost.access.sqlite").exists());
}

const CRASH_DIR: &str = "GANNET_OWNER_CRASH_DIR";
const CRASH_AT: &str = "GANNET_OWNER_CRASH_AT";
const CRASH_TEAM: &str = "team-jobs-crash";
const CRASH_JOBS: [&str; 2] = ["job-m", "job-t"];
const LIFECYCLE: [(Job, &str, Op); 9] = [
    (Job::Machine, "job-m", Op::Hold),
    (Job::Model, "job-t", Op::Hold),
    (Job::Machine, "job-m", Op::Pending),
    (Job::Machine, "job-m", Op::Pending),
    (Job::Machine, "job-m", Op::End),
    (Job::Machine, "job-m", Op::Settle),
    (Job::Model, "job-t", Op::Pending),
    (Job::Model, "job-t", Op::Settle),
    (Job::Model, "job-t", Op::End),
];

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

#[test]
#[ignore = "child process of a_crash_at_every_clock_call_never_frees_an_unconfirmed_job"]
fn owner_crash_child() {
    let dir = std::env::var_os(CRASH_DIR).expect("run by the crash sweep");
    let at = std::env::var(CRASH_AT).unwrap().parse().unwrap();
    CRASH_CALL.store(at, Ordering::SeqCst);
    let mut account = accounts_at(dir.as_ref(), crash_clock)
        .open(&acct(CRASH_TEAM))
        .unwrap();
    let key = key(&mut account, "mia");
    ARMED.store(true, Ordering::SeqCst);
    for (n, (job, request, op)) in LIFECYCLE.into_iter().enumerate() {
        println!("BEGIN {n}");
        apply(&mut account, &key, job, request, op);
        println!("END {n}");
    }
}

fn crash_setup(dir: &Path) {
    std::fs::create_dir(dir).unwrap();
    let mut account = team(
        &accounts_at(dir, clock),
        CRASH_TEAM,
        "own",
        &["mia"],
        monthly(FUNDING),
    );
    account
        .set_member_jobs(&user("own"), &user("mia"), Some(2))
        .unwrap();
}

/// The last lifecycle step the child began and the last it finished.
fn progress(stdout: &[u8]) -> (Option<usize>, Option<usize>) {
    let out = String::from_utf8_lossy(stdout);
    let last = |prefix: &str| {
        out.lines()
            .filter_map(|line| line.strip_prefix(prefix)?.parse().ok())
            .max()
    };
    (last("BEGIN "), last("END "))
}

#[test]
fn a_crash_at_every_clock_call_never_frees_an_unconfirmed_job() {
    let t = TestStore::new("a_crash_at_every_clock_call_never_frees_an_unconfirmed_job");
    let own = user("own");
    let writes: BTreeSet<usize> = (0..LIFECYCLE.len())
        .filter(|&n| {
            let (_, request, op) = LIFECYCLE[n];
            !LIFECYCLE[..n].iter().any(|&(_, earlier, done)| {
                earlier == request && (done == op || matches!(done, Op::Settle | Op::Release(_)))
            })
        })
        .collect();
    let (mut crashed_in, mut admitted, mut waited) = (BTreeSet::new(), 0, 0);
    for at in 0.. {
        assert!(at < 100, "the child never finished");
        let dir = t.dir().join(format!("crash-{at}"));
        crash_setup(&dir);
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "owner_crash_child", "--ignored", "--nocapture"])
            .env(CRASH_DIR, &dir)
            .env(CRASH_AT, at.to_string())
            .output()
            .unwrap();
        let crashed = match child.status.signal() {
            Some(9) => true,
            None if child.status.success() => false,
            _ => panic!("{child:?}"),
        };
        let (began, finished) = progress(&child.stdout);
        if crashed && began != finished {
            crashed_in.extend(began);
        }

        let mut account = accounts_at(&dir, clock).open(&acct(CRASH_TEAM)).unwrap();
        let mia = seat(&account, "own", "mia");
        let (mut must, mut may) = (0, 0);
        for request in CRASH_JOBS {
            let receipts = statuses(&account, request);
            let unresolved = receipts.contains(&"held")
                && !receipts
                    .iter()
                    .any(|s| matches!(*s, "settled" | "released"));
            let end = LIFECYCLE
                .iter()
                .position(|&(_, r, op)| r == request && op == Op::End)
                .unwrap();
            let confirmed = finished.is_some_and(|f| f >= end);
            match (unresolved, confirmed, began == Some(end)) {
                (true, false, true) => may += 1,
                (true, false, false) => must += 1,
                _ => {}
            }
        }
        assert!(
            (must..=must + may).contains(&mia.running),
            "crash at {at}: running {} with {must} unconfirmed and {may} inside confirm_end",
            mia.running
        );
        assert_eq!(
            account.spend(&own).unwrap().account_spent,
            ledger_exposure(&account),
            "crash at {at}"
        );
        assert_eq!(mia.spent, ledger_exposure(&account), "crash at {at}");

        let key = key(&mut account, "mia");
        let probe = account.hold(&key, &req("probe"), &model_hold(CENT));
        let probed = mia.running < 2;
        if probed {
            held(probe);
            account
                .release(
                    &req("probe"),
                    &evt("probe-not-dispatched"),
                    ReleaseReason::NotDispatched,
                )
                .unwrap();
            admitted += 1;
        } else {
            jobs_refused(probe, 2, mia.running);
            unrecorded(&account, "own", &req("probe"));
            waited += 1;
        }

        for (job, request, op) in LIFECYCLE {
            apply(&mut account, &key, job, request, op);
        }
        assert_eq!(seat(&account, "own", "mia").running, 0, "crash at {at}");
        for request in CRASH_JOBS {
            assert_eq!(
                statuses(&account, request),
                ["held", "pending", "settled"],
                "crash at {at}"
            );
        }
        if probed {
            assert_eq!(statuses(&account, "probe"), ["held", "released"]);
        }
        assert_eq!(
            account.spend(&own).unwrap().account_spent,
            ledger_exposure(&account),
            "crash at {at}"
        );

        if !crashed {
            break;
        }
    }
    assert!(
        writes.is_subset(&crashed_in),
        "a step that writes was never interrupted: {writes:?} {crashed_in:?}"
    );
    assert!(admitted > 0 && waited > 0, "{admitted} {waited}");
}
