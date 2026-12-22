//! M4 access on the account's Durable Object SQLite. The Worker writes spend and
//! ledger entries in one `transactionSync`. Its spend rows keep the previous Worker
//! layout. Only the two-file native store needs `ledger_seq` for reconciliation.
//! The ledger owns `account`, so the Worker calls M4's table `access_account`.
//! Integers cross the binding through `crate::exact`.

use gannet_core::access::policy;
use gannet_core::access::{
    self, AccessError, AccountKind, ApiKey, DisplayName, Exposure, IssuedKey, KeyId, MemberSpend,
    Role, Scope, SpendReport, UserId,
};
use gannet_core::catalog::{Catalog, Item};
use gannet_core::money::Amount;
use gannet_core::receipt::{AccountId, Receipt, RequestKey};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use worker::{SqlStorage, SqlStorageValue};

use crate::account::Fail;
use crate::exact::{self, int};
use crate::ledger::LedgerError;

const WORKER_SCHEMA: &str = concat!(
    include_str!("../../../src/access/schema.sql"),
    include_str!("spend.sql"),
);
/// M4's job limits, grants and confirmed ends (aef129d `src/access/v2.sql`).
const M4_V2: &str = include_str!("../../../src/access/v2.sql");
/// The triggers that keep a previous Worker from paying for a burst; see the file.
pub const GUARD: &str = include_str!("guard.sql");

pub fn schema() -> String {
    WORKER_SCHEMA.replacen("CREATE TABLE account (", "CREATE TABLE access_account (", 1)
}

/// `GUARD`'s triggers by name, one statement each.
pub fn guard_triggers() -> impl Iterator<Item = (&'static str, &'static str)> {
    GUARD
        .split("\n\n")
        .map(str::trim)
        .filter(|block| block.starts_with("CREATE TRIGGER "))
        .filter_map(|block| Some((block.split_whitespace().nth(2)?, block)))
}

/// Brings any account object, whichever Worker wrote it, to M4's v2 tables and this build's
/// downgrade guard. Idempotent; run in one transaction on every load.
///
/// The account's paid consent moves once from the legacy plan columns, which a previous
/// Worker reads, into `burst_allowance`; the legacy columns then stay 0. A grant kept by
/// the 10bc4b4 candidate in `member_burst` at the member's current generation becomes
/// M4's `member.burst`.
pub fn upgrade(sql: &SqlStorage) -> Result<(), Fail> {
    #[derive(Deserialize)]
    struct Layout {
        layout: String,
    }
    let row: Layout = sql.exec(include_str!("access_layout.sql"), None)?.one()?;
    match row.layout.as_str() {
        "legacy" => {
            for statement in M4_V2.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                sql.exec(statement, None)?;
            }
        }
        "guarded" => {}
        _ => return Err(Fail::Http(503, "schema_mismatch")),
    }
    sql.exec(
        "CREATE TABLE IF NOT EXISTS stream_tier (
           price TEXT PRIMARY KEY, streams INTEGER NOT NULL, ceiling INTEGER
         ) STRICT",
        None,
    )?;
    sql.exec("DELETE FROM stream_tier", None)?;
    let tiers = &Catalog::current().tiers;
    for (i, tier) in tiers.iter().enumerate() {
        sql.exec(
            "INSERT INTO stream_tier (price, streams, ceiling) VALUES (?1, ?2, ?3)",
            vec![
                tier.seat_price.to_string().into(),
                int(tier.streams.get() as i64),
                tiers
                    .get(i + 1)
                    .map_or(SqlStorageValue::Null, |next| int(next.streams.get() as i64)),
            ],
        )?;
    }
    // What Gannet measured before it sent a prompt. A previous Worker ignores this table and
    // still caps each charge at the hold.
    sql.exec(
        "CREATE TABLE IF NOT EXISTS prompt_limit (
           request TEXT PRIMARY KEY, input_max INTEGER NOT NULL, output_max INTEGER NOT NULL
         ) STRICT",
        None,
    )?;
    if has_table(sql, "member_burst")? {
        sql.exec(
            "UPDATE member SET burst = 1 WHERE EXISTS (
               SELECT 1 FROM member_burst b WHERE b.user = member.user AND b.generation = member.generation)",
            None,
        )?;
        sql.exec("DROP TABLE member_burst", None)?;
    }
    sql.exec(
        "CREATE TABLE IF NOT EXISTS burst_allowance (
           id INTEGER PRIMARY KEY CHECK (id = 1),
           enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
           cap INTEGER NOT NULL CHECK (cap >= 0)
         ) STRICT",
        None,
    )?;
    sql.exec(
        "INSERT OR IGNORE INTO burst_allowance (id, enabled, cap) VALUES (1,
           COALESCE((SELECT burst_enabled FROM plan WHERE id = 1), 0),
           COALESCE((SELECT burst_cap FROM plan WHERE id = 1), 0))",
        None,
    )?;
    // Legacy burst values with the guard absent came from a previous Worker: they may only lower.
    sql.exec(
        "UPDATE burst_allowance SET
           enabled = MIN(enabled, (SELECT burst_enabled FROM plan WHERE id = 1)),
           cap = MIN(cap, (SELECT burst_cap FROM plan WHERE id = 1))
         WHERE EXISTS (SELECT 1 FROM plan WHERE id = 1 AND (burst_enabled != 0 OR burst_cap != 0))",
        None,
    )?;
    for (name, _) in guard_triggers() {
        sql.exec(&format!("DROP TRIGGER IF EXISTS {name}"), None)?;
    }
    sql.exec(
        "UPDATE plan SET burst_enabled = 0, burst_cap = 0 WHERE burst_enabled != 0 OR burst_cap != 0",
        None,
    )?;
    for (_, statement) in guard_triggers() {
        sql.exec(statement, None)?;
    }
    Ok(())
}

