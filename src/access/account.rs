use std::collections::HashSet;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use rusqlite::types::{Assign, FromSql, FromSqlError, FromSqlResult, ToSql, Type, ValueRef};
use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::spend::{self, Exposure};
use super::{
    AccessError, AccountKind, Actor, ApiKey, DisplayName, IssuedKey, KeyId, MemberSpend, Role,
    Scope, SpendReport, SpendState, UserId, key,
};
use crate::catalog::Usage;
use crate::ledger::{Correction, Credit, Hold, Ledger, LedgerError, Store};
use crate::money::Amount;
use crate::receipt::{
    AccountId, Balance, EventKey, PendingReason, Receipt, ReleaseReason, RequestKey,
};

const SCHEMA: &str = include_str!("schema.sql");
const SCHEMA_VERSION: i64 = 1;

pub struct Accounts {
    pub dir: PathBuf,
    pub wait: Duration,
    pub clock: fn() -> i64,
}

impl Accounts {
    /// Idempotent for an identical kind, owner and name; anything else is `Conflict`. Creates both files, the
    /// ledger first, so a create that crashed in between is retried safely. A ledger with entries but no access
    /// file is `Conflict` for every owner: nobody may claim its funds or requests by creating the account again.
    pub fn create(
        &self,
        account: &AccountId,
        kind: AccountKind,
        owner: &UserId,
        name: &DisplayName,
    ) -> Result<Account, AccessError> {
        let mut conn = self.connect(account, OpenFlags::default())?;
        let tx = lock(&mut conn)?;
        match user_version(&tx)? {
            0 => {
                if self.find_ledger(account)?.is_some_and(|l| l.entries > 0) {
                    return Err(AccessError::Conflict);
                }
                drop(self.store().open(account)?);
                tx.execute_batch(SCHEMA)?;
                tx.execute(
                    "INSERT INTO account (id, account, kind, name) VALUES (1, ?1, ?2, ?3)",
                    params![account.as_str(), kind, name.as_str()],
                )?;
                tx.execute(
                    "INSERT INTO member (user, role, active, generation) VALUES (?1, 'owner', 1, 0)",
                    [owner.as_str()],
                )?;
                journal(
                    &tx,
                    (self.clock)(),
                    Who::User(owner),
                    "create",
                    account.as_str(),
                )?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            SCHEMA_VERSION => {
                same_account(&tx, account)?;
                let (stored_kind, stored_name): (AccountKind, String) =
                    tx.query_row("SELECT kind, name FROM account", [], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?;
                let owns = active_member(&tx, owner)?.is_some_and(|m| m.role == Role::Owner);
                if stored_kind != kind || stored_name != name.as_str() || !owns {
                    return Err(AccessError::Conflict);
                }
            }
            _ => return Err(AccessError::SchemaTooNew),
        }
        tx.commit()?;
        self.attach(conn, account)
    }

    /// Never creates a file: a missing access file or ledger is `NotFound`. Reconciles both files first.
    pub fn open(&self, account: &AccountId) -> Result<Account, AccessError> {
        let flags = OpenFlags::default().difference(OpenFlags::SQLITE_OPEN_CREATE);
        let mut conn = match self.connect(account, flags) {
            Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == ErrorCode::CannotOpen => {
                return Err(AccessError::NotFound);
            }
            conn => conn?,
        };
        let tx = lock(&mut conn)?;
        match user_version(&tx)? {
            0 => return Err(AccessError::NotFound),
            SCHEMA_VERSION => same_account(&tx, account)?,
            _ => return Err(AccessError::SchemaTooNew),
        }
        tx.commit()?;
        self.attach(conn, account)
    }

    fn connect(&self, account: &AccountId, flags: OpenFlags) -> rusqlite::Result<Connection> {
        let path = self.dir.join(format!("{account}.access.sqlite"));
        let conn = Connection::open_with_flags(path, flags)?;
        conn.busy_timeout(self.wait)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Ok(conn)
    }

    fn attach(&self, conn: Connection, account: &AccountId) -> Result<Account, AccessError> {
        conn.pragma_update(None, "synchronous", "FULL")?;
        let found = self.find_ledger(account)?.ok_or(AccessError::NotFound)?;
        let mut account = Account {
            ledger: self.store().open(account)?,
            conn,
            id: account.clone(),
            clock: self.clock,
        };
        account.reconcile(found.requests)?;
        Ok(account)
    }

    fn store(&self) -> Store {
        Store {
            dir: self.dir.clone(),
            wait: self.wait,
            clock: self.clock,
        }
    }

    /// Reads the ledger before `Store::open` takes it for good; that call would also create a missing file.
    /// `None`: no ledger, or one never initialized. Reads M1's `entry` table with `Ledger::receipts`' predicate.
    fn find_ledger(&self, account: &AccountId) -> Result<Option<FoundLedger>, AccessError> {
        let path = self.dir.join(format!("{account}.sqlite"));
        let flags = OpenFlags::default().difference(OpenFlags::SQLITE_OPEN_CREATE);
        let mut conn = match Connection::open_with_flags(path, flags) {
            Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == ErrorCode::CannotOpen => {
                return Ok(None);
            }
            conn => conn?,
        };
        conn.busy_timeout(self.wait)?;
        let (version, entries, requests) = match read_ledger(&mut conn) {
            Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == ErrorCode::DatabaseBusy => {
                return Err(AccessError::Busy);
            }
            read => read?,
        };
        match version {
            0 => Ok(None),
            LEDGER_VERSION => Ok(Some(FoundLedger {
                entries,
                requests: requests
                    .into_iter()
                    .map(|r| RequestKey::parse(r).map_err(conversion))
                    .collect::<Result<_, _>>()?,
            })),
            _ => Err(AccessError::SchemaTooNew),
        }
    }
}

/// The M1 ledger schema `find_ledger` reads; a newer ledger fails closed as `SchemaTooNew`.
const LEDGER_VERSION: i64 = 1;

struct FoundLedger {
    entries: i64,
    /// Every request the ledger ever held or denied, oldest first.
    requests: Vec<RequestKey>,
}

/// (user_version, entries, request keys) in one read transaction; only the version for any other schema.
fn read_ledger(conn: &mut Connection) -> rusqlite::Result<(i64, i64, Vec<String>)> {
    let tx = conn.transaction()?;
    let version = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version != LEDGER_VERSION {
        return Ok((version, 0, Vec::new()));
    }
    let entries = tx.query_row("SELECT COUNT(*) FROM entry", [], |r| r.get(0))?;
    let requests = tx
        .prepare("SELECT event_key FROM entry WHERE kind IN ('hold', 'deny') ORDER BY seq")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    Ok((version, entries, requests))
}

fn conversion(e: impl std::error::Error + Send + Sync + 'static) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(e))
}

/// The single writer of one account's access file and ledger, both locked for its whole life.
pub struct Account {
    ledger: Ledger,
    conn: Connection,
    id: AccountId,
    clock: fn() -> i64,
}

impl Account {
    pub fn id(&self) -> &AccountId {
        &self.id
    }

    /// Owner only. On an active member it changes the role.
    pub fn add_member(
        &mut self,
        by: &UserId,
        user: &UserId,
        role: Role,
    ) -> Result<(), AccessError> {
        let tx = begin(&mut self.conn)?;
        owner(&tx, by)?;
        let kind: AccountKind = tx.query_row("SELECT kind FROM account", [], |r| r.get(0))?;
        if kind == AccountKind::Personal {
            return Err(AccessError::Forbidden);
        }
        match active_member(&tx, user)? {
            Some(current) if current.role == role => return Ok(()),
            Some(current) if current.role == Role::Owner => keep_an_owner(&tx, user)?,
            _ => {}
        }
        tx.execute(
            "INSERT INTO member (user, role, active, generation) VALUES (?1, ?2, 1, 0)
             ON CONFLICT (user) DO UPDATE SET role = excluded.role, active = 1",
            params![user.as_str(), role],
        )?;
        journal(
            &tx,
            (self.clock)(),
            Who::User(by),
            "add_member",
            user.as_str(),
        )?;
        Ok(tx.commit()?)
    }

    /// An owner removes anyone; a member may remove itself. Every key of the removed user dies.
    pub fn remove_member(&mut self, by: &UserId, user: &UserId) -> Result<(), AccessError> {
        let tx = begin(&mut self.conn)?;
        if member(&tx, by)?.role != Role::Owner && by != user {
            return Err(AccessError::Forbidden);
        }
        let Some(target) = active_member(&tx, user)? else {
            return Ok(());
        };
        if target.role == Role::Owner {
            keep_an_owner(&tx, user)?;
        }
        tx.execute(
            "UPDATE member SET active = 0, generation = generation + 1 WHERE user = ?1",
            [user.as_str()],
        )?;
        journal(
            &tx,
            (self.clock)(),
            Who::User(by),
            "remove_member",
            user.as_str(),
        )?;
        Ok(tx.commit()?)
    }

    pub fn set_member_cap(
        &mut self,
        by: &UserId,
        user: &UserId,
        cap: Option<Amount>,
    ) -> Result<(), AccessError> {
        let tx = begin(&mut self.conn)?;
        owner(&tx, by)?;
        member(&tx, user)?;
        tx.execute(
            "UPDATE member SET cap = ?2 WHERE user = ?1",
            params![user.as_str(), cap.map(Pico)],
        )?;
        journal(
            &tx,
            (self.clock)(),
            Who::User(by),
            "set_member_cap",
            user.as_str(),
        )?;
        Ok(tx.commit()?)
    }

    pub fn set_account_cap(&mut self, by: &UserId, cap: Option<Amount>) -> Result<(), AccessError> {
        let tx = begin(&mut self.conn)?;
        owner(&tx, by)?;
        tx.execute("UPDATE account SET cap = ?1", [cap.map(Pico)])?;
        journal(
            &tx,
            (self.clock)(),
            Who::User(by),
            "set_account_cap",
            self.id.as_str(),
        )?;
        Ok(tx.commit()?)
    }

    /// Owner only.
    pub fn spend(&self, by: &UserId) -> Result<SpendReport, AccessError> {
        owner(&self.conn, by)?;
        let period = spend::period((self.clock)());
        let mut stmt = self.conn.prepare(
            "SELECT m.user, m.role, m.active, m.cap, COALESCE(SUM(s.exposure), 0)
             FROM member m LEFT JOIN spend s ON s.user = m.user AND s.period = ?1
             GROUP BY m.user HAVING m.active = 1 OR COUNT(s.request) > 0
             ORDER BY m.user",
        )?;
        let members = stmt
            .query_map([&period], |r| {
                Ok(MemberSpend {
                    user: r.get(0)?,
                    role: r.get(1)?,
                    active: r.get(2)?,
                    cap: r.get::<_, Option<Pico>>(3)?.map(|p| p.0),
                    spent: r.get::<_, Pico>(4)?.0,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(SpendReport {
            account_cap: account_cap(&self.conn)?,
            account_spent: account_spent(&self.conn, &period)?,
            period,
            members,
        })
    }

    /// Any active member, for its own use.
    pub fn issue_key(&mut self, by: &UserId, scope: Scope) -> Result<IssuedKey, AccessError> {
        let tx = begin(&mut self.conn)?;
        let holder = member(&tx, by)?;
        let (issued, secret_sha256) = key::issue(&self.id, scope);
        let seq = journal(
            &tx,
            (self.clock)(),
            Who::User(by),
            "issue_key",
            issued.id.as_str(),
        )?;
        insert_key(&tx, &holder, &issued, &secret_sha256, seq)?;
        tx.commit()?;
        Ok(issued)
    }

    /// Replaces one of the caller's live keys with a new one of the same scope; the old one dies at once.
    pub fn rotate_key(&mut self, by: &UserId, key: &KeyId) -> Result<IssuedKey, AccessError> {
        let tx = begin(&mut self.conn)?;
        let holder = member(&tx, by)?;
        let scope: Scope = tx
            .query_row(
                "SELECT scope FROM key
                 WHERE id = ?1 AND user = ?2 AND generation = ?3 AND revoked_seq IS NULL",
                params![key.as_str(), by.as_str(), holder.generation],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(AccessError::NotFound)?;
        let seq = journal(
            &tx,
            (self.clock)(),
            Who::User(by),
            "rotate_key",
            key.as_str(),
        )?;
        tx.execute(
            "UPDATE key SET revoked_seq = ?2 WHERE id = ?1",
            params![key.as_str(), seq],
        )?;
        let (issued, secret_sha256) = key::issue(&self.id, scope);
        insert_key(&tx, &holder, &issued, &secret_sha256, seq)?;
        tx.commit()?;
        Ok(issued)
    }

    /// Idempotent. A member revokes its own keys; an owner may revoke anyone's.
    pub fn revoke_key(&mut self, by: &UserId, key: &KeyId) -> Result<(), AccessError> {
        let tx = begin(&mut self.conn)?;
        let actor = member(&tx, by)?;
        let (holder, revoked): (UserId, Option<i64>) = tx
            .query_row(
                "SELECT user, revoked_seq FROM key WHERE id = ?1",
                [key.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or(AccessError::NotFound)?;
        if holder != *by && actor.role != Role::Owner {
            return Err(AccessError::NotFound);
        }
        if revoked.is_some() {
            return Ok(());
        }
        let seq = journal(
            &tx,
            (self.clock)(),
            Who::User(by),
            "revoke_key",
            key.as_str(),
        )?;
        tx.execute(
            "UPDATE key SET revoked_seq = ?2 WHERE id = ?1",
            params![key.as_str(), seq],
        )?;
        Ok(tx.commit()?)
    }

    /// For a user the web server has just re-authenticated: every key issued before now dies.
    pub fn recover(&mut self, user: &UserId) -> Result<(), AccessError> {
        let tx = begin(&mut self.conn)?;
        member(&tx, user)?;
        tx.execute(
            "UPDATE member SET generation = generation + 1 WHERE user = ?1",
            [user.as_str()],
        )?;
        journal(
            &tx,
            (self.clock)(),
            Who::User(user),
            "recover",
            user.as_str(),
        )?;
        Ok(tx.commit()?)
    }

    /// Authorizes the key, reserves against the caps, then holds in the ledger.
    pub fn hold(
        &mut self,
        key: &ApiKey,
        request: &RequestKey,
        hold: &Hold,
    ) -> Result<Receipt, AccessError> {
        self.reserve(key, request, hold)?;
        let held = self.ledger.hold(request, hold);
        self.sync(request)?;
        Ok(held?)
    }

    pub fn balance(&self, actor: Actor<'_>) -> Result<Balance, AccessError> {
        self.actor(actor)?;
        Ok(self.ledger.balance()?)
    }

    /// An owner reads any request; a member only its own, never a system-owned one; anything else is `NotFound`.
    pub fn receipts(
        &self,
        actor: Actor<'_>,
        request: &RequestKey,
    ) -> Result<Vec<Receipt>, AccessError> {
        let reader = self.actor(actor)?;
        if reader.role != Role::Owner {
            let holder: Option<UserId> = self
                .conn
                .query_row(
                    "SELECT user FROM spend WHERE request = ?1",
                    [request.as_str()],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            if holder.as_ref() != Some(&reader.user) {
                return Err(AccessError::NotFound);
            }
        }
        Ok(self.ledger.receipts(request)?)
    }

    /// System path for a verified payment event. Never reachable from a user or key.
    pub fn credit(&mut self, event: &EventKey, credit: &Credit) -> Result<Balance, AccessError> {
        Ok(self.ledger.credit(event, credit)?)
    }

    /// System path for a supplier outcome. Settles a hold even after its key was revoked.
    pub fn settle(
        &mut self,
        request: &RequestKey,
        event: &EventKey,
        usage: &Usage,
    ) -> Result<Receipt, AccessError> {
        self.resolve(request, |ledger| ledger.settle(request, event, usage))
    }

    pub fn release(
        &mut self,
        request: &RequestKey,
        event: &EventKey,
        reason: ReleaseReason,
    ) -> Result<Receipt, AccessError> {
        self.resolve(request, |ledger| ledger.release(request, event, reason))
    }

    pub fn mark_pending(
        &mut self,
        request: &RequestKey,
        event: &EventKey,
        reason: PendingReason,
    ) -> Result<Receipt, AccessError> {
        self.resolve(request, |ledger| {
            ledger.mark_pending(request, event, reason)
        })
    }

    pub fn correct(
        &mut self,
        request: &RequestKey,
        event: &EventKey,
        correction: &Correction,
    ) -> Result<Receipt, AccessError> {
        self.reopen(request)?;
        self.resolve(request, |ledger| ledger.correct(request, event, correction))
    }

    fn actor(&self, actor: Actor<'_>) -> Result<Member, AccessError> {
        match actor {
            Actor::User(user) => member(&self.conn, user),
            Actor::Key(key) => Ok(authenticate(&self.conn, &self.id, key)?.0),
        }
    }

    fn reserve(
        &mut self,
        key: &ApiKey,
        request: &RequestKey,
        hold: &Hold,
    ) -> Result<(), AccessError> {
        let tx = begin(&mut self.conn)?;
        let (holder, scope) = authenticate(&tx, &self.id, key)?;
        if !scope.allows(&hold.item) {
            return Err(AccessError::Forbidden);
        }
        let fingerprint = fingerprint(json!({
            "user": holder.user,
            "price_version": hold.price_version,
            "item": hold.item,
            "max": hold.max,
        }));
        let existing: Option<String> = tx
            .query_row(
                "SELECT fingerprint FROM spend WHERE request = ?1",
                [request.as_str()],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(existing) = existing {
            return if existing == fingerprint {
                Ok(())
            } else {
                Err(AccessError::Conflict)
            };
        }
        if !self.ledger.receipts(request)?.is_empty() {
            return Err(AccessError::Conflict);
        }
        let now = (self.clock)();
        let period = spend::period(now);
        let spent: Pico = tx.query_row(
            "SELECT COALESCE(SUM(exposure), 0) FROM spend WHERE period = ?1 AND user = ?2",
            params![period, holder.user.as_str()],
            |r| r.get(0),
        )?;
        if let Some(cap) = holder.cap
            && spent.0.checked_add(hold.max)? > cap
        {
            return Err(AccessError::MemberCapReached {
                cap,
                spent: spent.0,
                required: hold.max,
            });
        }
        if let Some(cap) = account_cap(&tx)?
            && account_spent(&tx, &period)?.checked_add(hold.max)? > cap
        {
            return Err(AccessError::AccountCapReached);
        }
        let seq = journal(&tx, now, Who::Key(key.id()), "reserve", request.as_str())?;
        tx.execute(
            "INSERT INTO spend (request, user, key, period, fingerprint, exposure, state, seq)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                request.as_str(),
                holder.user.as_str(),
                key.id().as_str(),
                period,
                fingerprint,
                Pico(hold.max),
                SpendState::Reserved,
                seq,
            ],
        )?;
        Ok(tx.commit()?)
    }

    fn resolve(
        &mut self,
        request: &RequestKey,
        op: impl FnOnce(&mut Ledger) -> Result<Receipt, LedgerError>,
    ) -> Result<Receipt, AccessError> {
        if spend_row(&self.conn, request)?.is_none() {
            return Err(LedgerError::UnknownRequest.into());
        }
        let outcome = op(&mut self.ledger);
        self.sync(request)?;
        Ok(outcome?)
    }

    fn reopen(&mut self, request: &RequestKey) -> Result<(), AccessError> {
        let tx = begin(&mut self.conn)?;
        if let Some((SpendState::Closed, _)) = spend_row(&tx, request)? {
            let seq = journal(&tx, (self.clock)(), Who::System, "reopen", request.as_str())?;
            tx.execute(
                "UPDATE spend SET state = ?2, seq = ?3 WHERE request = ?1",
                params![request.as_str(), SpendState::Open, seq],
            )?;
            tx.commit()?;
        }
        Ok(())
    }

    fn sync(&mut self, request: &RequestKey) -> Result<(), AccessError> {
        let next = spend::exposure(&self.ledger.receipts(request)?)?.map(|e| match e {
            Exposure::Open(amount) => (SpendState::Open, amount),
            Exposure::Closed(amount) => (SpendState::Closed, amount),
        });
        let tx = begin(&mut self.conn)?;
        let current = spend_row(&tx, request)?;
        let Some((state, _)) = current else {
            return Ok(());
        };
        if next == current || (next.is_none() && state != SpendState::Reserved) {
            return Ok(());
        }
        let seq = journal(&tx, (self.clock)(), Who::System, "sync", request.as_str())?;
        match next {
            Some((state, exposure)) => tx.execute(
                "UPDATE spend SET state = ?2, exposure = ?3, seq = ?4 WHERE request = ?1",
                params![request.as_str(), state, Pico(exposure), seq],
            )?,
            None => tx.execute("DELETE FROM spend WHERE request = ?1", [request.as_str()])?,
        };
        Ok(tx.commit()?)
    }

    /// Before any work: syncs every unsettled row with the ledger, then records each ledger request the access
    /// file never saw (a hold the previous release wrote, or one after an access restore point) as system-owned,
    /// so its exposure counts against the account cap, only the system resolves it and no member can claim it.
    /// Fails closed with `Unreconciled`, recording none of them, when the ledger lacks a recorded request or holds
    /// more than the open rows: only restoring both files from one point resolves that.
    fn reconcile(&mut self, ledger_requests: Vec<RequestKey>) -> Result<(), AccessError> {
        let unsettled: Vec<String> = self
            .conn
            .prepare("SELECT request FROM spend WHERE state != 'closed'")?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        for request in unsettled {
            self.sync(&RequestKey::parse(request).map_err(conversion)?)?;
        }
        let tx = begin(&mut self.conn)?;
        let mut recorded: HashSet<String> = tx
            .prepare("SELECT request FROM spend")?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        for request in &ledger_requests {
            if recorded.remove(request.as_str()) {
                continue;
            }
            let receipts = self.ledger.receipts(request)?;
            let (state, exposure) = match spend::exposure(&receipts)? {
                Some(Exposure::Open(amount)) => (SpendState::Open, amount),
                Some(Exposure::Closed(amount)) => (SpendState::Closed, amount),
                None => return Err(LedgerError::Invariant.into()),
            };
            let seq = journal(&tx, (self.clock)(), Who::System, "adopt", request.as_str())?;
            tx.execute(
                "INSERT INTO spend (request, period, fingerprint, exposure, state, seq)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    request.as_str(),
                    spend::period(receipts[0].recorded_at_ms.get()),
                    ADOPTED,
                    Pico(exposure),
                    state,
                    seq,
                ],
            )?;
        }
        let open: Pico = tx.query_row(
            "SELECT COALESCE(SUM(exposure), 0) FROM spend WHERE state = 'open'",
            [],
            |r| r.get(0),
        )?;
        if !recorded.is_empty() || open.0 != self.ledger.balance()?.held {
            return Err(AccessError::Unreconciled);
        }
        Ok(tx.commit()?)
    }
}

/// The fingerprint of a system-owned request: no member's request payload hashes to it, so every claim conflicts.
const ADOPTED: &str = "adopted from the ledger";

struct Member {
    user: UserId,
    role: Role,
    generation: i64,
    cap: Option<Amount>,
}

enum Who<'a> {
    User(&'a UserId),
    Key(&'a KeyId),
    System,
}

impl fmt::Display for Who<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Who::User(user) => write!(f, "user:{user}"),
            Who::Key(key) => write!(f, "key:{key}"),
            Who::System => f.write_str("system"),
        }
    }
}

struct Pico(Amount);

impl ToSql for Pico {
    fn to_sql(&self, a: Assign) -> rusqlite::Result<()> {
        (self.0.pico() as i64).to_sql(a)
    }
}

impl FromSql for Pico {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Pico> {
        let pico = value.as_i64()?;
        u64::try_from(pico)
            .ok()
            .and_then(|p| Amount::from_pico(p).ok())
            .map(Pico)
            .ok_or(FromSqlError::OutOfRange(pico))
    }
}

fn authenticate(
    conn: &Connection,
    account: &AccountId,
    key: &ApiKey,
) -> Result<(Member, Scope), AccessError> {
    if key.account() != account {
        return Err(AccessError::Unauthenticated);
    }
    let row = conn
        .query_row(
            "SELECT user, generation, scope, secret_sha256, revoked_seq FROM key WHERE id = ?1",
            [key.id().as_str()],
            |r| {
                Ok(KeyRow {
                    user: r.get(0)?,
                    generation: r.get(1)?,
                    scope: r.get(2)?,
                    secret_sha256: r.get(3)?,
                    revoked_seq: r.get(4)?,
                })
            },
        )
        .optional()?
        .ok_or(AccessError::Unauthenticated)?;
    let holder = active_member(conn, &row.user)?.ok_or(AccessError::Unauthenticated)?;
    let valid = key.matches(&row.secret_sha256)
        && row.revoked_seq.is_none()
        && row.generation == holder.generation;
    if valid {
        Ok((holder, row.scope))
    } else {
        Err(AccessError::Unauthenticated)
    }
}

struct KeyRow {
    user: UserId,
    generation: i64,
    scope: Scope,
    secret_sha256: Vec<u8>,
    revoked_seq: Option<i64>,
}

fn active_member(conn: &Connection, user: &UserId) -> rusqlite::Result<Option<Member>> {
    conn.query_row(
        "SELECT role, generation, cap FROM member WHERE user = ?1 AND active = 1",
        [user.as_str()],
        |r| {
            Ok(Member {
                user: user.clone(),
                role: r.get(0)?,
                generation: r.get(1)?,
                cap: r.get::<_, Option<Pico>>(2)?.map(|p| p.0),
            })
        },
    )
    .optional()
}

fn member(conn: &Connection, user: &UserId) -> Result<Member, AccessError> {
    active_member(conn, user)?.ok_or(AccessError::NotFound)
}

fn owner(conn: &Connection, user: &UserId) -> Result<Member, AccessError> {
    let found = member(conn, user)?;
    match found.role {
        Role::Owner => Ok(found),
        Role::Member => Err(AccessError::Forbidden),
    }
}

fn keep_an_owner(conn: &Connection, leaving: &UserId) -> Result<(), AccessError> {
    let others: i64 = conn.query_row(
        "SELECT COUNT(*) FROM member WHERE role = 'owner' AND active = 1 AND user != ?1",
        [leaving.as_str()],
        |r| r.get(0),
    )?;
    if others == 0 {
        Err(AccessError::LastOwner)
    } else {
        Ok(())
    }
}

fn account_cap(conn: &Connection) -> rusqlite::Result<Option<Amount>> {
    conn.query_row("SELECT cap FROM account", [], |r| {
        Ok(r.get::<_, Option<Pico>>(0)?.map(|p| p.0))
    })
}

fn account_spent(conn: &Connection, period: &str) -> rusqlite::Result<Amount> {
    conn.query_row(
        "SELECT COALESCE(SUM(exposure), 0) FROM spend WHERE period = ?1",
        [period],
        |r| Ok(r.get::<_, Pico>(0)?.0),
    )
}

fn spend_row(
    conn: &Connection,
    request: &RequestKey,
) -> rusqlite::Result<Option<(SpendState, Amount)>> {
    conn.query_row(
        "SELECT state, exposure FROM spend WHERE request = ?1",
        [request.as_str()],
        |r| Ok((r.get(0)?, r.get::<_, Pico>(1)?.0)),
    )
    .optional()
}

fn insert_key(
    tx: &Transaction<'_>,
    holder: &Member,
    issued: &IssuedKey,
    secret_sha256: &[u8; 32],
    seq: i64,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO key (id, user, generation, scope, secret_sha256, issued_seq)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            issued.id.as_str(),
            holder.user.as_str(),
            holder.generation,
            issued.scope,
            secret_sha256,
            seq,
        ],
    )?;
    Ok(())
}

fn journal(
    tx: &Transaction<'_>,
    at_ms: i64,
    who: Who<'_>,
    action: &str,
    subject: &str,
) -> rusqlite::Result<i64> {
    tx.execute(
        "INSERT INTO journal (at_ms, actor, action, subject) VALUES (?1, ?2, ?3, ?4)",
        params![at_ms, who.to_string(), action, subject],
    )?;
    Ok(tx.last_insert_rowid())
}

fn begin(conn: &mut Connection) -> rusqlite::Result<Transaction<'_>> {
    conn.transaction_with_behavior(TransactionBehavior::Immediate)
}

fn lock(conn: &mut Connection) -> Result<Transaction<'_>, AccessError> {
    let tx = match conn.transaction_with_behavior(TransactionBehavior::Exclusive) {
        Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == ErrorCode::DatabaseBusy => {
            return Err(AccessError::Busy);
        }
        tx => tx?,
    };
    tx.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
    Ok(tx)
}

fn user_version(tx: &Transaction<'_>) -> rusqlite::Result<i64> {
    tx.pragma_query_value(None, "user_version", |r| r.get(0))
}

fn same_account(tx: &Transaction<'_>, account: &AccountId) -> Result<(), AccessError> {
    let stored: String = tx.query_row("SELECT account FROM account", [], |r| r.get(0))?;
    if stored == account.as_str() {
        Ok(())
    } else {
        Err(AccessError::WrongAccount)
    }
}

fn fingerprint(payload: serde_json::Value) -> String {
    key::hex(&Sha256::digest(
        serde_json::to_vec(&payload).expect("a JSON value always serializes"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{Item, PRICE_VERSION};
    use crate::ledger::Source;

    /// Only a ledger writer that ignores the access file could add this between `find_ledger` and the lock, so the
    /// test writes through the account's own ledger handle.
    #[test]
    fn a_request_the_ledger_already_holds_is_nobodys_to_claim() {
        let dir = tempfile::tempdir().unwrap();
        let accounts = Accounts {
            dir: dir.path().to_path_buf(),
            wait: Duration::from_secs(5),
            clock: || 1_797_573_600_000,
        };
        let (own, mia) = (UserId::parse("own").unwrap(), UserId::parse("mia").unwrap());
        let mut a = accounts
            .create(
                &AccountId::parse("team-guard").unwrap(),
                AccountKind::Team,
                &own,
                &DisplayName::parse("Guard").unwrap(),
            )
            .unwrap();
        a.add_member(&own, &mia, Role::Member).unwrap();
        let credit = Credit {
            source: Source::Monthly,
            amount: Amount::parse("1.000000000000").unwrap(),
        };
        a.credit(&EventKey::parse("grant").unwrap(), &credit)
            .unwrap();
        let key = a.issue_key(&mia, Scope::All).unwrap().token.key();
        let hold = Hold {
            price_version: PRICE_VERSION.into(),
            item: Item::Model {
                model: "deepseek-v4.1-flash-1214".into(),
            },
            max: Amount::parse("0.010000000000").unwrap(),
        };
        let request = RequestKey::parse("slipped").unwrap();
        let slipped = a.ledger.hold(&request, &hold).unwrap();

        assert!(matches!(
            a.hold(&key, &request, &hold),
            Err(AccessError::Conflict)
        ));
        assert!(matches!(
            a.receipts(Actor::Key(&key), &request),
            Err(AccessError::NotFound)
        ));
        assert_eq!(a.receipts(Actor::User(&own), &request).unwrap(), [slipped]);
    }
}
