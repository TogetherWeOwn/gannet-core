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
    Scope, SpendReport, SpendState, UserId, key, policy,
};
use crate::catalog::Usage;
use crate::ledger::{Correction, Credit, Hold, Ledger, LedgerError, Store};
use crate::money::Amount;
use crate::receipt::{
    AccountId, Balance, EventKey, PendingReason, Receipt, ReleaseReason, RequestKey,
};

// Only the native writer attaches a separate ledger. The Worker shares the
// identity and owner-control definitions, but has its own spend table.
const PAIRED_SCHEMA: &str = concat!(
    include_str!("schema.sql"),
    include_str!("spend.sql"),
    include_str!("checkpoint.sql"),
);
const PAIRED_VERSION: i64 = 2;
const SCHEMA_VERSION: i64 = 3;
const V3_UP: &str = include_str!("v2.sql"); // Also used by the single-file Worker.
const V3_DOWN: &str = include_str!("v3_down.sql");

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
        let writer = self.writer(self.connect(account, OpenFlags::default())?, account);
        let tx = lock(&writer.ledger.conn)?;
        match user_version(&tx)? {
            0 => {
                drop(self.store().open(account)?);
                self.bind(&tx, account, true)?;
                tx.execute_batch(PAIRED_SCHEMA)?;
                tx.execute_batch(V3_UP)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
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
            }
            version => {
                self.prepare(&tx, &writer, version)?;
                let (stored_kind, stored_name): (AccountKind, String) =
                    tx.query_row("SELECT kind, name FROM account", [], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?;
                let owns = active_member(&tx, owner)?.is_some_and(|m| m.role == Role::Owner);
                if stored_kind != kind || stored_name != name.as_str() || !owns {
                    return Err(AccessError::Conflict);
                }
            }
        }
        tx.commit()?;
        Ok(writer)
    }

    /// Opens both files without creating either. A failed reconciliation leaves the format unchanged.
    pub fn open(&self, account: &AccountId) -> Result<Account, AccessError> {
        let writer = self.writer(self.existing(account)?, account);
        let tx = lock(&writer.ledger.conn)?;
        self.prepare(&tx, &writer, user_version(&tx)?)?;
        tx.commit()?;
        Ok(writer)
    }

    fn prepare(
        &self,
        tx: &Transaction<'_>,
        writer: &Account,
        version: i64,
    ) -> Result<(), AccessError> {
        self.verify_pair(tx, writer, version)?;
        if version == PAIRED_VERSION {
            tx.execute_batch(V3_UP)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            journal(
                tx,
                (self.clock)(),
                Who::System,
                "upgrade_v3",
                writer.id.as_str(),
            )?;
        }
        Ok(())
    }

    /// Return to the paired writer only if v2 can express every stored control and job.
    pub fn downgrade(&self, account: &AccountId) -> Result<(), AccessError> {
        let writer = self.writer(self.existing(account)?, account);
        let tx = lock(&writer.ledger.conn)?;
        let version = user_version(&tx)?;
        self.verify_pair(&tx, &writer, version)?;
        if version == SCHEMA_VERSION {
            let lossy: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM member WHERE jobs IS NOT NULL OR burst != 0)
                     OR EXISTS(SELECT 1 FROM spend WHERE ended != 0)",
                [],
                |r| r.get(0),
            )?;
            if lossy {
                return Err(AccessError::UnsafeDowngrade);
            }
            tx.execute_batch(V3_DOWN)?;
            tx.pragma_update(None, "user_version", PAIRED_VERSION)?;
            journal(
                &tx,
                (self.clock)(),
                Who::System,
                "downgrade_v2",
                account.as_str(),
            )?;
        }
        Ok(tx.commit()?)
    }

    fn existing(&self, account: &AccountId) -> Result<Connection, AccessError> {
        let flags = OpenFlags::default().difference(OpenFlags::SQLITE_OPEN_CREATE);
        match self.connect(account, flags) {
            Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == ErrorCode::CannotOpen => {
                Err(AccessError::NotFound)
            }
            conn => Ok(conn?),
        }
    }

    fn connect(&self, account: &AccountId, flags: OpenFlags) -> rusqlite::Result<Connection> {
        let path = self.dir.join(format!("{account}.access.sqlite"));
        let conn = Connection::open_with_flags(path, flags)?;
        conn.busy_timeout(self.wait)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Ok(conn)
    }

    // One SQLite super-journal commits the access edit and both copies of its
    // checkpoint. A ledger-only writer never advances this checkpoint.
    fn bind(
        &self,
        tx: &Transaction<'_>,
        account: &AccountId,
        fresh: bool,
    ) -> Result<(), AccessError> {
        self.require_ledger(account)?;
        let path = self.dir.join(format!("{account}.sqlite"));
        tx.execute(
            "ATTACH DATABASE ?1 AS funds",
            [path.to_str().ok_or(AccessError::NotFound)?],
        )?;
        for database in ["main", "funds"] {
            let mode: String =
                tx.pragma_query_value(Some(database), "journal_mode", |r| r.get(0))?;
            let sync: i64 = tx.pragma_query_value(Some(database), "synchronous", |r| r.get(0))?;
            if mode != "delete" || sync < 2 {
                return Err(AccessError::Unreconciled);
            }
        }
        let stored: String = tx.query_row("SELECT account FROM funds.account", [], |r| r.get(0))?;
        if stored != account.as_str() {
            return Err(AccessError::WrongAccount);
        }
        let paired: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM funds.sqlite_schema WHERE type='table' AND name='access_checkpoint')",
            [],
            |r| r.get(0),
        )?;
        if fresh {
            let funded: bool =
                tx.query_row("SELECT EXISTS(SELECT 1 FROM funds.entry)", [], |r| r.get(0))?;
            if paired || funded {
                return Err(AccessError::Conflict);
            }
            tx.execute_batch(
                "CREATE TABLE funds.access_checkpoint(
                    id INTEGER PRIMARY KEY CHECK(id=1), stamp BLOB NOT NULL
                 ) STRICT;
                 INSERT INTO funds.access_checkpoint VALUES(1,zeroblob(32));",
            )?;
        } else {
            let marked: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name='checkpoint')",
                [],
                |r| r.get(0),
            )?;
            if !paired || !marked {
                return Err(AccessError::Unreconciled);
            }
            let matches: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.checkpoint
                 JOIN funds.access_checkpoint USING(id,stamp)
                 WHERE id=1 AND typeof(stamp)='blob' AND length(stamp)=32 AND stamp!=zeroblob(32))",
                [],
                |r| r.get(0),
            )?;
            if !matches {
                return Err(AccessError::Unreconciled);
            }
        }
        Ok(())
    }

    fn writer(&self, conn: Connection, account: &AccountId) -> Account {
        Account {
            ledger: self.store().writer(conn, account),
            id: account.clone(),
            clock: self.clock,
        }
    }

    // An unpaired preview also called itself v2. Never infer a pair from a
    // version number, add missing markers, or migrate a mixed layout.
    fn verify_pair(
        &self,
        tx: &Transaction<'_>,
        writer: &Account,
        version: i64,
    ) -> Result<(), AccessError> {
        let (member, spend) = match version {
            0 => return Err(AccessError::NotFound),
            1 => return Err(AccessError::Unreconciled),
            PAIRED_VERSION => (
                "user,role,active,generation,cap",
                "request,user,key,period,fingerprint,exposure,state,ledger_seq,seq",
            ),
            SCHEMA_VERSION => (
                "user,role,active,generation,cap,jobs,burst",
                "request,user,key,period,fingerprint,exposure,state,ledger_seq,seq,ended",
            ),
            _ => return Err(AccessError::SchemaTooNew),
        };
        same_account(tx, &writer.id)?;
        self.bind(tx, &writer.id, false)?;
        for (table, expected) in [("member", member), ("spend", spend)] {
            let columns: String = tx.query_row(
                "SELECT coalesce(group_concat(name, ',' ORDER BY cid), '') FROM pragma_table_xinfo(?1, 'main')",
                [table], |r| r.get(0),
            )?;
            if columns != expected {
                return Err(AccessError::Unreconciled);
            }
        }
        let requests = tx
            .prepare(
                "SELECT event_key FROM funds.entry WHERE kind IN ('hold', 'deny') ORDER BY seq",
            )?
            .query_map([], |r| r.get::<_, String>(0))?
            .map(|r| RequestKey::parse(r?).map_err(conversion))
            .collect::<Result<Vec<_>, _>>()?;
        writer.reconcile(tx, requests)?;
        Ok(())
    }

    fn store(&self) -> Store {
        Store {
            dir: self.dir.clone(),
            wait: self.wait,
            clock: self.clock,
        }
    }

    /// Avoid creating a missing ledger on an existing account.
    fn require_ledger(&self, account: &AccountId) -> Result<(), AccessError> {
        let path = self.dir.join(format!("{account}.sqlite"));
        let flags = OpenFlags::default().difference(OpenFlags::SQLITE_OPEN_CREATE);
        let conn = match Connection::open_with_flags(path, flags) {
            Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == ErrorCode::CannotOpen => {
                return Err(AccessError::NotFound);
            }
            conn => conn?,
        };
        conn.busy_timeout(self.wait)?;
        let version = match conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0)) {
            Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == ErrorCode::DatabaseBusy => {
                return Err(AccessError::Busy);
            }
            read => read?,
        };
        match version {
            0 => Err(AccessError::NotFound),
            LEDGER_VERSION => Ok(()),
            _ => Err(AccessError::SchemaTooNew),
        }
    }
}

