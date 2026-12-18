mod common;

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use common::*;
use gannet_core::access::{
    AccessError, Account, AccountKind, Accounts, Actor, ApiKey, DisplayName, Role, Scope, UserId,
};
use gannet_core::catalog::{Item, MachineSize, PRICE_VERSION, Usage};
use gannet_core::ledger::{Correction, Credit, Hold, LedgerError};
use gannet_core::money::Amount;
use gannet_core::receipt::{
    Balance, CorrectionReason, PendingReason, Receipt, ReleaseReason, Status,
};

const CENT: &str = "0.010000000000";
const ZERO: &str = "0.000000000000";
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

fn key(account: &mut Account, holder: &str, scope: Scope) -> ApiKey {
    account.issue_key(&user(holder), scope).unwrap().token.key()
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

fn cents(n: u64) -> Amount {
    Amount::from_pico(n * usd(CENT).pico()).unwrap()
}

fn balance(monthly: &str, wallet: &str, held: &str, spendable: &str) -> Balance {
    Balance {
        monthly: usd(monthly),
        wallet: usd(wallet),
        held: usd(held),
        spendable: usd(spendable),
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

fn ledger_keys(t: &TestStore, account: &str) -> Vec<String> {
    let conn = rusqlite::Connection::open(t.file(account)).unwrap();
    let mut stmt = conn
        .prepare("SELECT event_key FROM entry ORDER BY seq")
        .unwrap();
    stmt.query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn secret_of(token: &str) -> &str {
    token.rsplit('.').next().unwrap()
}

fn spent_by(account: &Account, owner: &str, member: &str) -> Amount {
    let report = account.spend(&user(owner)).unwrap();
    report
        .members
        .iter()
        .find(|m| m.user == user(member))
        .map_or(Amount::ZERO, |m| m.spent)
}

#[test]
fn identical_team_names_race_without_crossing_tenants() {
    let t = TestStore::new("identical_team_names_race_without_crossing_tenants");
    let accounts = accounts(&t);
    let mut a = team(
        &accounts,
        "team-acme-a",
        "ann",
        &["amy", "abe"],
        monthly("1.000000000000"),
    );
    let mut b = team(
        &accounts,
        "team-acme-b",
        "bob",
        &["bea", "bud"],
        wallet("2.000000000000"),
    );
    let a_keys: Vec<ApiKey> = ["ann", "amy", "abe"]
        .iter()
        .map(|u| key(&mut a, u, Scope::All))
        .collect();
    let b_keys: Vec<ApiKey> = ["bob", "bea", "bud"]
        .iter()
        .map(|u| key(&mut b, u, Scope::All))
        .collect();
    let amy = a.issue_key(&user("amy"), Scope::All).unwrap();
    let forged = ApiKey::parse(&format!(
        "gnt.team-acme-b.{}.{}",
        amy.id,
        secret_of(amy.token.expose())
    ))
    .unwrap();
    drop((a, b));

    let acme = DisplayName::parse("Acme Robotics").unwrap();
    for (owner, kind) in [("bob", AccountKind::Team), ("ann", AccountKind::Personal)] {
        let takeover = accounts.create(&acct("team-acme-a"), kind, &user(owner), &acme);
        assert!(
            matches!(takeover, Err(AccessError::Conflict)),
            "{:?}",
            takeover.err()
        );
    }
    drop(
        accounts
            .create(&acct("team-acme-a"), AccountKind::Team, &user("ann"), &acme)
            .unwrap(),
    );

    const ROUNDS: usize = 4;
    let barrier = Arc::new(Barrier::new(8));
    let race = |account: &'static str, request: String, key: ApiKey| {
        let (dir, barrier) = (t.dir().to_path_buf(), barrier.clone());
        std::thread::spawn(move || {
            barrier.wait();
            (0..ROUNDS)
                .map(|round| {
                    let mut account = accounts_at(&dir, clock).open(&acct(account)).unwrap();
                    let request = req(&format!("{request}-{round}"));
                    let read = account.balance(Actor::Key(&key)).map(|_| ());
                    (account.hold(&key, &request, &model_hold(CENT)), read)
                })
                .collect::<Vec<_>>()
        })
    };
    let mut own = Vec::new();
    for (i, key) in a_keys.iter().enumerate() {
        own.push(race("team-acme-a", format!("a-{i}"), key.clone()));
    }
    for (i, key) in b_keys.iter().enumerate() {
        own.push(race("team-acme-b", format!("b-{i}"), key.clone()));
    }
    let cross = [
        race("team-acme-b", "x-key".into(), a_keys[1].clone()),
        race("team-acme-b", "x-forged".into(), forged),
    ];
    for racer in own {
        for (hold, read) in racer.join().unwrap() {
            assert!(is_held(&hold), "{hold:?}");
            read.unwrap();
        }
    }
    for racer in cross {
        for (hold, read) in racer.join().unwrap() {
            unauthenticated(hold);
            unauthenticated(read);
        }
    }

    for (account, prefix) in [("team-acme-a", "a-"), ("team-acme-b", "b-")] {
        let keys = ledger_keys(&t, account);
        assert_eq!(keys.len(), 1 + 3 * ROUNDS, "{keys:?}");
        assert_eq!(keys[0], "grant");
        assert!(keys[1..].iter().all(|k| k.starts_with(prefix)), "{keys:?}");
    }
    let held = cents(3 * ROUNDS as u64).to_string();
    let a = accounts.open(&acct("team-acme-a")).unwrap();
    assert_eq!(
        a.balance(Actor::User(&user("ann"))).unwrap(),
        balance("0.880000000000", ZERO, &held, "0.880000000000")
    );
    let b = accounts.open(&acct("team-acme-b")).unwrap();
    assert_eq!(
        b.balance(Actor::User(&user("bob"))).unwrap(),
        balance(ZERO, "1.880000000000", &held, "1.880000000000")
    );
    not_found(b.balance(Actor::User(&user("ann"))));
    assert_eq!(
        b.spend(&user("bob")).unwrap().account_spent.to_string(),
        held
    );
}

#[test]
fn hot_account_never_exceeds_member_or_account_caps() {
    let t = TestStore::new("hot_account_never_exceeds_member_or_account_caps");
    let accounts = accounts(&t);
    let members = ["m0", "m1", "m2", "m3"];
    let mut account = team(
        &accounts,
        "team-hot",
        "own",
        &members,
        monthly("1.000000000000"),
    );
    for member in members {
        account
            .set_member_cap(&user("own"), &user(member), Some(cents(5)))
            .unwrap();
    }
    account
        .set_account_cap(&user("own"), Some(cents(15)))
        .unwrap();
    let keys: Vec<ApiKey> = members
        .iter()
        .map(|m| key(&mut account, m, Scope::All))
        .collect();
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

    let mut held = [0u64; 4];
    for (member, result) in &results {
        match result {
            r if is_held(r) => held[*member] += 1,
            Err(AccessError::MemberCapReached {
                cap,
                spent,
                required,
            }) => {
                assert_eq!((*cap, *spent, *required), (cents(5), cents(5), cents(1)));
            }
            Err(AccessError::AccountCapReached) => {}
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(held.iter().sum::<u64>(), 15, "{held:?}");
    assert!(held.iter().all(|&n| n <= 5), "{held:?}");
    assert_eq!(count_kind(&t, "team-hot", "hold"), 15);
    assert_eq!(count_kind(&t, "team-hot", "deny"), 0);
    assert_eq!(ledger_keys(&t, "team-hot").len(), 16);

    let account = accounts.open(&acct("team-hot")).unwrap();
    let report = account.spend(&user("own")).unwrap();
    assert_eq!(report.account_cap, Some(cents(15)));
    assert_eq!(report.account_spent, cents(15));
    assert_eq!(
        account.balance(Actor::User(&user("own"))).unwrap().held,
        cents(15)
    );
    for (i, member) in members.iter().enumerate() {
        assert_eq!(
            spent_by(&account, "own", member),
            cents(held[i]),
            "{member}"
        );
    }
}

#[test]
fn key_lifecycle_scopes_rotates_revokes_and_removes() {
    let t = TestStore::new("key_lifecycle_scopes_rotates_revokes_and_removes");
    let mut a = team(
        &accounts(&t),
        "team-keys",
        "own",
        &["mia"],
        monthly("1.000000000000"),
    );
    let (own, mia) = (user("own"), user("mia"));
    let mut n = 0;
    let mut next = || {
        n += 1;
        req(&format!("req-{n}"))
    };

    for malformed in [
        "",
        "gnt",
        "gnt.team-keys",
        "gnt.team-keys.000000000000000000000000",
        "gnt.team-keys.000000000000000000000000.00",
        "gnt.Team.000000000000000000000000.0000000000000000000000000000000000000000000000000000000000000000",
        "xyz.team-keys.000000000000000000000000.0000000000000000000000000000000000000000000000000000000000000000",
        "gnt.team-keys.000000000000000000000000.0000000000000000000000000000000000000000000000000000000000000000.x",
        "gnt.team-keys.00000000000000000000000G.0000000000000000000000000000000000000000000000000000000000000000",
    ] {
        unauthenticated(ApiKey::parse(malformed));
    }

    let models = a.issue_key(&mia, Scope::Models).unwrap();
    assert!(is_held(&a.hold(
        &models.token.key(),
        &next(),
        &model_hold(CENT)
    )));
    forbidden(a.hold(&models.token.key(), &next(), &machine_hold(CENT)));

    let rotated = a.rotate_key(&mia, &models.id).unwrap();
    assert_eq!(rotated.scope, Scope::Models);
    unauthenticated(a.hold(&models.token.key(), &next(), &model_hold(CENT)));
    not_found(a.rotate_key(&mia, &models.id));
    assert!(is_held(&a.hold(
        &rotated.token.key(),
        &next(),
        &model_hold(CENT)
    )));
    forbidden(a.hold(&rotated.token.key(), &next(), &machine_hold(CENT)));

    a.revoke_key(&mia, &rotated.id).unwrap();
    unauthenticated(a.hold(&rotated.token.key(), &next(), &model_hold(CENT)));
    a.revoke_key(&mia, &rotated.id).unwrap();

    let live = a.issue_key(&mia, Scope::All).unwrap();
    let secret = secret_of(live.token.expose());
    let flipped = if secret.starts_with('0') { "1" } else { "0" };
    let wrong = ApiKey::parse(&format!(
        "gnt.team-keys.{}.{flipped}{}",
        live.id,
        &secret[1..]
    ));
    unauthenticated(a.hold(&wrong.unwrap(), &next(), &model_hold(CENT)));
    assert!(is_held(&a.hold(
        &live.token.key(),
        &next(),
        &machine_hold(CENT)
    )));
    let spare = key(&mut a, "mia", Scope::Machines);

    a.remove_member(&own, &mia).unwrap();
    for dead in [live.token.key(), spare.clone()] {
        unauthenticated(a.hold(&dead, &next(), &machine_hold(CENT)));
        unauthenticated(a.balance(Actor::Key(&dead)));
    }
    not_found(a.balance(Actor::User(&mia)));
    not_found(a.issue_key(&mia, Scope::All));

    a.add_member(&own, &mia, Role::Member).unwrap();
    for dead in [live.token.key(), spare] {
        unauthenticated(a.hold(&dead, &next(), &machine_hold(CENT)));
    }
    let fresh = key(&mut a, "mia", Scope::All);
    assert!(is_held(&a.hold(&fresh, &next(), &model_hold(CENT))));
    a.balance(Actor::User(&mia)).unwrap();
}

#[test]
fn revocation_stops_new_holds_and_the_in_flight_hold_settles_once() {
    let t = TestStore::new("revocation_stops_new_holds_and_the_in_flight_hold_settles_once");
    let accounts = accounts(&t);
    for id in ["team-revoke", "team-rotate", "team-remove"] {
        let mut a = team(&accounts, id, "own", &["mia"], monthly("1.000000000000"));
        let k = key(&mut a, "mia", Scope::All);
        let unheld = a.settle(&req("req-1"), &evt("done-1"), &FINAL_USAGE);
        assert!(
            matches!(
                unheld,
                Err(AccessError::Ledger(LedgerError::UnknownRequest))
            ),
            "{unheld:?}"
        );
        assert!(is_held(&a.hold(&k, &req("req-1"), &model_hold(CENT))));
        match id {
            "team-revoke" => a.revoke_key(&user("mia"), k.id()).unwrap(),
            "team-rotate" => drop(a.rotate_key(&user("mia"), k.id()).unwrap()),
            _ => a.remove_member(&user("own"), &user("mia")).unwrap(),
        }

        let settled = a
            .settle(&req("req-1"), &evt("done-1"), &FINAL_USAGE)
            .unwrap();
        let Status::Settled { charged, .. } = &settled.status else {
            panic!("{settled:?}")
        };
        assert_eq!(charged.total, usd(CENT));
        let replay = a
            .settle(&req("req-1"), &evt("done-1"), &FINAL_USAGE)
            .unwrap();
        assert_eq!(json(&replay), json(&settled));
        let after = balance("0.990000000000", ZERO, ZERO, "0.990000000000");
        assert_eq!(a.balance(Actor::User(&user("own"))).unwrap(), after);
        drop(a);
        assert_eq!(count_kind(&t, id, "settle"), 1);

        let before = t.dump(id);
        let mut a = accounts.open(&acct(id)).unwrap();
        unauthenticated(a.hold(&k, &req("req-2"), &model_hold(CENT)));
        assert_eq!(a.balance(Actor::User(&user("own"))).unwrap(), after);
        drop(a);
        assert_eq!(t.dump(id), before, "{id}");
    }
}

#[test]
fn concurrent_revocation_lets_no_later_hold_through() {
    let t = TestStore::new("concurrent_revocation_lets_no_later_hold_through");
    let mut a = team(
        &accounts(&t),
        "team-race",
        "own",
        &["mia"],
        monthly("10.000000000000"),
    );
    let k = key(&mut a, "mia", Scope::All);
    let writer = Arc::new(Mutex::new(a));
    let revoked = Arc::new(AtomicBool::new(false));
    let held = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(9));

    let holders: Vec<_> = (0..8)
        .map(|i| {
            let (writer, k, revoked, held, barrier) = (
                writer.clone(),
                k.clone(),
                revoked.clone(),
                held.clone(),
                barrier.clone(),
            );
            std::thread::spawn(move || {
                barrier.wait();
                let mut granted = Vec::new();
                for attempt in 0.. {
                    assert!(attempt < 10_000, "the revoker never ran");
                    let after_revoke = revoked.load(Ordering::SeqCst);
                    let request = req(&format!("h-{i}-{attempt}"));
                    let result = writer.lock().unwrap().hold(&k, &request, &model_hold(CENT));
                    if is_held(&result) && !after_revoke {
                        held.fetch_add(1, Ordering::SeqCst);
                        granted.push(request);
                    } else {
                        unauthenticated(result);
                    }
                    if after_revoke {
                        break;
                    }
                    std::thread::yield_now();
                }
                granted
            })
        })
        .collect();
    let revoker = {
        let (writer, k, revoked, held) = (writer.clone(), k.clone(), revoked.clone(), held.clone());
        std::thread::spawn(move || {
            barrier.wait();
            let deadline = Instant::now() + Duration::from_secs(60);
            while held.load(Ordering::SeqCst) < 8 {
                assert!(Instant::now() < deadline, "fewer than 8 holds were granted");
                std::thread::yield_now();
            }
            writer
                .lock()
                .unwrap()
                .revoke_key(&user("own"), k.id())
                .unwrap();
            revoked.store(true, Ordering::SeqCst);
        })
    };
    let granted: Vec<_> = holders
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    revoker.join().unwrap();
    assert!(granted.len() >= 8, "{granted:?}");

    let mut a = Arc::into_inner(writer).unwrap().into_inner().unwrap();
    for request in &granted {
        a.settle(request, &evt(&format!("done-{request}")), &FINAL_USAGE)
            .unwrap();
    }
    let left = usd("10.000000000000")
        .checked_sub(cents(granted.len() as u64))
        .unwrap()
        .to_string();
    assert_eq!(
        a.balance(Actor::User(&user("own"))).unwrap(),
        balance(&left, ZERO, ZERO, &left)
    );
    drop(a);
    assert_eq!(count_kind(&t, "team-race", "hold"), granted.len());
    assert_eq!(count_kind(&t, "team-race", "settle"), granted.len());
}

#[test]
fn recovery_kills_older_keys_and_open_holds_still_settle() {
    let t = TestStore::new("recovery_kills_older_keys_and_open_holds_still_settle");
    let mut a = team(
        &accounts(&t),
        "team-recover",
        "own",
        &["mia", "max"],
        monthly("1.000000000000"),
    );
    let (k1, k2) = (
        key(&mut a, "mia", Scope::All),
        key(&mut a, "mia", Scope::All),
    );
    let max = key(&mut a, "max", Scope::All);
    assert!(is_held(&a.hold(&k1, &req("req-open"), &model_hold(CENT))));

    a.recover(&user("mia")).unwrap();
    for dead in [&k1, &k2] {
        unauthenticated(a.hold(dead, &req("req-late"), &model_hold(CENT)));
        unauthenticated(a.balance(Actor::Key(dead)));
    }
    let settled = a
        .settle(&req("req-open"), &evt("done-open"), &FINAL_USAGE)
        .unwrap();
    assert!(
        matches!(settled.status, Status::Settled { .. }),
        "{settled:?}"
    );
    let k3 = key(&mut a, "mia", Scope::All);
    assert!(is_held(&a.hold(&k3, &req("req-new"), &model_hold(CENT))));
    assert!(is_held(&a.hold(&max, &req("req-max"), &model_hold(CENT))));

    a.recover(&user("mia")).unwrap();
    unauthenticated(a.hold(&k3, &req("req-after"), &model_hold(CENT)));
    let k4 = key(&mut a, "mia", Scope::All);
    assert!(is_held(&a.hold(&k4, &req("req-after"), &model_hold(CENT))));
    assert!(is_held(&a.hold(&max, &req("req-max-2"), &model_hold(CENT))));

    not_found(a.recover(&user("nobody")));
    a.remove_member(&user("own"), &user("max")).unwrap();
    not_found(a.recover(&user("max")));
}

#[test]
fn personal_and_team_accounts_never_cross() {
    let t = TestStore::new("personal_and_team_accounts_never_cross");
    let accounts = accounts(&t);
    let uma = user("uma");
    let mut p = accounts
        .create(
            &acct("acct-uma"),
            AccountKind::Personal,
            &uma,
            &DisplayName::parse("Uma").unwrap(),
        )
        .unwrap();
    let mut team_t = team(
        &accounts,
        "team-t",
        "tom",
        &["uma"],
        monthly("1.000000000000"),
    );
    let mut team_t2 = team(&accounts, "team-t2", "tia", &[], monthly("1.000000000000"));

    let report = p.spend(&uma).unwrap();
    assert_eq!(report.members.len(), 1);
    assert_eq!(
        (report.members[0].role, report.account_spent),
        (Role::Owner, Amount::ZERO)
    );
    forbidden(p.add_member(&uma, &user("zed"), Role::Member));

    team_t.balance(Actor::User(&uma)).unwrap();
    forbidden(team_t.spend(&uma));
    forbidden(team_t.set_member_cap(&uma, &uma, Some(cents(1))));
    forbidden(team_t.set_account_cap(&uma, None));
    forbidden(team_t.add_member(&uma, &user("zed"), Role::Member));
    forbidden(team_t.remove_member(&uma, &user("tom")));
    let uma_on_t = key(&mut team_t, "uma", Scope::All);

    not_found(team_t2.balance(Actor::User(&uma)));
    not_found(team_t2.spend(&uma));
    not_found(team_t2.issue_key(&uma, Scope::All));
    not_found(team_t2.receipts(Actor::User(&uma), &req("req-1")));
    unauthenticated(team_t2.balance(Actor::Key(&uma_on_t)));
    unauthenticated(team_t2.hold(&uma_on_t, &req("req-1"), &model_hold(CENT)));

    not_found(accounts.open(&acct("team-ghost")).map(|a| a.id().clone()));
    assert!(!t.dir().join("team-ghost.access.sqlite").exists());
    assert!(!t.file("team-ghost").exists());
}

#[test]
fn only_owners_see_billing_and_an_owner_always_remains() {
    let t = TestStore::new("only_owners_see_billing_and_an_owner_always_remains");
    let mut a = team(
        &accounts(&t),
        "team-bill",
        "own",
        &["mia", "max"],
        monthly("1.000000000000"),
    );
    let (own, mia, max) = (user("own"), user("mia"), user("max"));
    let k_mia = key(&mut a, "mia", Scope::All);
    let k_max = key(&mut a, "max", Scope::All);
    assert!(is_held(&a.hold(&k_mia, &req("req-mia"), &model_hold(CENT))));
    assert!(is_held(&a.hold(&k_max, &req("req-max"), &model_hold(CENT))));

    forbidden(a.set_member_cap(&mia, &max, Some(cents(1))));
    forbidden(a.set_account_cap(&mia, Some(cents(1))));
    forbidden(a.add_member(&mia, &user("new"), Role::Member));
    forbidden(a.remove_member(&mia, &max));
    forbidden(a.spend(&mia));
    not_found(a.revoke_key(&mia, k_max.id()));
    not_found(a.receipts(Actor::User(&mia), &req("req-max")));
    not_found(a.receipts(Actor::Key(&k_mia), &req("req-max")));
    not_found(a.receipts(Actor::User(&mia), &req("req-none")));
    assert_eq!(
        a.receipts(Actor::Key(&k_mia), &req("req-mia"))
            .unwrap()
            .len(),
        1
    );

    let report = a.spend(&own).unwrap();
    let spent: Vec<_> = report
        .members
        .iter()
        .map(|m| (m.user.as_str(), m.role, m.spent))
        .collect();
    assert_eq!(
        spent,
        [
            ("max", Role::Member, cents(1)),
            ("mia", Role::Member, cents(1)),
            ("own", Role::Owner, Amount::ZERO),
        ]
    );
    assert_eq!(report.account_spent, cents(2));
    assert_eq!(
        a.receipts(Actor::User(&own), &req("req-max"))
            .unwrap()
            .len(),
        1
    );
    a.set_member_cap(&own, &max, Some(cents(1))).unwrap();
    assert!(matches!(
        a.hold(&k_max, &req("req-max-2"), &model_hold(CENT)),
        Err(AccessError::MemberCapReached { .. })
    ));
    a.revoke_key(&own, k_max.id()).unwrap();
    unauthenticated(a.balance(Actor::Key(&k_max)));

    assert!(matches!(
        a.remove_member(&own, &own),
        Err(AccessError::LastOwner)
    ));
    assert!(matches!(
        a.add_member(&own, &own, Role::Member),
        Err(AccessError::LastOwner)
    ));
    a.add_member(&own, &max, Role::Owner).unwrap();
    a.spend(&max).unwrap();
    a.remove_member(&own, &own).unwrap();
    not_found(a.spend(&own));
    assert!(matches!(
        a.remove_member(&max, &max),
        Err(AccessError::LastOwner)
    ));
    a.remove_member(&mia, &mia).unwrap();
    not_found(a.balance(Actor::User(&mia)));
}

static MONTH_NOW: AtomicI64 = AtomicI64::new(DECEMBER_LAST_MS);
const DECEMBER_LAST_MS: i64 = 1_798_761_599_999;
const JANUARY_FIRST_MS: i64 = 1_798_761_600_000;

fn month_clock() -> i64 {
    MONTH_NOW.load(Ordering::SeqCst)
}

#[test]
fn caps_reset_at_the_utc_month_boundary() {
    let t = TestStore::new("caps_reset_at_the_utc_month_boundary");
    let mut a = team(
        &accounts_at(t.dir(), month_clock),
        "team-month",
        "own",
        &["mia"],
        monthly("1.000000000000"),
    );
    let (own, mia) = (user("own"), user("mia"));
    a.set_member_cap(&own, &mia, Some(cents(2))).unwrap();
    let k = key(&mut a, "mia", Scope::All);
    let cap_reached = |result: Result<Receipt, AccessError>| match result {
        Err(AccessError::MemberCapReached {
            cap,
            spent,
            required,
        }) => assert_eq!((cap, spent, required), (cents(2), cents(2), cents(1))),
        other => panic!("{other:?}"),
    };

    assert!(is_held(&a.hold(&k, &req("dec-1"), &model_hold(CENT))));
    assert!(is_held(&a.hold(&k, &req("dec-2"), &model_hold(CENT))));
    cap_reached(a.hold(&k, &req("dec-3"), &model_hold(CENT)));
    let december = a.spend(&own).unwrap();
    assert_eq!(december.period, "2026-12");
    assert_eq!(december.account_spent, cents(2));

    MONTH_NOW.store(JANUARY_FIRST_MS, Ordering::SeqCst);
    let january = a.spend(&own).unwrap();
    assert_eq!(
        (january.period.as_str(), january.account_spent),
        ("2027-01", Amount::ZERO)
    );
    assert!(is_held(&a.hold(&k, &req("jan-1"), &model_hold(CENT))));
    a.settle(&req("dec-1"), &evt("dec-1-done"), &FINAL_USAGE)
        .unwrap();
    let refund = Correction {
        refund: usd("0.004000000000"),
        reason: CorrectionReason::BillingError,
    };
    a.correct(&req("dec-1"), &evt("dec-1-fix"), &refund)
        .unwrap();
    assert_eq!(spent_by(&a, "own", "mia"), cents(1));
    assert!(is_held(&a.hold(&k, &req("jan-2"), &model_hold(CENT))));
    cap_reached(a.hold(&k, &req("jan-3"), &model_hold(CENT)));

    MONTH_NOW.store(DECEMBER_LAST_MS, Ordering::SeqCst);
    let december = a.spend(&own).unwrap();
    assert_eq!(december.period, "2026-12");
    assert_eq!(december.account_spent, usd("0.016000000000"));
    assert_eq!(spent_by(&a, "own", "mia"), usd("0.016000000000"));
    a.mark_pending(
        &req("dec-2"),
        &evt("dec-2-unknown"),
        PendingReason::UsageUnknown,
    )
    .unwrap();
    assert_eq!(spent_by(&a, "own", "mia"), usd("0.016000000000"));
    a.release(
        &req("dec-2"),
        &evt("dec-2-none"),
        ReleaseReason::ReconciledNoCharge,
    )
    .unwrap();
    assert_eq!(spent_by(&a, "own", "mia"), usd("0.006000000000"));
}

#[test]
fn same_request_key_from_two_members_conflicts_without_a_receipt() {
    let t = TestStore::new("same_request_key_from_two_members_conflicts_without_a_receipt");
    let mut a = team(
        &accounts(&t),
        "team-dup",
        "own",
        &["mia", "max"],
        monthly("1.000000000000"),
    );
    let k_mia = key(&mut a, "mia", Scope::All);
    let k_max = key(&mut a, "max", Scope::All);
    let first = a
        .hold(&k_mia, &req("req-shared"), &model_hold(CENT))
        .unwrap();

    let second = a.hold(&k_max, &req("req-shared"), &model_hold(CENT));
    assert!(matches!(second, Err(AccessError::Conflict)), "{second:?}");
    let other = a.hold(&k_max, &req("req-shared"), &model_hold("0.020000000000"));
    assert!(matches!(other, Err(AccessError::Conflict)), "{other:?}");
    let other = a.hold(&k_mia, &req("req-shared"), &model_hold("0.020000000000"));
    assert!(matches!(other, Err(AccessError::Conflict)), "{other:?}");
    not_found(a.receipts(Actor::Key(&k_max), &req("req-shared")));

    let retry = a
        .hold(&k_mia, &req("req-shared"), &model_hold(CENT))
        .unwrap();
    assert_eq!(json(&retry), json(&first));
    let receipts = a
        .receipts(Actor::User(&user("own")), &req("req-shared"))
        .unwrap();
    assert_eq!(receipts, [first]);
    assert_eq!(spent_by(&a, "own", "mia"), cents(1));
    assert_eq!(spent_by(&a, "own", "max"), Amount::ZERO);
    drop(a);
    assert_eq!(count_kind(&t, "team-dup", "hold"), 1);
}

#[test]
fn access_rollback_fails_closed_and_never_touches_the_ledger() {
    let t = TestStore::new("access_rollback_fails_closed_and_never_touches_the_ledger");
    let accounts = accounts(&t);
    let mut a = team(
        &accounts,
        "team-roll",
        "own",
        &["mia"],
        monthly("1.000000000000"),
    );
    let k = key(&mut a, "mia", Scope::All);
    a.hold(&k, &req("req-1"), &model_hold(CENT)).unwrap();
    a.settle(&req("req-1"), &evt("done-1"), &FINAL_USAGE)
        .unwrap();
    a.hold(&k, &req("req-2"), &model_hold(CENT)).unwrap();
    let owner = user("own");
    let balance = a.balance(Actor::User(&owner)).unwrap();
    let receipts: Vec<_> = ["req-1", "req-2"]
        .map(|r| a.receipts(Actor::User(&owner), &req(r)).unwrap())
        .into();
    drop(a);

    let ledger_reads = || {
        let ledger = t.open("team-roll");
        assert_eq!(ledger.balance().unwrap(), balance);
        for (r, expected) in ["req-1", "req-2"].iter().zip(&receipts) {
            assert_eq!(&ledger.receipts(&req(r)).unwrap(), expected);
        }
    };
    ledger_reads();

    let access = t.dir().join("team-roll.access.sqlite");
    std::fs::remove_file(&access).unwrap();
    not_found(accounts.open(&acct("team-roll")).map(|a| a.id().clone()));
    assert!(!access.exists());
    ledger_reads();

    let mut recreated = accounts
        .create(
            &acct("team-roll"),
            AccountKind::Team,
            &owner,
            &DisplayName::parse("Acme Robotics").unwrap(),
        )
        .unwrap();
    unauthenticated(recreated.hold(&k, &req("req-3"), &model_hold(CENT)));
    assert_eq!(recreated.balance(Actor::User(&owner)).unwrap(), balance);
    drop(recreated);
    ledger_reads();

    rusqlite::Connection::open(&access)
        .unwrap()
        .pragma_update(None, "user_version", 2)
        .unwrap();
    let bytes = std::fs::read(&access).unwrap();
    let newer = accounts.open(&acct("team-roll"));
    assert!(
        matches!(newer, Err(AccessError::SchemaTooNew)),
        "{:?}",
        newer.err()
    );
    assert_eq!(std::fs::read(&access).unwrap(), bytes);
}

#[test]
fn no_secret_at_rest_or_in_debug_output() {
    let t = TestStore::new("no_secret_at_rest_or_in_debug_output");
    let mut a = team(
        &accounts(&t),
        "team-secret",
        "own",
        &["mia"],
        monthly("1.000000000000"),
    );
    let issued = a.issue_key(&user("mia"), Scope::All).unwrap();
    let rotated = a.rotate_key(&user("mia"), &issued.id).unwrap();
    a.hold(&rotated.token.key(), &req("req-1"), &model_hold(CENT))
        .unwrap();
    let journal: Vec<String> = {
        drop(a);
        let conn = rusqlite::Connection::open(t.dir().join("team-secret.access.sqlite")).unwrap();
        let mut stmt = conn
            .prepare("SELECT at_ms || actor || action || subject FROM journal")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert!(journal.len() >= 4);

    for key in [&issued, &rotated] {
        let token = key.token.expose();
        let secret_hex = secret_of(token);
        let secret: Vec<u8> = (0..32)
            .map(|i| u8::from_str_radix(&secret_hex[2 * i..2 * i + 2], 16).unwrap())
            .collect();
        for entry in std::fs::read_dir(t.dir()).unwrap() {
            let path = entry.unwrap().path();
            let bytes = std::fs::read(&path).unwrap();
            for needle in [secret_hex.as_bytes(), &secret, token.as_bytes()] {
                assert!(
                    !bytes.windows(needle.len()).any(|w| w == needle),
                    "a token secret is stored in {}",
                    path.display()
                );
            }
        }
        assert!(journal.iter().all(|row| !row.contains(secret_hex)));
        for debug in [
            format!("{key:?}"),
            format!("{:?}", key.token),
            format!("{:?}", key.token.key()),
        ] {
            assert!(!debug.contains(secret_hex), "Debug output shows a secret");
        }
        assert_eq!(format!("{:?}", key.token), "Token(<redacted>)");
    }
}