/// Whether this object carries the whole guard: every trigger as written, and legacy plan
/// columns a previous Worker would read as no bursts.
pub fn guarded(sql: &SqlStorage) -> Result<bool, Fail> {
    #[derive(Deserialize)]
    struct Row {
        name: String,
        sql: String,
    }
    let stored: Vec<Row> = sql
        .exec(
            "SELECT name, sql FROM sqlite_master WHERE type = 'trigger'",
            None,
        )?
        .to_array()?;
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let triggers = guard_triggers().all(|(name, statement)| {
        stored
            .iter()
            .any(|r| r.name == name && norm(&r.sql) == norm(statement))
    });
    let open: Vec<serde_json::Value> = sql
        .exec(
            "SELECT 1 AS one FROM plan WHERE burst_enabled != 0 OR burst_cap != 0",
            None,
        )?
        .to_array()?;
    Ok(triggers && open.is_empty() && has_table(sql, "burst_allowance")?)
}

fn has_table(sql: &SqlStorage, name: &str) -> Result<bool, Fail> {
    let rows: Vec<serde_json::Value> = sql
        .exec(
            "SELECT 1 AS one FROM sqlite_master WHERE type = 'table' AND name = ?1",
            vec![name.into()],
        )?
        .to_array()?;
    Ok(!rows.is_empty())
}

/// The account's paid consent: `None` until an owner enables bursts, else the cap.
pub fn allowance(sql: &SqlStorage) -> Result<Option<Amount>, Fail> {
    #[derive(Deserialize)]
    struct Row {
        enabled: String,
        cap: String,
    }
    let row: Row = sql
        .exec(
            "SELECT CAST(enabled AS TEXT) AS enabled, CAST(cap AS TEXT) AS cap FROM burst_allowance",
            None,
        )?
        .one()?;
    (row.enabled == "1").then(|| pico(&row.cap)).transpose()
}

/// Written after the legacy plan, whose trigger has just lowered it.
pub fn set_allowance(sql: &SqlStorage, enabled: bool, cap: Amount) -> Result<(), Fail> {
    sql.exec(
        "UPDATE burst_allowance SET enabled = ?1, cap = ?2",
        vec![int(i64::from(enabled)), int(cap.pico() as i64)],
    )?;
    Ok(())
}

/// Owner only, for an active member. Granting twice or revoking an absent grant is a no-op.
pub fn set_member_burst(
    sql: &SqlStorage,
    now: i64,
    by: &UserId,
    target: &UserId,
    granted: bool,
) -> Result<(), Fail> {
    owner(sql, by)?;
    member(sql, target)?;
    sql.exec(
        "UPDATE member SET burst = ?2 WHERE user = ?1",
        vec![target.as_str().into(), int(i64::from(granted))],
    )?;
    journal(sql, now, &user(by), "set_member_burst", target.as_str())?;
    Ok(())
}

/// Owner only, for an active member. Lowering it stops nothing that already runs.
pub fn set_member_jobs(
    sql: &SqlStorage,
    now: i64,
    by: &UserId,
    target: &UserId,
    jobs: Option<u32>,
) -> Result<(), Fail> {
    owner(sql, by)?;
    member(sql, target)?;
    sql.exec(
        "UPDATE member SET jobs = ?2 WHERE user = ?1",
        vec![
            target.as_str().into(),
            jobs.map_or(SqlStorageValue::Null, |n| int(i64::from(n))),
        ],
    )?;
    journal(sql, now, &user(by), "set_member_jobs", target.as_str())?;
    Ok(())
}