const LEDGER_VERSION: i64 = 1;

fn conversion(e: impl std::error::Error + Send + Sync + 'static) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(e))
}

/// The single writer of one account's access file and ledger, both locked for its whole life.
pub struct Account {
    ledger: Ledger,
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
        let tx = begin(&self.ledger.conn)?;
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

    /// An owner removes anyone; a member may remove itself. Every key of the removed user dies, and so does
    /// its burst grant.
    pub fn remove_member(&mut self, by: &UserId, user: &UserId) -> Result<(), AccessError> {
        let tx = begin(&self.ledger.conn)?;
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
            "UPDATE member SET active = 0, generation = generation + 1, burst = 0 WHERE user = ?1",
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
        let tx = begin(&self.ledger.conn)?;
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

    /// Owner only. Lowering it stops nothing that already runs: new jobs wait until fewer run.
    pub fn set_member_jobs(
        &mut self,
        by: &UserId,
        user: &UserId,
        jobs: Option<u32>,
    ) -> Result<(), AccessError> {
        let tx = begin(&self.ledger.conn)?;
        let setter = owner(&tx, by)?;
        member(&tx, user)?;
        tx.execute(
            "UPDATE member SET jobs = ?2 WHERE user = ?1",
            params![user.as_str(), jobs],
        )?;
        journal(
            &tx,
            (self.clock)(),
            Who::User(&setter.user),
            "set_member_jobs",
            user.as_str(),
        )?;
        Ok(tx.commit()?)
    }

    /// Owner only. Owners may always burst; the grant lets a member ask.
    pub fn set_member_burst(
        &mut self,
        by: &UserId,
        user: &UserId,
        granted: bool,
    ) -> Result<(), AccessError> {
        let tx = begin(&self.ledger.conn)?;
        let granter = owner(&tx, by)?;
        member(&tx, user)?;
        tx.execute(
            "UPDATE member SET burst = ?2 WHERE user = ?1",
            params![user.as_str(), granted],
        )?;
        journal(
            &tx,
            (self.clock)(),
            Who::User(&granter.user),
            "set_member_burst",
            user.as_str(),
        )?;
        Ok(tx.commit()?)
    }

    pub fn set_account_cap(&mut self, by: &UserId, cap: Option<Amount>) -> Result<(), AccessError> {
        let tx = begin(&self.ledger.conn)?;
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
        owner(&self.ledger.conn, by)?;
        let period = spend::period((self.clock)());
        let mut stmt = self.ledger.conn.prepare(
            "SELECT m.user, m.role, m.active, m.cap, COALESCE(SUM(s.exposure), 0), m.jobs, m.burst
             FROM member m LEFT JOIN spend s ON s.user = m.user AND s.period = ?1
             GROUP BY m.user HAVING m.active = 1 OR COUNT(s.request) > 0
             ORDER BY m.user",
        )?;
        let members = stmt
            .query_map([&period], |r| {
                let (user, role, active): (UserId, Role, bool) = (r.get(0)?, r.get(1)?, r.get(2)?);
                Ok(MemberSpend {
                    running: running(&self.ledger.conn, &user)?,
                    may_burst: active && policy::may_burst(role, r.get(6)?),
                    user,
                    role,
                    active,
                    cap: r.get::<_, Option<Pico>>(3)?.map(|p| p.0),
                    spent: r.get::<_, Pico>(4)?.0,
                    jobs: r.get(5)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(SpendReport {
            account_cap: account_cap(&self.ledger.conn)?,
            account_spent: account_spent(&self.ledger.conn, &period)?,
            period,
            members,
        })
    }

    /// Any active member, for its own use.
    pub fn issue_key(&mut self, by: &UserId, scope: Scope) -> Result<IssuedKey, AccessError> {
        let tx = begin(&self.ledger.conn)?;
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
        let tx = begin(&self.ledger.conn)?;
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
        let tx = begin(&self.ledger.conn)?;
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
        let tx = begin(&self.ledger.conn)?;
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

    /// Authenticates exactly as `hold` does; the account's burst allowance is checked by `policy::burst`.
    pub fn may_burst(&self, key: &ApiKey) -> Result<bool, AccessError> {
        let (holder, _) = authenticate(&self.ledger.conn, &self.id, key)?;
        Ok(policy::may_burst(holder.role, holder.burst))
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
                .ledger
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

    /// Billing only: the job keeps its slot until `confirm_end`, a settlement or a release.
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

    /// System path for proof that a job stopped: a supplier's stop confirmation or a finished stream.
    /// Frees the job slot and leaves money alone. An unknown stop never calls this. Idempotent: a closed or
    /// already ended request is left alone.
    pub fn confirm_end(&mut self, request: &RequestKey) -> Result<(), AccessError> {
        let tx = begin(&self.ledger.conn)?;
        let ended: bool = tx
            .query_row(
                "SELECT state = 'closed' OR ended = 1 FROM spend WHERE request = ?1",
                [request.as_str()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(LedgerError::UnknownRequest)?;
        if ended {
            return Ok(());
        }
        let seq = journal(
            &tx,
            (self.clock)(),
            Who::System,
            "confirm_end",
            request.as_str(),
        )?;
        tx.execute(
            "UPDATE spend SET ended = 1, seq = ?2 WHERE request = ?1",
            params![request.as_str(), seq],
        )?;
        Ok(tx.commit()?)
    }

    pub fn correct(
        &mut self,
        request: &RequestKey,
        event: &EventKey,
        correction: &Correction,
    ) -> Result<Receipt, AccessError> {
        self.resolve(request, |ledger| ledger.correct(request, event, correction))
    }

    fn actor(&self, actor: Actor<'_>) -> Result<Member, AccessError> {
        match actor {
            Actor::User(user) => member(&self.ledger.conn, user),
            Actor::Key(key) => Ok(authenticate(&self.ledger.conn, &self.id, key)?.0),
        }
    }

    fn reserve(
        &mut self,
        key: &ApiKey,
        request: &RequestKey,
        hold: &Hold,
    ) -> Result<(), AccessError> {
        let tx = begin(&self.ledger.conn)?;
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
        policy::job(holder.jobs, running(&tx, &holder.user)?)?;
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
        if spend_row(&self.ledger.conn, request)?.is_none() {
            return Err(LedgerError::UnknownRequest.into());
        }
        let outcome = op(&mut self.ledger);
        self.sync(request)?;
        Ok(outcome?)
    }

    fn sync(&mut self, request: &RequestKey) -> Result<(), AccessError> {
        let tx = begin(&self.ledger.conn)?;
        follow(&tx, &self.ledger, self.clock, request)?;
        Ok(tx.commit()?)
    }

    /// Before any work, in one transaction: follows every recorded row to its ledger receipts, closed and adopted
    /// ones included, so a correction the ledger alone recorded lowers the spend of the row's own month. Then
    /// records each ledger request the access file never saw (a hold the previous release wrote while
    /// the access file was offline) as system-owned, so its exposure counts against the account cap, only the system
    /// resolves it and no member can claim it. Fails closed with `Unreconciled`, changing nothing, when the ledger
    /// lacks a receipt a row reflects or holds more than the open rows: only restoring both files from one point
    /// resolves that.
    fn reconcile(
        &self,
        tx: &Transaction<'_>,
        ledger_requests: Vec<RequestKey>,
    ) -> Result<(), AccessError> {
        let recorded: Vec<String> = tx
            .prepare("SELECT request FROM spend ORDER BY request")?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        for request in &recorded {
            let request = RequestKey::parse(request.as_str()).map_err(conversion)?;
            follow(tx, &self.ledger, self.clock, &request)?;
        }
        let recorded: HashSet<String> = recorded.into_iter().collect();
        for request in ledger_requests
            .iter()
            .filter(|r| !recorded.contains(r.as_str()))
        {
            let receipts = self.ledger.receipts(request)?;
            let row = ledger_row(&receipts)?.ok_or(LedgerError::Invariant)?;
            let seq = journal(tx, (self.clock)(), Who::System, "adopt", request.as_str())?;
            tx.execute(
                "INSERT INTO spend (request, period, fingerprint, exposure, state, ledger_seq, seq)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    request.as_str(),
                    spend::period(receipts[0].recorded_at_ms.get()),
                    ADOPTED,
                    Pico(row.exposure),
                    row.state,
                    row.seen,
                    seq,
                ],
            )?;
        }
        let open: Pico = tx.query_row(
            "SELECT COALESCE(SUM(exposure), 0) FROM spend WHERE state = 'open'",
            [],
            |r| r.get(0),
        )?;
        if open.0 != self.ledger.balance()?.held {
            return Err(AccessError::Unreconciled);
        }
        Ok(())
    }
}

/// Brings one recorded request up to its ledger receipts inside `tx`. `Unreconciled` when the receipts up to the
/// one the row last reflected no longer reduce to the row: the ledger is older than the access file, or diverged.
fn follow(
    tx: &Transaction<'_>,
    ledger: &Ledger,
    clock: fn() -> i64,
    request: &RequestKey,
) -> Result<(), AccessError> {
    let Some(row) = spend_row(tx, request)? else {
        return Ok(());
    };
    let receipts = ledger.receipts(request)?;
    if let Some(seen) = row.seen {
        let known = receipts.partition_point(|r| sequence(r) <= seen);
        if ledger_row(&receipts[..known])?.as_ref() != Some(&row) {
            return Err(AccessError::Unreconciled);
        }
    }
    let next = ledger_row(&receipts)?;
    if next.as_ref() == Some(&row) {
        return Ok(());
    }
    let seq = journal(tx, clock(), Who::System, "sync", request.as_str())?;
    match next {
        Some(next) => tx.execute(
            "UPDATE spend SET state = ?2, exposure = ?3, ledger_seq = ?4, seq = ?5 WHERE request = ?1",
            params![
                request.as_str(),
                next.state,
                Pico(next.exposure),
                next.seen,
                seq
            ],
        )?,
        None => tx.execute("DELETE FROM spend WHERE request = ?1", [request.as_str()])?,
    };
    Ok(())
}

/// The row one request's receipts call for; `None` for a request the ledger never held or denied.
fn ledger_row(receipts: &[Receipt]) -> Result<Option<Row>, AccessError> {
    let Some(last) = receipts.last() else {
        return Ok(None);
    };
    let (state, exposure) = match spend::exposure(receipts)
        .map_err(|_| LedgerError::Invariant)?
        .ok_or(LedgerError::Invariant)?
    {
        Exposure::Open(amount) => (SpendState::Open, amount),
        Exposure::Closed(amount) => (SpendState::Closed, amount),
    };
    Ok(Some(Row {
        state,
        exposure,
        seen: Some(sequence(last)),
    }))
}

fn sequence(receipt: &Receipt) -> i64 {
    receipt.sequence.get() as i64
}

/// A spend row's ledger view. `seen` is the sequence of the last receipt it reflects, `None` while reserved.
#[derive(Debug, PartialEq)]
struct Row {
    state: SpendState,
    exposure: Amount,
    seen: Option<i64>,
}

/// The fingerprint of a system-owned request: no member's request payload hashes to it, so every claim conflicts.
const ADOPTED: &str = "adopted from the ledger";

struct Member {
    user: UserId,
    role: Role,
    generation: i64,
    cap: Option<Amount>,
    jobs: Option<u32>,
    burst: bool,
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
        "SELECT role, generation, cap, jobs, burst FROM member WHERE user = ?1 AND active = 1",
        [user.as_str()],
        |r| {
            Ok(Member {
                user: user.clone(),
                role: r.get(0)?,
                generation: r.get(1)?,
                cap: r.get::<_, Option<Pico>>(2)?.map(|p| p.0),
                jobs: r.get(3)?,
                burst: r.get(4)?,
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

/// The holder's jobs that may still run: not closed and no confirmed end, whatever billing awaits.
fn running(conn: &Connection, user: &UserId) -> rusqlite::Result<u32> {
    conn.query_row(
        "SELECT COUNT(*) FROM spend WHERE user = ?1 AND state != 'closed' AND ended = 0",
        [user.as_str()],
        |r| r.get(0),
    )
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

fn spend_row(conn: &Connection, request: &RequestKey) -> rusqlite::Result<Option<Row>> {
    conn.query_row(
        "SELECT state, exposure, ledger_seq FROM spend WHERE request = ?1",
        [request.as_str()],
        |r| {
            Ok(Row {
                state: r.get(0)?,
                exposure: r.get::<_, Pico>(1)?.0,
                seen: r.get(2)?,
            })
        },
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
    let seq = tx.last_insert_rowid();
    let local = tx.execute(
        "UPDATE main.checkpoint SET stamp=randomblob(32) WHERE id=1",
        [],
    )?;
    let paired = tx.execute(
        "UPDATE funds.access_checkpoint SET stamp=(SELECT stamp FROM main.checkpoint) WHERE id=1",
        [],
    )?;
    if local != 1 || paired != 1 {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    }
    Ok(seq)
}

fn begin(conn: &Connection) -> rusqlite::Result<Transaction<'_>> {
    Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
}

fn lock(conn: &Connection) -> Result<Transaction<'_>, AccessError> {
    let tx = match Transaction::new_unchecked(conn, TransactionBehavior::Exclusive) {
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

    /// Only a ledger writer that ignores the access file could hold between `find_ledger` and the lock, so these
    /// tests hold through the account's own ledger handle.
    fn slipped() -> (tempfile::TempDir, Account, ApiKey, RequestKey, Receipt) {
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
        let request = RequestKey::parse("slipped").unwrap();
        let slipped = a.ledger.hold(&request, &hold()).unwrap();
        (dir, a, key, request, slipped)
    }

    fn hold() -> Hold {
        Hold {
            price_version: PRICE_VERSION.into(),
            item: Item::Model {
                model: "deepseek-v4.1-flash-1214".into(),
            },
            max: Amount::parse("0.010000000000").unwrap(),
        }
    }

    #[test]
    fn a_request_the_ledger_already_holds_is_nobodys_to_claim() {
        let (_dir, mut a, key, request, slipped) = slipped();
        let own = UserId::parse("own").unwrap();

        assert!(matches!(
            a.hold(&key, &request, &hold()),
            Err(AccessError::Conflict)
        ));
        assert!(matches!(
            a.receipts(Actor::Key(&key), &request),
            Err(AccessError::NotFound)
        ));
        assert_eq!(a.receipts(Actor::User(&own), &request).unwrap(), [slipped]);
    }

    #[test]
    fn a_hold_missing_from_the_request_list_fails_closed() {
        let (_dir, a, _key, request, _slipped) = slipped();
        let rows = |a: &Account| -> i64 {
            a.ledger
                .conn
                .query_row("SELECT COUNT(*) FROM spend", [], |r| r.get(0))
                .unwrap()
        };

        assert!(matches!(
            a.reconcile(&begin(&a.ledger.conn).unwrap(), Vec::new()),
            Err(AccessError::Unreconciled)
        ));
        assert_eq!(rows(&a), 0);
        let tx = begin(&a.ledger.conn).unwrap();
        a.reconcile(&tx, vec![request]).unwrap();
        tx.commit().unwrap();
        assert_eq!(rows(&a), 1);
    }
}
