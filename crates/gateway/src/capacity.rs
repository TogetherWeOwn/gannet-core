//! The burst pot: one writer for the paid-burst headroom that every account and model
//! shares. Eligibility (#3, `SalesBook::status`) estimates it as one `burst_headroom`
//! vector; a signed event carries that vector here. The estimate can come from supply the
//! caller proposed, so it is never permission. The pot lends only while an independent
//! capacity proof is current and unrevoked, never past the smaller of the two, over the
//! same rolling 60-second window as the account. Until M9 verifies real records the only
//! proof is synthetic, accepted and honored in synthetic mode alone.
//!
//! Streams are not lent: a burst never raises an account's stream limit, so its streams
//! were sold with the base.
//!
//! The estimate lives in `estimate`. The `headroom` table, which a previous Worker lends
//! from, is pinned at the largest version with nothing to lend and paused, so that Worker
//! can neither lend nor replace it.

use std::cell::Cell;
use std::collections::BTreeMap;

use gannet_core::receipt::{AccountId, RequestKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use worker::{DurableObject, Env, Request, Response, SqlStorage, State, durable_object};

use crate::account::{Fail, controlled_clock, json, remember_nonce, transaction};
use crate::exact::{self, int};
use crate::limits::WINDOW_MS;
use crate::{inventory, term, writer};

/// The pot a deployment lends from. Synthetic runs may name one per test.
pub const POT: &str = "burst";
/// An allocation older than this no longer counts and no caller retries it.
const KEEP_MS: i64 = 3_600_000;
const REQUESTS: &str = "ai_requests_per_minute";
const TOKENS: &str = "ai_tokens_per_minute";
/// The refusal when no current proof backs the estimate.
const PROOF: &str = "capacity_proof";
/// The only proof basis this build accepts.
const SYNTHETIC: &str = "synthetic";

/// The legacy headroom's pin: no version can supersede it, and it lends nothing.
const PIN: Room = Room {
    version: i64::MAX,
    requests: 0,
    tokens: 0,
    paused: 1,
};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS headroom (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  version INTEGER NOT NULL CHECK (version > 0),
  requests INTEGER NOT NULL CHECK (requests >= 0),
  tokens INTEGER NOT NULL CHECK (tokens >= 0),
  paused INTEGER NOT NULL CHECK (paused IN (0, 1))
) STRICT;
CREATE TABLE IF NOT EXISTS estimate (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  version INTEGER NOT NULL CHECK (version > 0),
  requests INTEGER NOT NULL CHECK (requests >= 0),
  tokens INTEGER NOT NULL CHECK (tokens >= 0),
  paused INTEGER NOT NULL CHECK (paused IN (0, 1))
) STRICT;
CREATE TABLE IF NOT EXISTS allocation (
  account TEXT NOT NULL,
  request TEXT NOT NULL,
  at_ms INTEGER NOT NULL,
  tokens INTEGER NOT NULL CHECK (tokens >= 0),
  PRIMARY KEY (account, request)
) STRICT;
CREATE INDEX IF NOT EXISTS allocation_window ON allocation(at_ms);
CREATE TABLE IF NOT EXISTS proof (
  slot INTEGER PRIMARY KEY CHECK (slot = 1),
  id TEXT NOT NULL,
  basis TEXT NOT NULL CHECK (basis = 'synthetic'),
  requests INTEGER NOT NULL CHECK (requests >= 0),
  tokens INTEGER NOT NULL CHECK (tokens >= 0),
  issued_at_ms INTEGER NOT NULL,
  expires_at_ms INTEGER NOT NULL CHECK (expires_at_ms > issued_at_ms)
) STRICT;
CREATE TABLE IF NOT EXISTS revocation (id TEXT PRIMARY KEY, at_ms INTEGER NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS system_nonce (nonce TEXT PRIMARY KEY, at_ms INTEGER NOT NULL) STRICT;
";

/// The pot's size for one version of the book and supply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Room {
    #[serde(deserialize_with = "exact::de")]
    pub version: i64,
    #[serde(rename = "ai_requests_per_minute", deserialize_with = "exact::de")]
    pub requests: i64,
    #[serde(rename = "ai_tokens_per_minute", deserialize_with = "exact::de")]
    pub tokens: i64,
    #[serde(deserialize_with = "exact::de")]
    pub paused: i64,
}

impl Room {
    /// An unsized pot: nothing is proven, so nothing is lent.
    const NONE: Room = Room {
        version: 0,
        requests: 0,
        tokens: 0,
        paused: 0,
    };
}

/// #3's `SupplyStatus` as an event: the version, `burst_headroom` by resource name, and
/// the pause reasons. Any pause lends nothing, whatever the vector says.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HeadroomIn {
    version: u64,
    burst_headroom: BTreeMap<String, u64>,
    pause: Vec<String>,
}