/// `user`'s jobs not yet settled, released or confirmed ended. Billing pending does not
/// end a job.
pub fn running(sql: &SqlStorage, user: &UserId) -> Result<u32, Fail> {
    #[derive(Deserialize)]
    struct Row {
        n: String,
    }
    let row: Row = sql
        .exec(
            "SELECT CAST(COUNT(*) AS TEXT) AS n FROM spend
             WHERE user = ?1 AND state != 'closed' AND ended = 0",
            vec![user.as_str().into()],
        )?
        .one()?;
    row.n.parse().map_err(|_| LedgerError::Invariant.into())
}

/// Proof that a job stopped frees its slot and leaves its money alone. An unknown stop
/// never calls this. Returns whether this call ended it.
pub fn confirm_end(sql: &SqlStorage, now: i64, request: &RequestKey) -> Result<bool, Fail> {
    let open: Vec<serde_json::Value> = sql
        .exec(
            "SELECT 1 AS one FROM spend WHERE request = ?1 AND state != 'closed' AND ended = 0",
            vec![request.as_str().into()],
        )?
        .to_array()?;
    if open.is_empty() {
        return Ok(false);
    }
    let seq = journal(sql, now, "system", "confirm_end", request.as_str())?;
    sql.exec(
        "UPDATE spend SET ended = 1, seq = ?2 WHERE request = ?1",
        vec![request.as_str().into(), int(seq)],
    )?;
    Ok(true)
}

pub struct Member {
    pub user: UserId,
    pub role: Role,
    generation: i64,
    cap: Option<Amount>,
    pub jobs: Option<u32>,
    pub burst: bool,
}

/// Idempotent for an identical kind, owner and name; anything else is `Conflict`.
pub fn create(
    sql: &SqlStorage,
    now: i64,
    account: &AccountId,
    kind: AccountKind,
    owner: &UserId,
    name: &DisplayName,
) -> Result<(), Fail> {
    #[derive(Deserialize)]
    struct Row {
        account: String,
        kind: String,
        name: String,
    }
    let rows: Vec<Row> = sql
        .exec("SELECT account, kind, name FROM access_account", None)?
        .to_array()?;
    let Some(row) = rows.into_iter().next() else {
        sql.exec(
            "INSERT INTO access_account (id, account, kind, name) VALUES (1, ?1, ?2, ?3)",
            vec![account.as_str().into(), text(kind)?, name.as_str().into()],
        )?;
        sql.exec(
            "INSERT INTO member (user, role, active, generation) VALUES (?1, 'owner', 1, 0)",
            vec![owner.as_str().into()],
        )?;
        journal(sql, now, &user(owner), "create", account.as_str())?;
        return Ok(());
    };
    if row.account != account.as_str() {
        return Err(LedgerError::WrongAccount.into());
    }
    let owns = active_member(sql, owner)?.is_some_and(|m| m.role == Role::Owner);
    if row.kind != text_str(kind)? || row.name != name.as_str() || !owns {
        return Err(AccessError::Conflict.into());
    }
    Ok(())
}

/// Check the same grant the server accepted, including on checkout replay.
pub fn billing_owner(sql: &SqlStorage, by: &UserId, generation: &str) -> Result<(), Fail> {
    if owner(sql, by)?.generation.to_string() != generation {
        return Err(AccessError::Unauthenticated.into());
    }
    Ok(())
}

/// Owner only. On an active member it changes the role.
pub fn add_member(
    sql: &SqlStorage,
    now: i64,
    by: &UserId,
    target: &UserId,
    role: Role,
) -> Result<(), Fail> {
    owner(sql, by)?;
    #[derive(Deserialize)]
    struct Row {
        kind: String,
    }
    let row: Row = sql.exec("SELECT kind FROM access_account", None)?.one()?;
    if parse::<AccountKind>(&row.kind)? == AccountKind::Personal {
        return Err(AccessError::Forbidden.into());
    }
    match active_member(sql, target)? {
        Some(current) if current.role == role => return Ok(()),
        Some(current) if current.role == Role::Owner => keep_an_owner(sql, target)?,
        Some(_) => {}
        None => crate::billing::check_new_member(sql, now)?,
    }
    sql.exec(
        "INSERT INTO member (user, role, active, generation) VALUES (?1, ?2, 1, 0)
         ON CONFLICT (user) DO UPDATE SET role = excluded.role, active = 1",
        vec![target.as_str().into(), text(role)?],
    )?;
    journal(sql, now, &user(by), "add_member", target.as_str())?;
    Ok(())
}

/// An owner removes anyone; a member may remove itself. Every key of the removed user dies,
/// and so does its burst grant.
pub fn remove_member(sql: &SqlStorage, now: i64, by: &UserId, target: &UserId) -> Result<(), Fail> {
    if member(sql, by)?.role != Role::Owner && by != target {
        return Err(AccessError::Forbidden.into());
    }
    let Some(found) = active_member(sql, target)? else {
        return Ok(());
    };
    if found.role == Role::Owner {
        keep_an_owner(sql, target)?;
    }
    sql.exec(
        "UPDATE member SET active = 0, generation = generation + 1, burst = 0 WHERE user = ?1",
        vec![target.as_str().into()],
    )?;
    journal(sql, now, &user(by), "remove_member", target.as_str())?;
    Ok(())
}

pub fn set_member_cap(
    sql: &SqlStorage,
    now: i64,
    by: &UserId,
    target: &UserId,
    cap: Option<Amount>,
) -> Result<(), Fail> {
    owner(sql, by)?;
    member(sql, target)?;
    sql.exec(
        "UPDATE member SET cap = ?2 WHERE user = ?1",
        vec![target.as_str().into(), pico_value(cap)],
    )?;
    journal(sql, now, &user(by), "set_member_cap", target.as_str())?;
    Ok(())
}

pub fn set_account_cap(
    sql: &SqlStorage,
    now: i64,
    account: &AccountId,
    by: &UserId,
    cap: Option<Amount>,
) -> Result<(), Fail> {
    owner(sql, by)?;
    sql.exec("UPDATE access_account SET cap = ?1", vec![pico_value(cap)])?;
    journal(sql, now, &user(by), "set_account_cap", account.as_str())?;
    Ok(())
}

/// Owner only: the current UTC month.
pub fn spend(sql: &SqlStorage, now: i64, by: &UserId) -> Result<SpendReport, Fail> {
    owner(sql, by)?;
    let period = access::period(now);
    #[derive(Deserialize)]
    struct Row {
        user: String,
        role: String,
        active: String,
        cap: Option<String>,
        spent: String,
        jobs: Option<String>,
        running: String,
        burst: String,
    }
    let rows: Vec<Row> = sql
        .exec(
            "SELECT m.user AS user, m.role AS role, CAST(m.active AS TEXT) AS active,
                    CAST(m.cap AS TEXT) AS cap, CAST(COALESCE(SUM(s.exposure), 0) AS TEXT) AS spent,
                    CAST(m.jobs AS TEXT) AS jobs,
                    CAST((SELECT COUNT(*) FROM spend r WHERE r.user = m.user AND r.state != 'closed' AND r.ended = 0) AS TEXT) AS running,
                    CAST(m.burst AS TEXT) AS burst
             FROM member m LEFT JOIN spend s ON s.user = m.user AND s.period = ?1
             GROUP BY m.user HAVING m.active = 1 OR COUNT(s.request) > 0
             ORDER BY m.user",
            vec![period.as_str().into()],
        )?
        .to_array()?;
    let members = rows
        .into_iter()
        .map(|r| {
            let role = parse(&r.role)?;
            let active = r.active == "1";
            Ok(MemberSpend {
                user: UserId::parse(r.user).map_err(|_| LedgerError::Invariant)?,
                role,
                active,
                cap: r.cap.as_deref().map(pico).transpose()?,
                spent: pico(&r.spent)?,
                jobs: r
                    .jobs
                    .map(|j| j.parse())
                    .transpose()
                    .map_err(|_| LedgerError::Invariant)?,
                running: r.running.parse().map_err(|_| LedgerError::Invariant)?,
                may_burst: active && policy::may_burst(role, r.burst == "1"),
            })
        })
        .collect::<Result<_, Fail>>()?;
    Ok(SpendReport {
        account_cap: account_cap(sql)?,
        account_spent: account_spent(sql, &period)?,
        period,
        members,
    })
}

/// Any active member, for its own use.
pub fn issue_key(
    sql: &SqlStorage,
    now: i64,
    account: &AccountId,
    by: &UserId,
    scope: Scope,
) -> Result<IssuedKey, Fail> {
    let holder = member(sql, by)?;
    let (issued, secret_sha256) = access::issue(account, scope);
    let seq = journal(sql, now, &user(by), "issue_key", issued.id.as_str())?;
    insert_key(sql, &holder, &issued, &secret_sha256, seq)?;
    Ok(issued)
}