impl HeadroomIn {
    fn room(&self) -> Result<Room, Fail> {
        let get = |name: &str| {
            self.burst_headroom
                .get(name)
                .and_then(|&v| i64::try_from(v).ok())
                .ok_or(Fail::Http(400, "invalid_headroom"))
        };
        let version = i64::try_from(self.version)
            .ok()
            .filter(|&v| v > 0)
            .ok_or(Fail::Http(400, "invalid_headroom"))?;
        let (requests, tokens) = (get(REQUESTS)?, get(TOKENS)?);
        Ok(if self.pause.is_empty() {
            Room {
                version,
                requests,
                tokens,
                paused: 0,
            }
        } else {
            Room {
                version,
                requests: 0,
                tokens: 0,
                paused: 1,
            }
        })
    }
}

/// Independent proof that the capacity behind the estimate exists, for a window of time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proof {
    pub id: String,
    pub basis: String,
    #[serde(rename = "ai_requests_per_minute", deserialize_with = "exact::de")]
    pub requests: i64,
    #[serde(rename = "ai_tokens_per_minute", deserialize_with = "exact::de")]
    pub tokens: i64,
    #[serde(deserialize_with = "exact::de")]
    pub issued_at_ms: i64,
    #[serde(deserialize_with = "exact::de")]
    pub expires_at_ms: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProofIn {
    id: String,
    basis: String,
    ai_requests_per_minute: u64,
    ai_tokens_per_minute: u64,
    issued_at_ms: u64,
    expires_at_ms: u64,
}

impl ProofIn {
    fn proof(self) -> Result<Proof, Fail> {
        if self.basis != SYNTHETIC {
            return Err(Fail::Http(400, "unsupported_basis"));
        }
        let n = |v: u64| i64::try_from(v).map_err(|_| Fail::Http(400, "invalid_proof"));
        let proof = Proof {
            id: proof_id(self.id)?,
            basis: self.basis,
            requests: n(self.ai_requests_per_minute)?,
            tokens: n(self.ai_tokens_per_minute)?,
            issued_at_ms: n(self.issued_at_ms)?,
            expires_at_ms: n(self.expires_at_ms)?,
        };
        if proof.expires_at_ms <= proof.issued_at_ms {
            return Err(Fail::Http(400, "invalid_proof"));
        }
        Ok(proof)
    }
}