/// Replaces one of the caller's live keys with a new one of the same scope; the old one dies at once.
pub fn rotate_key(
    sql: &SqlStorage,
    now: i64,
    account: &AccountId,
    by: &UserId,
    key: &KeyId,
) -> Result<IssuedKey, Fail> {
    let holder = member(sql, by)?;
    #[derive(Deserialize)]
    struct Row {
        scope: String,
    }
    let rows: Vec<Row> = sql
        .exec(
            "SELECT scope FROM key
             WHERE id = ?1 AND user = ?2 AND generation = ?3 AND revoked_seq IS NULL",
            vec![
                key.as_str().into(),
                by.as_str().into(),
                int(holder.generation),
            ],
        )?
        .to_array()?;
    let row = rows.into_iter().next().ok_or(AccessError::NotFound)?;
    let scope: Scope = parse(&row.scope)?;
    let seq = journal(sql, now, &user(by), "rotate_key", key.as_str())?;
    sql.exec(
        "UPDATE key SET revoked_seq = ?2 WHERE id = ?1",
        vec![key.as_str().into(), int(seq)],
    )?;
    let (issued, secret_sha256) = access::issue(account, scope);
    insert_key(sql, &holder, &issued, &secret_sha256, seq)?;
    Ok(issued)
}

/// Idempotent. A member revokes its own keys; an owner may revoke anyone's.
pub fn revoke_key(sql: &SqlStorage, now: i64, by: &UserId, key: &KeyId) -> Result<(), Fail> {
    let actor = member(sql, by)?;
    #[derive(Deserialize)]
    struct Row {
        user: String,
        revoked_seq: Option<String>,
    }
    let rows: Vec<Row> = sql
        .exec(
            "SELECT user, CAST(revoked_seq AS TEXT) AS revoked_seq FROM key WHERE id = ?1",
            vec![key.as_str().into()],
        )?
        .to_array()?;
    let row = rows.into_iter().next().ok_or(AccessError::NotFound)?;
    if row.user != by.as_str() && actor.role != Role::Owner {
        return Err(AccessError::NotFound.into());
    }
    if row.revoked_seq.is_some() {
        return Ok(());
    }
    let seq = journal(sql, now, &user(by), "revoke_key", key.as_str())?;
    sql.exec(
        "UPDATE key SET revoked_seq = ?2 WHERE id = ?1",
        vec![key.as_str().into(), int(seq)],
    )?;
    Ok(())
}

/// For a user the web server has just re-authenticated: every key issued before now dies.
/// Recovery keeps the burst grant; the guard clears it on the generation change, so it is
/// put back here, where a previous Worker's recovery leaves it cleared.
pub fn recover(sql: &SqlStorage, now: i64, target: &UserId) -> Result<(), Fail> {
    let found = member(sql, target)?;
    sql.exec(
        "UPDATE member SET generation = generation + 1 WHERE user = ?1",
        vec![target.as_str().into()],
    )?;
    sql.exec(
        "UPDATE member SET burst = ?2 WHERE user = ?1",
        vec![target.as_str().into(), int(i64::from(found.burst))],
    )?;
    journal(sql, now, &user(target), "recover", target.as_str())?;
    Ok(())
}

/// Every key failure is the same `Unauthenticated`, so the answer discloses nothing.
pub fn authenticate(
    sql: &SqlStorage,
    account: &AccountId,
    key: &ApiKey,
) -> Result<(Member, Scope), Fail> {
    if key.account() != account {
        return Err(AccessError::Unauthenticated.into());
    }
    #[derive(Deserialize)]
    struct Row {
        user: String,
        #[serde(deserialize_with = "exact::de")]
        generation: i64,
        scope: String,
        secret: String,
        revoked_seq: Option<String>,
    }
    let rows: Vec<Row> = sql
        .exec(
            "SELECT user, CAST(generation AS TEXT) AS generation, scope, hex(secret_sha256) AS secret,
                    CAST(revoked_seq AS TEXT) AS revoked_seq
             FROM key WHERE id = ?1",
            vec![key.id().as_str().into()],
        )?
        .to_array()?;
    let row = rows
        .into_iter()
        .next()
        .ok_or(AccessError::Unauthenticated)?;
    let holder = UserId::parse(row.user)
        .ok()
        .map(|u| active_member(sql, &u))
        .transpose()?
        .flatten()
        .ok_or(AccessError::Unauthenticated)?;
    let valid = unhex(&row.secret).is_some_and(|secret| key.matches(&secret))
        && row.revoked_seq.is_none()
        && row.generation == holder.generation;
    if !valid {
        return Err(AccessError::Unauthenticated.into());
    }
    Ok((holder, parse(&row.scope)?))
}

/// Authenticates the key and checks its scope for `item`. Returns the holder and the
/// fingerprint of an earlier spend row for this request key, which only its own
/// holder may reuse.
pub fn admit(
    sql: &SqlStorage,
    account: &AccountId,
    key: &ApiKey,
    request: &RequestKey,
    item: &Item,
) -> Result<(Member, Option<String>), Fail> {
    let (holder, scope) = authenticate(sql, account, key)?;
    if !scope.allows(item) {
        return Err(AccessError::Forbidden.into());
    }
    #[derive(Deserialize)]
    struct Row {
        user: String,
        fingerprint: String,
    }
    let rows: Vec<Row> = sql
        .exec(
            "SELECT user, fingerprint FROM spend WHERE request = ?1",
            vec![request.as_str().into()],
        )?
        .to_array()?;
    match rows.into_iter().next() {
        Some(row) if row.user != holder.user.as_str() => Err(AccessError::Conflict.into()),
        Some(row) => Ok((holder, Some(row.fingerprint))),
        None => Ok((holder, None)),
    }
}

/// M4's spend fingerprint: the holder and what was held.
pub fn fingerprint(holder: &Member, price_version: &str, item: &Item, max: Amount) -> String {
    let payload = json!({
        "user": holder.user,
        "price_version": price_version,
        "item": item,
        "max": max,
    });
    hex(&Sha256::digest(
        serde_json::to_vec(&payload).expect("a JSON value always serializes"),
    ))
}

/// The member cap, then the account cap, for the current UTC month.
pub fn caps(sql: &SqlStorage, now: i64, holder: &Member, max: Amount) -> Result<(), Fail> {
    let period = access::period(now);
    #[derive(Deserialize)]
    struct Row {
        spent: String,
    }
    let row: Row = sql
        .exec(
            "SELECT CAST(COALESCE(SUM(exposure), 0) AS TEXT) AS spent FROM spend WHERE period = ?1 AND user = ?2",
            vec![period.as_str().into(), holder.user.as_str().into()],
        )?
        .one()?;
    let spent = pico(&row.spent)?;
    if let Some(cap) = holder.cap
        && spent.checked_add(max).map_err(LedgerError::from)? > cap
    {
        return Err(AccessError::MemberCapReached {
            cap,
            spent,
            required: max,
        }
        .into());
    }
    if let Some(cap) = account_cap(sql)?
        && account_spent(sql, &period)?
            .checked_add(max)
            .map_err(LedgerError::from)?
            > cap
    {
        return Err(AccessError::AccountCapReached.into());
    }
    Ok(())
}

/// The spend row of a new hold, already reduced from its ledger receipts.
pub fn reserved(
    sql: &SqlStorage,
    now: i64,
    holder: &Member,
    key: &KeyId,
    request: &RequestKey,
    fingerprint: &str,
    receipts: &[Receipt],
) -> Result<(), Fail> {
    let (state, exposure) = reduce(receipts)?.ok_or(LedgerError::Invariant)?;
    let seq = journal(sql, now, &format!("key:{key}"), "reserve", request.as_str())?;
    sql.exec(
        "INSERT INTO spend (request, user, key, period, fingerprint, exposure, state, seq)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        vec![
            request.as_str().into(),
            holder.user.as_str().into(),
            key.as_str().into(),
            access::period(now).into(),
            fingerprint.into(),
            int(exposure.pico() as i64),
            state.into(),
            int(seq),
        ],
    )?;
    Ok(())
}

/// Brings a spend row to what the request's ledger receipts now expose.
pub fn sync(
    sql: &SqlStorage,
    now: i64,
    request: &RequestKey,
    receipts: &[Receipt],
) -> Result<(), Fail> {
    let next = reduce(receipts)?;
    #[derive(Deserialize)]
    struct Row {
        state: String,
        exposure: String,
    }
    let rows: Vec<Row> = sql
        .exec(
            "SELECT state, CAST(exposure AS TEXT) AS exposure FROM spend WHERE request = ?1",
            vec![request.as_str().into()],
        )?
        .to_array()?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(());
    };
    let current = (row.state.as_str(), pico(&row.exposure)?);
    if next == Some(current) || (next.is_none() && current.0 != "reserved") {
        return Ok(());
    }
    let seq = journal(sql, now, "system", "sync", request.as_str())?;
    match next {
        Some((state, exposure)) => sql.exec(
            "UPDATE spend SET state = ?2, exposure = ?3, seq = ?4 WHERE request = ?1",
            vec![
                request.as_str().into(),
                state.into(),
                int(exposure.pico() as i64),
                int(seq),
            ],
        )?,
        None => sql.exec(
            "DELETE FROM spend WHERE request = ?1",
            vec![request.as_str().into()],
        )?,
    };
    Ok(())
}