fn proof_id(id: String) -> Result<String, Fail> {
    let ok = (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if ok {
        Ok(id)
    } else {
        Err(Fail::Http(400, "invalid_proof"))
    }
}

/// What the pot may lend at `now`: the estimate capped by a proof that this mode accepts,
/// that is unrevoked and inside its window. Without one, nothing, whatever the estimate.
fn proven(
    estimate: Room,
    proof: Option<&Proof>,
    revoked: bool,
    now: i64,
    synthetic: bool,
) -> Option<Room> {
    let p = proof.filter(|p| {
        synthetic
            && p.basis == SYNTHETIC
            && !revoked
            && p.issued_at_ms <= now
            && now < p.expires_at_ms
    })?;
    Some(Room {
        requests: estimate.requests.min(p.requests),
        tokens: estimate.tokens.min(p.tokens),
        ..estimate
    })
}

#[derive(Serialize, Deserialize)]
pub struct AllocateIn {
    pub request: RequestKey,
    pub tokens: u64,
    pub now_ms: Option<i64>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Allocation {
    Granted {
        at_ms: i64,
    },
    Refused {
        resource: String,
        retry_after_ms: Option<i64>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Lent {
    account: String,
    request: String,
    #[serde(deserialize_with = "exact::de")]
    at_ms: i64,
    #[serde(deserialize_with = "exact::de")]
    tokens: i64,
}

/// Whether one more call of `tokens` fits beside `lent`, the calls in the window oldest
/// first. If not: the resource that is short and how long until enough of it frees.
fn fits(room: &Room, lent: &[Lent], tokens: i64, now: i64) -> Result<(), Allocation> {
    let ok =
        |calls: i64, used: i64| calls < room.requests && used.saturating_add(tokens) <= room.tokens;
    let mut calls = lent.len() as i64;
    let mut used: i64 = lent.iter().map(|l| l.tokens).sum();
    if ok(calls, used) {
        return Ok(());
    }
    let resource = if calls < room.requests {
        TOKENS
    } else {
        REQUESTS
    };
    let mut retry_after_ms = None;
    for l in lent {
        calls -= 1;
        used -= l.tokens;
        if ok(calls, used) {
            retry_after_ms = Some(l.at_ms + WINDOW_MS - now);
            break;
        }
    }
    Err(Allocation::Refused {
        resource: resource.to_owned(),
        retry_after_ms,
    })
}

fn room(sql: &SqlStorage) -> Result<Room, Fail> {
    read_room(sql, "estimate")
}

fn read_room(sql: &SqlStorage, table: &str) -> Result<Room, Fail> {
    let rows: Vec<Room> = sql
        .exec(
            &format!(
                "SELECT CAST(version AS TEXT) AS version, CAST(requests AS TEXT) AS ai_requests_per_minute,
                        CAST(tokens AS TEXT) AS ai_tokens_per_minute, CAST(paused AS TEXT) AS paused
                 FROM {table}"
            ),
            None,
        )?
        .to_array()?;
    Ok(rows.first().copied().unwrap_or(Room::NONE))
}

fn stored(sql: &SqlStorage) -> Result<bool, Fail> {
    writer::exists(sql, "type = 'table' AND name = 'headroom'")
}

/// Prepares the tables of a pool. Call this in a transaction that the triggers let pass.
fn prepare(sql: &SqlStorage, seats: bool) -> Result<(), Fail> {
    for stmt in SCHEMA.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        sql.exec(stmt, None)?;
    }
    pin(sql)?;
    if seats {
        inventory::prepare(sql)?;
    }
    Ok(())
}

/// What a pool holds. Every number is decimal text, so a comparison is exact.
fn books(sql: &SqlStorage, seats: bool) -> Result<Value, Fail> {
    #[derive(Deserialize)]
    struct Row {
        books: String,
    }
    let row: Row = sql
        .exec(
            "SELECT json_object(
               'headroom', (SELECT json_object(
                  'version', CAST(version AS TEXT), 'requests', CAST(requests AS TEXT),
                  'tokens', CAST(tokens AS TEXT), 'paused', CAST(paused AS TEXT)) FROM estimate),
               'proof', (SELECT id FROM proof),
               'revoked', (SELECT CAST(COUNT(*) AS TEXT) FROM revocation),
               'allocations', CAST(COUNT(*) AS TEXT),
               'allocated', CAST(COALESCE(SUM(tokens), 0) AS TEXT)
             ) AS books FROM allocation",
            None,
        )?
        .one()?;
    let mut books: Value = serde_json::from_str(&row.books)?;
    if seats {
        books["seats"] = serde_json::from_str(&inventory::books(sql)?)?;
    }
    Ok(books)
}

/// The books of a pool if they are not the ones that were admitted. Once a writer has worked here,
/// loans and seats move, and a pool has no money of its own to compare.
fn differs(
    sql: &SqlStorage,
    seats: bool,
    against: &writer::Against,
) -> Result<Option<Value>, Fail> {
    let writer::Against::Books(admitted) = against else {
        return Ok(None);
    };
    let found = books(sql, seats)?;
    Ok((found != **admitted).then_some(found))
}

/// Whether the Worker from before billing may serve this pool.
fn check_downgrade(sql: &SqlStorage, seats: bool) -> Result<(), Fail> {
    if !pinned(sql)? {
        return Err(Fail::Http(409, "unsafe_downgrade"));
    }
    if seats {
        inventory::check_downgrade(sql)?;
    }
    Ok(())
}

/// Idempotent, on every load: an estimate a previous Worker wrote moves to `estimate`
/// once, then the legacy headroom is pinned.
fn pin(sql: &SqlStorage) -> Result<(), Fail> {
    sql.exec(
        "INSERT OR IGNORE INTO estimate (id, version, requests, tokens, paused)
         SELECT id, version, requests, tokens, paused FROM headroom WHERE version < ?1",
        vec![int(PIN.version)],
    )?;
    write_room(sql, "headroom", PIN)
}

/// Whether a previous Worker serving this pot would lend nothing and could not resize it.
fn pinned(sql: &SqlStorage) -> Result<bool, Fail> {
    Ok(read_room(sql, "headroom")? == PIN)
}

fn write_room(sql: &SqlStorage, table: &str, next: Room) -> Result<(), Fail> {
    sql.exec(
        &format!(
            "INSERT INTO {table} (id, version, requests, tokens, paused) VALUES (1, ?1, ?2, ?3, ?4)
             ON CONFLICT (id) DO UPDATE SET version = excluded.version, requests = excluded.requests,
               tokens = excluded.tokens, paused = excluded.paused"
        ),
        vec![
            int(next.version),
            int(next.requests),
            int(next.tokens),
            int(next.paused),
        ],
    )?;
    Ok(())
}

fn current_proof(sql: &SqlStorage) -> Result<Option<Proof>, Fail> {
    let rows: Vec<Proof> = sql
        .exec(
            "SELECT id, basis, CAST(requests AS TEXT) AS ai_requests_per_minute,
                    CAST(tokens AS TEXT) AS ai_tokens_per_minute,
                    CAST(issued_at_ms AS TEXT) AS issued_at_ms, CAST(expires_at_ms AS TEXT) AS expires_at_ms
             FROM proof",
            None,
        )?
        .to_array()?;
    Ok(rows.into_iter().next())
}

fn revoked(sql: &SqlStorage, id: &str) -> Result<bool, Fail> {
    let rows: Vec<serde_json::Value> = sql
        .exec(
            "SELECT 1 AS one FROM revocation WHERE id = ?1",
            vec![id.into()],
        )?
        .to_array()?;
    Ok(!rows.is_empty())
}

fn lendable(sql: &SqlStorage, now: i64, synthetic: bool) -> Result<Option<Room>, Fail> {
    let proof = current_proof(sql)?;
    let revoked = match &proof {
        Some(p) => revoked(sql, &p.id)?,
        None => false,
    };
    Ok(proven(room(sql)?, proof.as_ref(), revoked, now, synthetic))
}

fn window(sql: &SqlStorage, now: i64) -> Result<Vec<Lent>, Fail> {
    Ok(sql
        .exec(
            "SELECT account, request, CAST(at_ms AS TEXT) AS at_ms, CAST(tokens AS TEXT) AS tokens
             FROM allocation WHERE at_ms > ?1 ORDER BY at_ms, account, request",
            vec![int(now - WINDOW_MS)],
        )?
        .to_array()?)
}

/// Lends one call to `account`'s `request`, once, while a proof backs the pot. Asking
/// again answers the same grant.
fn allocate(
    sql: &SqlStorage,
    account: &AccountId,
    request: &RequestKey,
    tokens: i64,
    now: i64,
    synthetic: bool,
) -> Result<Allocation, Fail> {
    let Some(room) = lendable(sql, now, synthetic)? else {
        return Ok(Allocation::Refused {
            resource: PROOF.to_owned(),
            retry_after_ms: None,
        });
    };
    let key = vec![account.as_str().into(), request.as_str().into()];
    let prior: Vec<Lent> = sql
        .exec(
            "SELECT account, request, CAST(at_ms AS TEXT) AS at_ms, CAST(tokens AS TEXT) AS tokens
             FROM allocation WHERE account = ?1 AND request = ?2",
            key.clone(),
        )?
        .to_array()?;
    if let Some(p) = prior.first() {
        return Ok(Allocation::Granted { at_ms: p.at_ms });
    }
    sql.exec(
        "DELETE FROM allocation WHERE at_ms < ?1",
        vec![int(now - KEEP_MS)],
    )?;
    if let Err(refused) = fits(&room, &window(sql, now)?, tokens, now) {
        return Ok(refused);
    }
    sql.exec(
        "INSERT INTO allocation (account, request, at_ms, tokens) VALUES (?1, ?2, ?3, ?4)",
        vec![
            account.as_str().into(),
            request.as_str().into(),
            int(now),
            int(tokens),
        ],
    )?;
    Ok(Allocation::Granted { at_ms: now })
}

/// A newer version replaces the room; the same version again changes nothing; an older
/// or conflicting one is refused. Calls already lent stay lent.
fn resize(sql: &SqlStorage, next: Room) -> Result<bool, Fail> {
    let current = room(sql)?;
    if next.version < current.version {
        return Err(Fail::Http(409, "stale_headroom"));
    }
    if next.version == current.version {
        return if next == current {
            Ok(false)
        } else {
            Err(Fail::Http(409, "conflict"))
        };
    }
    write_room(sql, "estimate", next)?;
    Ok(true)
}

/// A newer proof replaces the current one; the same proof again changes nothing. A
/// revoked id, an older proof or a changed one under the same id is refused.
fn prove(sql: &SqlStorage, next: Proof) -> Result<bool, Fail> {
    if revoked(sql, &next.id)? {
        return Err(Fail::Http(409, "revoked_proof"));
    }
    if let Some(current) = current_proof(sql)? {
        if current.id == next.id {
            return if current == next {
                Ok(false)
            } else {
                Err(Fail::Http(409, "conflict"))
            };
        }
        if next.issued_at_ms <= current.issued_at_ms {
            return Err(Fail::Http(409, "stale_proof"));
        }
    }
    sql.exec(
        "INSERT INTO proof (slot, id, basis, requests, tokens, issued_at_ms, expires_at_ms)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (slot) DO UPDATE SET id = excluded.id, basis = excluded.basis,
           requests = excluded.requests, tokens = excluded.tokens,
           issued_at_ms = excluded.issued_at_ms, expires_at_ms = excluded.expires_at_ms",
        vec![
            next.id.as_str().into(),
            next.basis.as_str().into(),
            int(next.requests),
            int(next.tokens),
            int(next.issued_at_ms),
            int(next.expires_at_ms),
        ],
    )?;
    Ok(true)
}

/// Revokes a proof id for good, whether or not it has arrived yet.
fn revoke(sql: &SqlStorage, id: &str, now: i64) -> Result<bool, Fail> {
    if revoked(sql, id)? {
        return Ok(false);
    }
    sql.exec(
        "INSERT INTO revocation (id, at_ms) VALUES (?1, ?2)",
        vec![id.into(), int(now)],
    )?;
    Ok(true)
}

#[durable_object]
pub struct Capacity {
    state: State,
    env: Env,
    /// The claim of this object on its store. Zero until the store is open.
    claim: Cell<i64>,
}

impl DurableObject for Capacity {
    fn new(state: State, env: Env) -> Self {
        Capacity {
            state,
            env,
            claim: Cell::new(0),
        }
    }

    async fn fetch(&self, mut req: Request) -> worker::Result<Response> {
        let path = req.path();
        let subject = req.headers().get("x-gannet-account")?.unwrap_or_default();
        let body = req.text().await?;
        let op = path.trim_start_matches('/');
        self.answer(op, &subject, &body)
            .await
            .or_else(Fail::into_response)
    }

    async fn alarm(&self) -> worker::Result<Response> {
        if crate::synthetic(&self.env) {
            let failed = |e| worker::Error::RustError(format!("seat recovery failed: {e:?}"));
            let done = match self.open().await {
                Ok(()) => inventory::recover(&self.state, self.claim.get(), &self.env).await,
                // The work waits for the deployment that may write, so the alarm has to stay set.
                Err(_) => inventory::wait(&self.state).await,
            };
            done.map_err(failed)?;
        }
        Response::ok("ok")
    }
}

impl Capacity {
    async fn answer(&self, op: &str, subject: &str, body: &str) -> Result<Response, Fail> {
        if self.named(term::REGISTRY) {
            return term::serve(&self.state, &self.env, op, body).await;
        }
        // Only the registry of terms calls these. They have no system or bearer route.
        if op.starts_with("term/") {
            return writer::obey(&self.state, &self.claim, || self.obey(op, body));
        }
        self.open().await?;
        let reply = self.handle(op, subject, body);
        if self.seats(op, subject) {
            inventory::watch(&self.state, self.claim.get(), &self.env).await?;
        }
        reply
    }

    fn obey(&self, op: &str, body: &str) -> Result<Response, Fail> {
        let sql = self.state.storage().sql();
        let seats = self.seat_pool();
        match op {
            "term/fence" => writer::fence(&self.state, serde_json::from_str(body)?)?,
            "term/close" => return self.close(serde_json::from_str(body)?),
            "term/verify" => {
                let admission: writer::Admission = serde_json::from_str(body)?;
                let verdict = transaction(&self.state, move || {
                    let differs = |against: writer::Against| differs(&sql, seats, &against);
                    writer::verify(&sql, &admission, stored(&sql)?, differs)
                })?;
                return Ok(json(200, &verdict)?);
            }
            "term/release" => {
                writer::release(&self.state, serde_json::from_str(body)?, move |sql| {
                    if !stored(sql)? {
                        return Ok(());
                    }
                    check_downgrade(sql, seats)
                })?;
            }
            _ => return Err(Fail::Http(404, "unknown_op")),
        }
        Ok(json(200, &())?)
    }

    fn named(&self, name: &str) -> bool {
        self.state.id().name().as_deref() == Some(name)
    }

    fn seats(&self, op: &str, subject: &str) -> bool {
        matches!(
            op,
            "capacity/inventory" | "capacity/pause" | "inventory/apply"
        ) && self.sells(subject)
    }

    /// Makes this object the writer of its store.
    async fn open(&self) -> Result<(), Fail> {
        let sql = self.state.storage().sql();
        if self.claim.get() != 0 {
            // A read needs the claim too. Another writer, a closure or a release may have ended it.
            return writer::check(&sql, self.claim.get());
        }
        // A mistyped name must not reach the registry. No later term could explain it.
        if !term::POOLS.iter().any(|pool| self.named(pool)) && !term::stand(&self.env) {
            return Err(term::INVALID);
        }
        let seats = self.seat_pool();
        let grant = writer::admit(&self.state, &self.env, "CAPACITY", stored(&sql)?).await?;
        let claim = transaction(&self.state, move || {
            let stored = stored(&sql)?;
            let differs = |against: writer::Against| differs(&sql, seats, &against);
            writer::claim(&sql, &grant, stored, writer::POOL, differs, || {
                prepare(&sql, seats)
            })
        })?;
        self.claim.set(claim);
        Ok(())
    }

    /// Closes the pool to every Worker and tells what it holds. One that is not there yet starts
    /// empty, so that no earlier Worker can start it.
    fn close(&self, order: writer::Order) -> Result<Response, Fail> {
        let sql = self.state.storage().sql();
        let seats = self.seat_pool();
        let closed = transaction(&self.state, move || {
            let layout = || prepare(&sql, seats).map(|()| true);
            let books = || books(&sql, seats);
            writer::close(&sql, &order, stored(&sql)?, writer::POOL, layout, books)
        })?;
        Ok(json(200, &closed)?)
    }

    fn seat_pool(&self) -> bool {
        crate::synthetic(&self.env) && self.named(inventory::POT)
    }

    fn tx<T: 'static>(&self, f: impl FnOnce() -> Result<T, Fail> + 'static) -> Result<T, Fail> {
        writer::change(&self.state, self.claim.get(), f)
    }

    /// Whether this is the seat pool.
    fn sells(&self, subject: &str) -> bool {
        crate::synthetic(&self.env) && subject == inventory::POT
    }

    fn handle(&self, op: &str, subject: &str, body: &str) -> Result<Response, Fail> {
        let sql = self.state.storage().sql();
        let now = worker::Date::now().as_millis() as i64;
        match op {
            op if self.seats(op, subject) => {
                inventory::handle(&self.state, self.claim.get(), op, body)
            }
            "nonce" => {
                #[derive(Deserialize)]
                struct In {
                    nonce: String,
                }
                let input: In = serde_json::from_str(body)?;
                self.tx(move || remember_nonce(&sql, &input.nonce, now))?;
                Ok(json(200, &serde_json::json!({}))?)
            }
            "allocate" => {
                let account =
                    AccountId::parse(subject).map_err(|_| Fail::Http(400, "invalid_account"))?;
                let input: AllocateIn = serde_json::from_str(body)?;
                let tokens =
                    i64::try_from(input.tokens).map_err(|_| Fail::Http(422, "overflow"))?;
                let at = match (controlled_clock(&self.env), input.now_ms) {
                    (true, Some(t)) => t,
                    _ => now,
                };
                let synthetic = crate::synthetic(&self.env);
                let out = self
                    .tx(move || allocate(&sql, &account, &input.request, tokens, at, synthetic))?;
                Ok(json(200, &out)?)
            }
            "capacity/guard" => {
                check_downgrade(&sql, self.sells(subject))?;
                Ok(json(200, &serde_json::json!({ "guarded": true }))?)
            }
            "capacity/headroom" => {
                let next = serde_json::from_str::<HeadroomIn>(body)?.room()?;
                let applied = self.tx({
                    let sql = sql.clone();
                    move || resize(&sql, next)
                })?;
                Ok(json(
                    200,
                    &serde_json::json!({ "applied": applied, "headroom": room(&sql)? }),
                )?)
            }
            "capacity/proof" => {
                let next = serde_json::from_str::<ProofIn>(body)?.proof()?;
                let applied = self.tx(move || prove(&sql, next))?;
                Ok(json(200, &serde_json::json!({ "applied": applied }))?)
            }
            "capacity/revoke" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct In {
                    id: String,
                }
                let id = proof_id(serde_json::from_str::<In>(body)?.id)?;
                let applied = self.tx(move || revoke(&sql, &id, now))?;
                Ok(json(200, &serde_json::json!({ "applied": applied }))?)
            }
            "capacity/state" => {
                let headroom = room(&sql)?;
                let proof = current_proof(&sql)?;
                #[derive(Serialize, Deserialize)]
                struct Revoked {
                    id: String,
                }
                let revoked: Vec<Revoked> = sql
                    .exec("SELECT id FROM revocation ORDER BY id", None)?
                    .to_array()?;
                let lent: Vec<Lent> = sql
                    .exec(
                        "SELECT account, request, CAST(at_ms AS TEXT) AS at_ms, CAST(tokens AS TEXT) AS tokens
                         FROM allocation ORDER BY at_ms, account, request",
                        None,
                    )?
                    .to_array()?;
                Ok(json(
                    200,
                    &serde_json::json!({
                        "headroom": headroom,
                        "proof": proof,
                        "revoked": revoked.into_iter().map(|r| r.id).collect::<Vec<_>>(),
                        "allocations": lent,
                    }),
                )?)
            }
            _ => Err(Fail::Http(404, "unknown_op")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOM: Room = Room {
        version: 1,
        requests: 3,
        tokens: 100,
        paused: 0,
    };

    fn lent(at_ms: i64, tokens: i64) -> Lent {
        Lent {
            account: "a".into(),
            request: format!("r{at_ms}"),
            at_ms,
            tokens,
        }
    }

    fn refused(resource: &str, retry_after_ms: Option<i64>) -> Result<(), Allocation> {
        Err(Allocation::Refused {
            resource: resource.into(),
            retry_after_ms,
        })
    }

    #[test]
    fn the_pin_lends_nothing_and_no_event_can_supersede_it() {
        assert_eq!(fits(&PIN, &[], 0, 0), refused(REQUESTS, None));
        let proof = Proof {
            id: "p".into(),
            basis: SYNTHETIC.into(),
            requests: 1_000_000,
            tokens: 1_000_000,
            issued_at_ms: 0,
            expires_at_ms: 10,
        };
        let lendable = proven(PIN, Some(&proof), false, 5, true).expect("current proof");
        assert_eq!(fits(&lendable, &[], 0, 5), refused(REQUESTS, None));
        let newest = HeadroomIn {
            version: u64::MAX,
            burst_headroom: BTreeMap::from([(REQUESTS.into(), 37), (TOKENS.into(), 1)]),
            pause: vec![],
        };
        assert!(matches!(
            newest.room(),
            Err(Fail::Http(400, "invalid_headroom"))
        ));
        let largest = HeadroomIn {
            version: i64::MAX as u64,
            ..newest
        };
        let Ok(room) = largest.room() else {
            panic!("the largest version parses");
        };
        assert_eq!(room.version, PIN.version);
        assert_ne!(room, PIN, "only an identical event matches the pin");
    }

    #[test]
    fn the_last_call_fits_and_the_next_waits_for_the_oldest() {
        let two = [lent(10, 10), lent(20, 10)];
        assert_eq!(fits(&ROOM, &two, 10, 30), Ok(()));
        let three = [lent(10, 10), lent(20, 10), lent(30, 10)];
        assert_eq!(
            fits(&ROOM, &three, 10, 40),
            refused(REQUESTS, Some(10 + WINDOW_MS - 40))
        );
    }

    #[test]
    fn tokens_are_a_second_dimension() {
        let one = [lent(10, 60), lent(20, 30)];
        assert_eq!(fits(&ROOM, &one, 10, 30), Ok(()));
        assert_eq!(
            fits(&ROOM, &one, 11, 30),
            refused(TOKENS, Some(10 + WINDOW_MS - 30))
        );
        assert_eq!(fits(&ROOM, &one, 101, 30), refused(TOKENS, None));
    }

    #[test]
    fn an_unsized_or_paused_pot_lends_nothing_ever() {
        assert_eq!(fits(&Room::NONE, &[], 0, 0), refused(REQUESTS, None));
        let paused = HeadroomIn {
            version: 3,
            burst_headroom: BTreeMap::from([(REQUESTS.into(), 37), (TOKENS.into(), 3_750_000)]),
            pause: vec!["syn-up-a lost".into()],
        };
        let room = paused.room().unwrap();
        assert_eq!((room.requests, room.tokens, room.paused), (0, 0, 1));
        assert_eq!(fits(&room, &[], 0, 0), refused(REQUESTS, None));
    }

    fn proof(requests: i64, tokens: i64) -> Proof {
        Proof {
            id: "syn-proof-1".into(),
            basis: SYNTHETIC.into(),
            requests,
            tokens,
            issued_at_ms: 100,
            expires_at_ms: 200,
        }
    }

    #[test]
    fn an_estimate_lends_nothing_without_a_current_unrevoked_proof() {
        let p = proof(3, 100);
        assert_eq!(proven(ROOM, None, false, 150, true), None);
        assert_eq!(proven(ROOM, Some(&p), false, 99, true), None);
        assert_eq!(proven(ROOM, Some(&p), false, 100, true), Some(ROOM));
        assert_eq!(proven(ROOM, Some(&p), false, 199, true), Some(ROOM));
        assert_eq!(proven(ROOM, Some(&p), false, 200, true), None);
        assert_eq!(proven(ROOM, Some(&p), true, 150, true), None);
    }

    #[test]
    fn outside_synthetic_mode_a_synthetic_proof_counts_for_nothing() {
        assert_eq!(proven(ROOM, Some(&proof(3, 100)), false, 150, false), None);
    }

    #[test]
    fn the_pot_lends_the_smaller_of_estimate_and_proof() {
        let small = proven(ROOM, Some(&proof(2, 1_000)), false, 150, true).unwrap();
        assert_eq!((small.requests, small.tokens), (2, 100));
        let big = Room {
            requests: 1_000_000,
            ..ROOM
        };
        let capped = proven(big, Some(&proof(3, 50)), false, 150, true).unwrap();
        assert_eq!((capped.requests, capped.tokens), (3, 50));
    }

    #[test]
    fn a_proof_is_synthetic_with_a_window_and_a_plain_id() {
        let input = |id: &str, basis: &str, from: u64, until: u64| ProofIn {
            id: id.into(),
            basis: basis.into(),
            ai_requests_per_minute: 3,
            ai_tokens_per_minute: 100,
            issued_at_ms: from,
            expires_at_ms: until,
        };
        assert_eq!(
            input("syn-proof-1", SYNTHETIC, 100, 200).proof().unwrap(),
            proof(3, 100)
        );
        let refused = |i: ProofIn| match i.proof() {
            Err(Fail::Http(400, e)) => e,
            other => panic!("{:?}", other.map(|p| p.id)),
        };
        assert_eq!(
            refused(input("syn-proof-1", "live", 100, 200)),
            "unsupported_basis"
        );
        assert_eq!(
            refused(input("syn-proof-1", SYNTHETIC, 200, 200)),
            "invalid_proof"
        );
        assert_eq!(
            refused(input("Syn Proof", SYNTHETIC, 100, 200)),
            "invalid_proof"
        );
        assert_eq!(refused(input("", SYNTHETIC, 100, 200)), "invalid_proof");
    }

    #[test]
    fn a_headroom_event_names_both_ai_rates() {
        let missing = HeadroomIn {
            version: 1,
            burst_headroom: BTreeMap::from([(REQUESTS.into(), 37)]),
            pause: vec![],
        };
        assert!(matches!(
            missing.room(),
            Err(Fail::Http(400, "invalid_headroom"))
        ));
        let zero = HeadroomIn {
            version: 0,
            burst_headroom: BTreeMap::from([(REQUESTS.into(), 37), (TOKENS.into(), 1)]),
            pause: vec![],
        };
        assert!(matches!(
            zero.room(),
            Err(Fail::Http(400, "invalid_headroom"))
        ));
    }
}