/// M4's receipt rule: an owner reads any request, a member only its own.
pub fn may_read(sql: &SqlStorage, reader: &Member, request: &RequestKey) -> Result<bool, Fail> {
    if reader.role == Role::Owner {
        return Ok(true);
    }
    #[derive(Deserialize)]
    struct Row {
        user: String,
    }
    let rows: Vec<Row> = sql
        .exec(
            "SELECT user FROM spend WHERE request = ?1",
            vec![request.as_str().into()],
        )?
        .to_array()?;
    Ok(rows.first().is_some_and(|r| r.user == reader.user.as_str()))
}

fn reduce(receipts: &[Receipt]) -> Result<Option<(&'static str, Amount)>, Fail> {
    Ok(access::exposure(receipts)
        .map_err(|_| LedgerError::Invariant)?
        .map(|e| match e {
            Exposure::Open(amount) => ("open", amount),
            Exposure::Closed(amount) => ("closed", amount),
        }))
}

fn active_member(sql: &SqlStorage, target: &UserId) -> Result<Option<Member>, Fail> {
    #[derive(Deserialize)]
    struct Row {
        role: String,
        #[serde(deserialize_with = "exact::de")]
        generation: i64,
        cap: Option<String>,
        jobs: Option<String>,
        burst: String,
    }
    let rows: Vec<Row> = sql
        .exec(
            "SELECT role, CAST(generation AS TEXT) AS generation, CAST(cap AS TEXT) AS cap,
                    CAST(jobs AS TEXT) AS jobs, CAST(burst AS TEXT) AS burst
             FROM member WHERE user = ?1 AND active = 1",
            vec![target.as_str().into()],
        )?
        .to_array()?;
    rows.into_iter()
        .next()
        .map(|r| {
            Ok(Member {
                user: target.clone(),
                role: parse(&r.role)?,
                generation: r.generation,
                cap: r.cap.as_deref().map(pico).transpose()?,
                jobs: r
                    .jobs
                    .map(|j| j.parse())
                    .transpose()
                    .map_err(|_| LedgerError::Invariant)?,
                burst: r.burst == "1",
            })
        })
        .transpose()
}

/// The web session names one grant. Removing and re-adding the same user or
/// recovering the account increments its generation and invalidates the session.
pub fn web_member(sql: &SqlStorage, user: &UserId, generation: &str) -> Result<Member, Fail> {
    Ok(active_member(sql, user)?
        .filter(|m| m.generation.to_string() == generation)
        .ok_or(AccessError::Unauthenticated)?)
}

fn member(sql: &SqlStorage, target: &UserId) -> Result<Member, Fail> {
    Ok(active_member(sql, target)?.ok_or(AccessError::NotFound)?)
}

fn owner(sql: &SqlStorage, target: &UserId) -> Result<Member, Fail> {
    let found = member(sql, target)?;
    match found.role {
        Role::Owner => Ok(found),
        Role::Member => Err(AccessError::Forbidden.into()),
    }
}

fn keep_an_owner(sql: &SqlStorage, leaving: &UserId) -> Result<(), Fail> {
    #[derive(Deserialize)]
    struct Row {
        #[serde(deserialize_with = "exact::de")]
        n: i64,
    }
    let row: Row = sql
        .exec(
            "SELECT CAST(COUNT(*) AS TEXT) AS n FROM member WHERE role = 'owner' AND active = 1 AND user != ?1",
            vec![leaving.as_str().into()],
        )?
        .one()?;
    if row.n == 0 {
        Err(AccessError::LastOwner.into())
    } else {
        Ok(())
    }
}

fn account_cap(sql: &SqlStorage) -> Result<Option<Amount>, Fail> {
    #[derive(Deserialize)]
    struct Row {
        cap: Option<String>,
    }
    let row: Row = sql
        .exec("SELECT CAST(cap AS TEXT) AS cap FROM access_account", None)?
        .one()?;
    row.cap.as_deref().map(pico).transpose()
}

fn account_spent(sql: &SqlStorage, period: &str) -> Result<Amount, Fail> {
    #[derive(Deserialize)]
    struct Row {
        spent: String,
    }
    let row: Row = sql
        .exec(
            "SELECT CAST(COALESCE(SUM(exposure), 0) AS TEXT) AS spent FROM spend WHERE period = ?1",
            vec![period.into()],
        )?
        .one()?;
    pico(&row.spent)
}

fn insert_key(
    sql: &SqlStorage,
    holder: &Member,
    issued: &IssuedKey,
    secret_sha256: &[u8; 32],
    seq: i64,
) -> Result<(), Fail> {
    sql.exec(
        "INSERT INTO key (id, user, generation, scope, secret_sha256, issued_seq)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        vec![
            issued.id.as_str().into(),
            holder.user.as_str().into(),
            int(holder.generation),
            text(issued.scope)?,
            SqlStorageValue::Blob(secret_sha256.to_vec()),
            int(seq),
        ],
    )?;
    Ok(())
}

fn journal(
    sql: &SqlStorage,
    at_ms: i64,
    actor: &str,
    action: &str,
    subject: &str,
) -> Result<i64, Fail> {
    #[derive(Deserialize)]
    struct Row {
        #[serde(deserialize_with = "exact::de")]
        seq: i64,
    }
    let row: Row = sql
        .exec(
            "INSERT INTO journal (at_ms, actor, action, subject) VALUES (?1, ?2, ?3, ?4)
             RETURNING CAST(seq AS TEXT) AS seq",
            vec![int(at_ms), actor.into(), action.into(), subject.into()],
        )?
        .one()?;
    Ok(row.seq)
}

fn user(user: &UserId) -> String {
    format!("user:{user}")
}

fn pico(text: &str) -> Result<Amount, Fail> {
    exact::parse(text)
        .and_then(|p| u64::try_from(p).ok())
        .and_then(|p| Amount::from_pico(p).ok())
        .ok_or_else(|| LedgerError::Invariant.into())
}

fn pico_value(amount: Option<Amount>) -> SqlStorageValue {
    amount.map_or(SqlStorageValue::Null, |a| int(a.pico() as i64))
}

fn text_str<T: Serialize>(value: T) -> Result<String, Fail> {
    match serde_json::to_value(value)? {
        serde_json::Value::String(s) => Ok(s),
        _ => Err(LedgerError::Invariant.into()),
    }
}

fn text<T: Serialize>(value: T) -> Result<SqlStorageValue, Fail> {
    Ok(text_str(value)?.into())
}

fn parse<T: DeserializeOwned>(text: &str) -> Result<T, Fail> {
    serde_json::from_value(serde_json::Value::String(text.to_owned()))
        .map_err(|_| LedgerError::Invariant.into())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// SQLite's `hex()` is upper case.
fn unhex(text: &str) -> Option<Vec<u8>> {
    let digit = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let (pairs, rest) = text.as_bytes().as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    pairs
        .iter()
        .map(|&[high, low]| Some(digit(high)? << 4 | digit(low)?))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{WORKER_SCHEMA, guard_triggers, schema, unhex};

    #[test]
    fn the_guard_has_one_statement_per_trigger() {
        let names: Vec<&str> = guard_triggers().map(|(name, _)| name).collect();
        assert_eq!(
            names,
            [
                "plan_ins",
                "plan_upd",
                "plan_new",
                "member_gen",
                "spend_jobs",
                "request_streams"
            ]
        );
        for (name, statement) in guard_triggers() {
            assert!(statement.starts_with(&format!("CREATE TRIGGER {name} ")));
            assert!(statement.ends_with("END"), "{name}");
            assert_eq!(statement.matches("\nEND").count(), 1, "{name}");
        }
    }

    #[test]
    fn only_the_access_account_table_is_renamed() {
        assert_eq!(WORKER_SCHEMA.matches("CREATE TABLE account (").count(), 1);
        let renamed = schema();
        assert!(!renamed.contains("CREATE TABLE account ("));
        assert_eq!(
            renamed.replacen("CREATE TABLE access_account (", "CREATE TABLE account (", 1),
            WORKER_SCHEMA
        );
    }

    #[test]
    fn unhex_reads_sqlite_hex() {
        assert_eq!(unhex("00FFa0"), Some(vec![0, 255, 160]));
        assert_eq!(unhex("0"), None);
        assert_eq!(unhex("0G"), None);
    }
}
