//! The Account Durable Object: the single writer for one account's ledger, request
//! states, attempts, rolling window and leases. Every operation runs in one
//! `transactionSync`, so a failure leaves no partial write.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gannet_core::catalog::{Catalog, Item, PRICE_VERSION, Usage};
use gannet_core::money::Amount;
use gannet_core::receipt::{
    AccountId, Balance, EventKey, PendingReason, Receipt, ReleaseReason, RequestKey, Status,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use worker::{
    DurableObject, Env, Request, Response, ScheduledTime, SqlStorage, SqlStorageValue, State,
    durable_object,
};

use crate::exact::{self, int};
use crate::ledger::{Credit, Hold, Ledger, LedgerError};
use crate::limits::{self, Band, Limits, WINDOW_MS};

const SCHEMA_VERSION: &str = "1";
const GATEWAY_SCHEMA: &str = "
CREATE TABLE gateway_meta (k TEXT PRIMARY KEY, v TEXT NOT NULL) STRICT;
CREATE TABLE plan (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  seat_price TEXT NOT NULL,
  members INTEGER NOT NULL CHECK (members >= 0),
  purchased INTEGER NOT NULL CHECK (purchased >= 0),
  burst_enabled INTEGER NOT NULL CHECK (burst_enabled IN (0, 1)),
  burst_cap INTEGER NOT NULL CHECK (burst_cap >= 0)
) STRICT;
CREATE TABLE request (
  request TEXT PRIMARY KEY,
  fingerprint TEXT NOT NULL,
  model TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('active', 'settled', 'released', 'pending')),
  reason TEXT,
  band TEXT NOT NULL,
  surcharge_max INTEGER NOT NULL,
  window_at_ms INTEGER NOT NULL,
  window_tokens INTEGER NOT NULL,
  lease_epoch INTEGER NOT NULL,
  lease_expires_ms INTEGER NOT NULL,
  cancel_requested INTEGER NOT NULL DEFAULT 0,
  forwarded INTEGER NOT NULL DEFAULT 0,
  signal_aborted INTEGER
) STRICT;
CREATE INDEX request_window ON request(window_at_ms);
CREATE INDEX request_lease ON request(state, lease_expires_ms);
CREATE TABLE attempt (
  attempt TEXT PRIMARY KEY,
  request TEXT NOT NULL REFERENCES request(request),
  n INTEGER NOT NULL,
  route TEXT NOT NULL,
  outcome TEXT NOT NULL CHECK (outcome IN ('dispatched', 'refused', 'completed', 'uncertain')),
  UNIQUE (request, n)
) STRICT;
CREATE TABLE probe (id INTEGER PRIMARY KEY, path TEXT NOT NULL, value INTEGER NOT NULL) STRICT;
";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReqState {
    Active,
    Settled,
    Released,
    Pending,
}

impl ReqState {
    fn as_str(self) -> &'static str {
        match self {
            ReqState::Active => "active",
            ReqState::Settled => "settled",
            ReqState::Released => "released",
            ReqState::Pending => "pending",
        }
    }
}

/// Why a request stopped without a final usage record. Each one leaves the hold
/// reserved and the debit at zero until reconciliation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingCause {
    ClientGone,
    Cancelled,
    LeaseExpired,
    UpstreamUncertain,
    StreamBroken,
    MissingUsage,
    Substitution,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    Streams,
    Rate,
    BurstDisabled,
    BurstNeedsWallet,
    BurstCap,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Plan {
    pub seat_price: Amount,
    pub members: u64,
    pub purchased: u64,
    pub burst_enabled: bool,
    pub burst_cap: Amount,
}

impl Plan {
    fn limits(&self) -> Option<Limits> {
        limits::limits(
            &Catalog::current().tiers,
            self.seat_price,
            self.members.max(self.purchased),
        )
    }
}

impl Default for Plan {
    fn default() -> Plan {
        Plan {
            seat_price: Amount::parse("20.000000000000").expect("valid"),
            members: 1,
            purchased: 1,
            burst_enabled: false,
            burst_cap: Amount::ZERO,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct ReserveIn {
    pub request: RequestKey,
    pub fingerprint: String,
    pub model: String,
    pub input_tokens: u64,
    pub max_output_tokens: u64,
    pub window_now_ms: Option<i64>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Reserved {
    Held {
        epoch: i64,
        band: Band,
        receipt: Receipt,
    },
    Known {
        state: ReqState,
        receipts: Vec<Receipt>,
    },
    Refused {
        reason: Refusal,
        retry_after_ms: Option<i64>,
        limits: Limits,
        band: Option<Band>,
    },
    Denied {
        receipt: Receipt,
    },
}

#[derive(Serialize, Deserialize)]
pub struct Lease {
    pub request: RequestKey,
    pub epoch: i64,
}

#[derive(Serialize, Deserialize)]
pub struct AttemptIn {
    pub request: RequestKey,
    pub epoch: i64,
    pub n: i64,
    pub route: String,
}

#[derive(Serialize, Deserialize)]
pub struct AttemptRef {
    pub request: RequestKey,
    pub epoch: i64,
    pub attempt: String,
}

#[derive(Serialize, Deserialize)]
pub struct Renewed {
    pub cancel: bool,
}

#[derive(Serialize, Deserialize)]
pub struct SettleIn {
    pub request: RequestKey,
    pub epoch: i64,
    pub attempt: String,
    pub usage: Usage,
}

#[derive(Serialize, Deserialize)]
pub struct AbandonIn {
    pub request: RequestKey,
    pub epoch: i64,
    pub cause: PendingCause,
    pub forwarded: i64,
    pub signal_aborted: Option<bool>,
}

#[derive(Serialize, Deserialize)]
pub struct RequestRef {
    pub request: RequestKey,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AttemptView {
    pub attempt: String,
    pub n: i64,
    pub route: String,
    pub outcome: String,
}

/// What a customer or operator sees for one request.
#[derive(Serialize, Deserialize)]
pub struct RequestStatus {
    pub request: RequestKey,
    pub state: ReqState,
    pub cause: Option<PendingCause>,
    pub band: Band,
    pub attempts: Vec<AttemptView>,
    pub forwarded: i64,
    pub signal_aborted: Option<bool>,
    pub receipts: Vec<Receipt>,
    pub balance: Balance,
    pub disputed: Option<Amount>,
    pub debited: Amount,
    pub remedy: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Evidence {
    /// The supplier's own final usage record for this attempt.
    Completed { attempt: String, usage: Usage },
    /// Every attempt: the supplier confirms it never started work.
    NotStarted,
    /// Anything else. The request stays pending for staff review.
    Inconclusive,
}

#[derive(Serialize, Deserialize)]
pub struct ReconcileIn {
    pub request: RequestKey,
    pub evidence: Evidence,
}

#[derive(Serialize, Deserialize)]
pub struct Reconciled {
    pub state: ReqState,
    pub receipt: Option<Receipt>,
    pub applied: bool,
}

#[derive(Serialize, Deserialize)]
pub struct PendingItem {
    pub request: RequestKey,
    pub attempts: Vec<AttemptView>,
}

#[derive(Debug)]
pub enum Fail {
    Ledger(LedgerError),
    Http(u16, &'static str),
    Json(serde_json::Error),
    Worker(worker::Error),
}

impl From<LedgerError> for Fail {
    fn from(e: LedgerError) -> Fail {
        Fail::Ledger(e)
    }
}

impl From<worker::Error> for Fail {
    fn from(e: worker::Error) -> Fail {
        Fail::Worker(e)
    }
}

impl From<serde_json::Error> for Fail {
    fn from(e: serde_json::Error) -> Fail {
        Fail::Json(e)
    }
}

impl Fail {
    pub fn into_response(self) -> worker::Result<Response> {
        let (status, code, detail) = match self {
            Fail::Http(status, code) => (status, code, String::new()),
            Fail::Ledger(e) => {
                let (status, code) = match e {
                    LedgerError::Conflict => (409, "conflict"),
                    LedgerError::Resolved => (409, "resolved"),
                    LedgerError::UnknownRequest => (404, "unknown_request"),
                    LedgerError::UsageExceedsHold => (422, "usage_exceeds_hold"),
                    LedgerError::Overflow => (422, "overflow"),
                    LedgerError::WrongAccount => (403, "wrong_account"),
                    LedgerError::Invariant | LedgerError::Storage(_) => (500, "storage"),
                    _ => (400, "invalid_request"),
                };
                (status, code, e.to_string())
            }
            Fail::Json(e) => (400, "invalid_json", e.to_string()),
            Fail::Worker(e) => (500, "worker", e.to_string()),
        };
        json(
            status,
            &serde_json::json!({ "error": code, "detail": detail }),
        )
    }
}

pub fn json<T: Serialize>(status: u16, body: &T) -> worker::Result<Response> {
    let text = serde_json::to_string(body).map_err(|e| worker::Error::RustError(e.to_string()))?;
    let mut resp = Response::ok(text)?.with_status(status);
    resp.headers_mut().set("content-type", "application/json")?;
    Ok(resp)
}

#[durable_object]
pub struct Account {
    state: State,
    env: Env,
    ready: Cell<bool>,
}

impl DurableObject for Account {
    fn new(state: State, env: Env) -> Self {
        Account {
            state,
            env,
            ready: Cell::new(false),
        }
    }

    async fn fetch(&self, mut req: Request) -> worker::Result<Response> {
        let path = req.path();
        let account = req.headers().get("x-gannet-account")?.unwrap_or_default();
        let body = req.text().await?;
        let result = match AccountId::parse(account) {
            Err(_) => Err(Fail::Http(400, "invalid_account")),
            Ok(account) => self.handle(&path, &account, &body).await,
        };
        result.or_else(Fail::into_response)
    }

    async fn alarm(&self) -> worker::Result<Response> {
        let next = self.recover_expired();
        if let Ok(Some(at)) = next {
            self.arm(at)
                .await
                .map_err(|e| worker::Error::RustError(format!("{e:?}")))?;
        }
        Response::ok("ok")
    }
}

impl Account {
    fn sql(&self) -> SqlStorage {
        self.state.storage().sql()
    }

    fn now(&self) -> i64 {
        worker::Date::now().as_millis() as i64
    }

    fn lease_ms(&self) -> i64 {
        var_i64(&self.env, "LEASE_MS", 3_000)
    }

    fn controlled_clock(&self) -> bool {
        self.env
            .var("CLOCK")
            .map(|v| v.to_string() == "controlled")
            .unwrap_or(false)
    }

    /// Runs `f` inside `ctx.storage.transactionSync`: an `Err` rolls every write back.
    fn tx<T: 'static>(&self, f: impl FnOnce() -> Result<T, Fail> + 'static) -> Result<T, Fail> {
        let out: Rc<RefCell<Option<Result<T, Fail>>>> = Rc::new(RefCell::new(None));
        let slot = out.clone();
        let body = Closure::once(move || -> Result<JsValue, JsValue> {
            let result = f();
            let failed = result.is_err();
            *slot.borrow_mut() = Some(result);
            if failed {
                Err(JsValue::from_str("rollback"))
            } else {
                Ok(JsValue::UNDEFINED)
            }
        });
        let handle = self.state.storage();
        let storage: &JsValue = handle.as_raw().as_ref();
        let run: js_sys::Function = js_sys::Reflect::get(storage, &"transactionSync".into())
            .map_err(worker::Error::from)?
            .dyn_into()
            .map_err(|_| Fail::Http(500, "no_transaction_sync"))?;
        let called = run.call1(storage, body.as_ref().unchecked_ref());
        drop(body);
        let result = out.borrow_mut().take();
        match (called, result) {
            (Ok(_), Some(result)) => result,
            (Err(_), Some(Err(e))) => Err(e),
            (Err(js), _) => Err(Fail::Worker(worker::Error::from(js))),
            (Ok(_), None) => Err(Fail::Http(500, "transaction_skipped")),
        }
    }

    fn ensure_schema(&self) -> Result<(), Fail> {
        if self.ready.get() {
            return Ok(());
        }
        let sql = self.sql();
        let tables: Vec<NameRow> = sql
            .exec(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'gateway_meta'",
                None,
            )?
            .to_array()?;
        if tables.is_empty() {
            self.tx(move || {
                for stmt in ledger_statements().chain(statements(GATEWAY_SCHEMA)) {
                    sql.exec(stmt, None)?;
                }
                sql.exec(
                    "INSERT INTO gateway_meta (k, v) VALUES ('schema', ?1)",
                    vec![SCHEMA_VERSION.into()],
                )?;
                Ok(())
            })?;
        } else {
            let version: Vec<ValueRow> = self
                .sql()
                .exec("SELECT v FROM gateway_meta WHERE k = 'schema'", None)?
                .to_array()?;
            if version.first().map(|r| r.v.as_str()) != Some(SCHEMA_VERSION) {
                return Err(Fail::Http(503, "schema_mismatch"));
            }
        }
        self.ready.set(true);
        Ok(())
    }

    async fn handle(&self, path: &str, account: &AccountId, body: &str) -> Result<Response, Fail> {
        self.ensure_schema()?;
        let sql = self.sql();
        let now = self.now();
        let ledger = Ledger::open(&sql, account, now)?;
        let lease_ms = self.lease_ms();
        match path {
            "/ledger/credit" => {
                #[derive(Deserialize)]
                struct In {
                    event: EventKey,
                    credit: Credit,
                }
                let input: In = serde_json::from_str(body)?;
                let balance = self.tx(move || Ok(ledger.credit(&input.event, &input.credit)?))?;
                Ok(json(200, &balance)?)
            }
            "/ledger/hold" => {
                #[derive(Deserialize)]
                struct In {
                    request: RequestKey,
                    item: Item,
                    max: Amount,
                }
                let input: In = serde_json::from_str(body)?;
                let receipt = self.tx(move || {
                    Ok(ledger.hold(
                        &input.request,
                        &Hold {
                            price_version: PRICE_VERSION.into(),
                            item: input.item,
                            max: input.max,
                            surcharge: Amount::ZERO,
                        },
                    )?)
                })?;
                Ok(json(receipt_status(&receipt), &receipt)?)
            }
            "/ledger/settle" => {
                #[derive(Deserialize)]
                struct In {
                    request: RequestKey,
                    event: EventKey,
                    usage: Usage,
                }
                let input: In = serde_json::from_str(body)?;
                let receipt = self.tx(move || {
                    Ok(ledger.settle(&input.request, &input.event, &input.usage, Band::Base)?)
                })?;
                Ok(json(200, &receipt)?)
            }
            "/ledger/release" => {
                #[derive(Deserialize)]
                struct In {
                    request: RequestKey,
                    event: EventKey,
                }
                let input: In = serde_json::from_str(body)?;
                let receipt = self.tx(move || {
                    Ok(ledger.release(
                        &input.request,
                        &input.event,
                        ReleaseReason::NotDispatched,
                    )?)
                })?;
                Ok(json(200, &receipt)?)
            }
            "/ledger/receipt" => {
                #[derive(Deserialize)]
                struct In {
                    event: EventKey,
                }
                let input: In = serde_json::from_str(body)?;
                match ledger.receipt_json(&input.event)? {
                    Some(text) => {
                        let mut resp = Response::ok(text)?;
                        resp.headers_mut().set("content-type", "application/json")?;
                        Ok(resp)
                    }
                    None => Err(Fail::Http(404, "unknown_event")),
                }
            }
            "/ledger/state" => Ok(json(200, &self.dump(&ledger)?)?),
            "/probe/int" => {
                #[derive(Deserialize)]
                struct In {
                    value: String,
                }
                let input: In = serde_json::from_str(body)?;
                let value: i64 = input
                    .value
                    .parse()
                    .map_err(|_| Fail::Http(400, "invalid_value"))?;
                Ok(json(200, &self.probe(value)?)?)
            }
            "/probe/sequence" => {
                // Moves the next ledger sequence past 2^53 with a zero-amount marker
                // entry, so later receipts and hold links must carry it exactly.
                #[derive(Deserialize)]
                struct In {
                    start: String,
                }
                let input: In = serde_json::from_str(body)?;
                let start: i64 = input
                    .start
                    .parse()
                    .map_err(|_| Fail::Http(400, "invalid_value"))?;
                self.tx(move || {
                    sql.exec(
                        "INSERT INTO entry (seq, event_key, fingerprint, kind, monthly_available, monthly_held, wallet_available, wallet_held, recorded_at_ms)
                         VALUES (?1, 'probe-sequence', 'probe', 'credit', 0, 0, 0, 0, ?2)",
                        vec![int(start), int(now)],
                    )?;
                    Ok(())
                })?;
                Ok(json(
                    200,
                    &serde_json::json!({ "start": start.to_string() }),
                )?)
            }
            "/plan" => {
                let plan: Plan = serde_json::from_str(body)?;
                let limits = plan.limits().ok_or(Fail::Http(400, "unknown_plan"))?;
                self.tx(move || {
                    sql.exec(
                        "INSERT INTO plan (id, seat_price, members, purchased, burst_enabled, burst_cap)
                         VALUES (1, ?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT (id) DO UPDATE SET seat_price = excluded.seat_price, members = excluded.members,
                           purchased = excluded.purchased, burst_enabled = excluded.burst_enabled, burst_cap = excluded.burst_cap",
                        vec![
                            plan.seat_price.to_string().into(),
                            int(to_i64(plan.members)?),
                            int(to_i64(plan.purchased)?),
                            int(i64::from(plan.burst_enabled)),
                            int(plan.burst_cap.pico() as i64),
                        ],
                    )?;
                    Ok(())
                })?;
                Ok(json(200, &limits)?)
            }
            "/reserve" => {
                let input: ReserveIn = serde_json::from_str(body)?;
                let window_now = match (self.controlled_clock(), input.window_now_ms) {
                    (true, Some(t)) => t,
                    _ => now,
                };
                let reserved =
                    self.tx(move || reserve(&sql, &ledger, input, window_now, now + lease_ms))?;
                if let Reserved::Held { .. } = reserved {
                    self.arm(now + lease_ms).await?;
                }
                Ok(json(200, &reserved)?)
            }
            "/attempt" => {
                let input: AttemptIn = serde_json::from_str(body)?;
                let attempt = self.tx(move || {
                    let row = live(&sql, &input.request, input.epoch, now)?;
                    let attempt = format!("{}#{}", row.request, input.n);
                    sql.exec(
                        "INSERT INTO attempt (attempt, request, n, route, outcome) VALUES (?1, ?2, ?3, ?4, 'dispatched')",
                        vec![
                            attempt.as_str().into(),
                            row.request.as_str().into(),
                            int(input.n),
                            input.route.as_str().into(),
                        ],
                    )?;
                    Ok(attempt)
                })?;
                Ok(json(200, &serde_json::json!({ "attempt": attempt }))?)
            }
            "/attempt/refused" => {
                let input: AttemptRef = serde_json::from_str(body)?;
                self.tx(move || {
                    live(&sql, &input.request, input.epoch, now)?;
                    set_outcome(&sql, &input.attempt, "refused")
                })?;
                Ok(json(200, &serde_json::json!({}))?)
            }
            "/release" => {
                let input: Lease = serde_json::from_str(body)?;
                let receipt = self.tx(move || {
                    live(&sql, &input.request, input.epoch, now)?;
                    if !all_refused(&sql, &input.request)? {
                        return Err(Fail::Http(409, "work_may_have_started"));
                    }
                    let receipt = ledger.release(
                        &input.request,
                        &event("release", &input.request),
                        ReleaseReason::NotDispatched,
                    )?;
                    set_state(&sql, &input.request, ReqState::Released, None)?;
                    Ok(receipt)
                })?;
                Ok(json(200, &receipt)?)
            }
            "/renew" => {
                let input: Lease = serde_json::from_str(body)?;
                let renewed = self.tx(move || {
                    let row = live(&sql, &input.request, input.epoch, now)?;
                    sql.exec(
                        "UPDATE request SET lease_expires_ms = ?1 WHERE request = ?2",
                        vec![int(now + lease_ms), row.request.as_str().into()],
                    )?;
                    Ok(Renewed {
                        cancel: row.cancel_requested != 0,
                    })
                });
                let renewed = match renewed {
                    Err(Fail::Http(409, "stale_lease")) => {
                        self.recover_expired()?;
                        return Err(Fail::Http(409, "stale_lease"));
                    }
                    other => other?,
                };
                self.arm(now + lease_ms).await?;
                Ok(json(200, &renewed)?)
            }
            "/settle" => {
                let input: SettleIn = serde_json::from_str(body)?;
                let receipt = self.tx(move || {
                    let row = request_row(&sql, &input.request)?
                        .ok_or(Fail::Http(404, "unknown_request"))?;
                    let settle_event = event("settle", &input.request);
                    if row.state == ReqState::Settled.as_str() && row.lease_epoch == input.epoch {
                        return Ok(ledger.settle(
                            &input.request,
                            &settle_event,
                            &input.usage,
                            band_of(&row)?,
                        )?);
                    }
                    live(&sql, &input.request, input.epoch, now)?;
                    let receipt = ledger.settle(
                        &input.request,
                        &settle_event,
                        &input.usage,
                        band_of(&row)?,
                    )?;
                    set_outcome(&sql, &input.attempt, "completed")?;
                    set_state(&sql, &input.request, ReqState::Settled, None)?;
                    Ok(receipt)
                })?;
                Ok(json(200, &receipt)?)
            }
            "/abandon" => {
                let input: AbandonIn = serde_json::from_str(body)?;
                let status = self.tx(move || {
                    let row = request_row(&sql, &input.request)?.ok_or(Fail::Http(404, "unknown_request"))?;
                    if row.state == ReqState::Active.as_str() && row.lease_epoch == input.epoch {
                        sql.exec(
                            "UPDATE request SET forwarded = ?1, signal_aborted = ?2 WHERE request = ?3",
                            vec![
                                int(input.forwarded),
                                input.signal_aborted.map_or(SqlStorageValue::Null, |b| int(i64::from(b))),
                                row.request.as_str().into(),
                            ],
                        )?;
                        sql.exec(
                            "UPDATE attempt SET outcome = 'uncertain' WHERE request = ?1 AND outcome = 'dispatched'",
                            vec![row.request.as_str().into()],
                        )?;
                        to_pending(&sql, &ledger, &input.request, input.cause)?;
                    }
                    status(&sql, &ledger, &input.request)
                })?;
                Ok(json(200, &status)?)
            }
            "/cancel" => {
                let input: RequestRef = serde_json::from_str(body)?;
                let status = self.tx(move || {
                    sql.exec(
                        "UPDATE request SET cancel_requested = 1 WHERE request = ?1 AND state = 'active'",
                        vec![input.request.as_str().into()],
                    )?;
                    status(&sql, &ledger, &input.request)
                })?;
                Ok(json(200, &status)?)
            }
            "/status" => {
                let input: RequestRef = serde_json::from_str(body)?;
                Ok(json(200, &status(&sql, &ledger, &input.request)?)?)
            }
            "/recover" => {
                self.recover_expired()?;
                Ok(json(200, &serde_json::json!({}))?)
            }
            "/reconcile/pending" => {
                let rows: Vec<RequestKeyRow> = sql
                    .exec(
                        "SELECT request FROM request WHERE state = 'pending' ORDER BY request",
                        None,
                    )?
                    .to_array()?;
                let items = rows
                    .into_iter()
                    .map(|r| {
                        let request = RequestKey::parse(r.request)
                            .map_err(|_| Fail::Http(500, "invalid_request_key"))?;
                        Ok(PendingItem {
                            attempts: attempts(&sql, &request)?,
                            request,
                        })
                    })
                    .collect::<Result<Vec<_>, Fail>>()?;
                Ok(json(200, &items)?)
            }
            "/reconcile/apply" => {
                let input: ReconcileIn = serde_json::from_str(body)?;
                let out = self.tx(move || reconcile(&sql, &ledger, input))?;
                Ok(json(200, &out)?)
            }
            _ => Err(Fail::Http(404, "no_route")),
        }
    }

    /// The alarm and a stale renewal both land here. A lease past its expiry with no
    /// dispatched attempt releases; any dispatched attempt makes it pending.
    fn recover_expired(&self) -> Result<Option<i64>, Fail> {
        self.ensure_schema()?;
        let sql = self.sql();
        let now = self.now();
        let account: Vec<NameRow> = sql
            .exec("SELECT account AS name FROM account WHERE id = 1", None)?
            .to_array()?;
        let Some(account) = account.into_iter().next() else {
            return Ok(None);
        };
        let account =
            AccountId::parse(account.name).map_err(|_| Fail::Http(500, "invalid_account"))?;
        let ledger = Ledger::open(&sql, &account, now)?;
        self.tx(move || {
            let expired: Vec<RequestKeyRow> = sql
                .exec(
                    "SELECT request FROM request WHERE state = 'active' AND lease_expires_ms < ?1",
                    vec![int(now)],
                )?
                .to_array()?;
            for row in expired {
                let request = RequestKey::parse(row.request)
                    .map_err(|_| Fail::Http(500, "invalid_request_key"))?;
                if all_refused(&sql, &request)? {
                    ledger.release(
                        &request,
                        &event("release", &request),
                        ReleaseReason::NotDispatched,
                    )?;
                    set_state(&sql, &request, ReqState::Released, None)?;
                } else {
                    sql.exec(
                        "UPDATE attempt SET outcome = 'uncertain' WHERE request = ?1 AND outcome = 'dispatched'",
                        vec![request.as_str().into()],
                    )?;
                    to_pending(&sql, &ledger, &request, PendingCause::LeaseExpired)?;
                }
            }
            let next: Vec<OptIntRow> = sql
                .exec(
                    "SELECT CAST(MIN(lease_expires_ms) AS TEXT) AS v FROM request WHERE state = 'active'",
                    None,
                )?
                .to_array()?;
            Ok(next.into_iter().next().and_then(|r| r.v))
        })
    }

    async fn arm(&self, at: i64) -> Result<(), Fail> {
        let storage = self.state.storage();
        let target = at + 50;
        match storage.get_alarm().await? {
            Some(current) if current <= target => Ok(()),
            _ => {
                let date = js_sys::Date::new(&JsValue::from_f64(target as f64));
                storage.set_alarm(ScheduledTime::new(date)).await?;
                Ok(())
            }
        }
    }

    fn dump(&self, ledger: &Ledger) -> Result<serde_json::Value, Fail> {
        let sql = self.sql();
        let entries: Vec<EntryRow> = sql
            .exec(
                "SELECT CAST(seq AS TEXT) AS seq, event_key, kind, CAST(hold_seq AS TEXT) AS hold_seq,
                        CAST(monthly_available AS TEXT) AS monthly_available, typeof(monthly_available) AS monthly_type,
                        CAST(monthly_held AS TEXT) AS monthly_held, CAST(wallet_available AS TEXT) AS wallet_available,
                        CAST(wallet_held AS TEXT) AS wallet_held, receipt
                 FROM entry ORDER BY seq",
                None,
            )?
            .to_array()?;
        let requests: Vec<serde_json::Value> = sql
            .exec(
                "SELECT request, state, reason, band, CAST(lease_epoch AS TEXT) AS lease_epoch,
                        CAST(window_at_ms AS TEXT) AS window_at_ms, CAST(forwarded AS TEXT) AS forwarded,
                        CAST(signal_aborted AS TEXT) AS signal_aborted
                 FROM request ORDER BY request",
                None,
            )?
            .to_array()?;
        let attempts: Vec<serde_json::Value> = sql
            .exec(
                "SELECT attempt, request, CAST(n AS TEXT) AS n, route, outcome FROM attempt ORDER BY attempt",
                None,
            )?
            .to_array()?;
        Ok(serde_json::json!({
            "mode": exact::MODE,
            "balance": ledger.balance()?,
            "entries": entries,
            "requests": requests,
            "attempts": attempts,
            "database_size": sql.database_size(),
        }))
    }

    /// Writes one integer down the raw workers-rs path and down the exact path, then
    /// reads both back as SQLite stores them.
    fn probe(&self, value: i64) -> Result<serde_json::Value, Fail> {
        let sql = self.sql();
        self.tx(move || {
            sql.exec("DELETE FROM probe", None)?;
            sql.exec(
                "INSERT INTO probe (id, path, value) VALUES (1, 'workers_rs_integer', ?1)",
                vec![SqlStorageValue::Integer(value)],
            )?;
            sql.exec(
                "INSERT INTO probe (id, path, value) VALUES (2, 'exact_text', ?1)",
                vec![int(value)],
            )?;
            let stored: Vec<serde_json::Value> = sql
                .exec(
                    "SELECT path, typeof(value) AS type, CAST(value AS TEXT) AS text FROM probe ORDER BY id",
                    None,
                )?
                .to_array()?;
            let raw_read = sql
                .exec("SELECT value FROM probe WHERE id = 2", None)?
                .raw()
                .next()
                .transpose()?
                .and_then(|row| row.into_iter().next());
            Ok(serde_json::json!({
                "mode": exact::MODE,
                "written": value.to_string(),
                "stored": stored,
                "exact_row_read_as_js_value": format!("{raw_read:?}"),
            }))
        })
    }
}

fn reserve(
    sql: &SqlStorage,
    ledger: &Ledger,
    input: ReserveIn,
    window_now: i64,
    lease_expires: i64,
) -> Result<Reserved, Fail> {
    if let Some(row) = request_row(sql, &input.request)? {
        if row.fingerprint != input.fingerprint {
            return Err(Fail::Http(409, "conflict"));
        }
        return Ok(Reserved::Known {
            state: parse_state(&row.state)?,
            receipts: ledger.receipts(&input.request)?,
        });
    }
    let plan = plan(sql)?;
    let limits = plan.limits().ok_or(Fail::Http(500, "unknown_plan"))?;
    let refused = |reason, retry_after_ms, band| {
        Ok(Reserved::Refused {
            reason,
            retry_after_ms,
            limits,
            band,
        })
    };
    let active: CountRow = sql
        .exec(
            "SELECT CAST(COUNT(*) AS TEXT) AS n, '0' AS tokens, NULL AS oldest FROM request WHERE state = 'active'",
            None,
        )?
        .one()?;
    if active.n.checked_add(1).ok_or(Fail::Http(422, "overflow"))? > to_i64(limits.streams)? {
        return refused(Refusal::Streams, None, None);
    }
    let window: CountRow = sql
        .exec(
            "SELECT CAST(COUNT(*) AS TEXT) AS n, CAST(COALESCE(SUM(window_tokens), 0) AS TEXT) AS tokens,
                    CAST(MIN(window_at_ms) AS TEXT) AS oldest
             FROM request WHERE window_at_ms > ?1",
            vec![int(window_now - WINDOW_MS)],
        )?
        .one()?;
    let new_tokens = input
        .input_tokens
        .checked_add(input.max_output_tokens)
        .ok_or(Fail::Http(422, "overflow"))?;
    let retry_after = window.oldest.map(|at| at + WINDOW_MS - window_now);
    let calls = u64::try_from(window.n).map_err(|_| Fail::Http(500, "invariant"))? + 1;
    let tokens = u64::try_from(window.tokens)
        .map_err(|_| Fail::Http(500, "invariant"))?
        .checked_add(new_tokens)
        .ok_or(Fail::Http(422, "overflow"))?;
    let Some(band) = limits::band(&limits, calls, tokens) else {
        return refused(Refusal::Rate, retry_after, None);
    };
    if band != Band::Base && !plan.burst_enabled {
        return refused(Refusal::BurstDisabled, retry_after, Some(band));
    }
    let item = Item::Model {
        model: input.model.clone(),
    };
    let bound = Usage::Tokens {
        input: input.input_tokens,
        output: input.max_output_tokens,
        cached: 0,
    };
    let catalog = Catalog::current();
    let (lines, base_max) =
        limits::price(catalog, &item, &bound, band).map_err(LedgerError::from)?;
    let max = limits::total(&lines).map_err(LedgerError::from)?;
    let surcharge = max.checked_sub(base_max).ok_or(LedgerError::Invariant)?;
    if surcharge != Amount::ZERO {
        if surcharge > ledger.balance()?.wallet {
            return refused(Refusal::BurstNeedsWallet, None, Some(band));
        }
        let used: CountRow = sql
            .exec(
                "SELECT CAST(COALESCE(SUM(surcharge_max), 0) AS TEXT) AS n, '0' AS tokens, NULL AS oldest
                 FROM request WHERE state != 'released'",
                None,
            )?
            .one()?;
        let used = Amount::from_pico(u64::try_from(used.n).map_err(|_| LedgerError::Invariant)?)
            .map_err(LedgerError::from)?;
        if used.checked_add(surcharge).map_err(LedgerError::from)? > plan.burst_cap {
            return refused(Refusal::BurstCap, None, Some(band));
        }
    }
    let receipt = ledger.hold(
        &input.request,
        &Hold {
            price_version: catalog.price_version.clone(),
            item,
            max,
            surcharge,
        },
    )?;
    if let Status::Denied { .. } = receipt.status {
        return Ok(Reserved::Denied { receipt });
    }
    sql.exec(
        "INSERT INTO request (request, fingerprint, model, state, band, surcharge_max, window_at_ms, window_tokens, lease_epoch, lease_expires_ms)
         VALUES (?1, ?2, ?3, 'active', ?4, ?5, ?6, ?7, ?8, ?9)",
        vec![
            input.request.as_str().into(),
            input.fingerprint.as_str().into(),
            input.model.as_str().into(),
            band.as_str().into(),
            int(surcharge.pico() as i64),
            int(window_now),
            int(to_i64(new_tokens)?),
            int(1),
            int(lease_expires),
        ],
    )?;
    Ok(Reserved::Held {
        epoch: 1,
        band,
        receipt,
    })
}

fn reconcile(sql: &SqlStorage, ledger: &Ledger, input: ReconcileIn) -> Result<Reconciled, Fail> {
    let row = request_row(sql, &input.request)?.ok_or(Fail::Http(404, "unknown_request"))?;
    let state = parse_state(&row.state)?;
    let key = event("reconcile", &input.request);
    let resolved = |state| -> Result<Reconciled, Fail> {
        let receipt = ledger
            .receipt_json(&key)?
            .map(|j| serde_json::from_str(&j))
            .transpose()?;
        Ok(Reconciled {
            state,
            receipt,
            applied: false,
        })
    };
    if state != ReqState::Pending {
        return resolved(state);
    }
    let receipt = match input.evidence {
        Evidence::Completed { attempt, usage } => {
            let known = attempts(sql, &input.request)?
                .into_iter()
                .any(|a| a.attempt == attempt);
            if !known {
                return Err(Fail::Http(409, "unknown_attempt"));
            }
            let receipt = ledger.settle(&input.request, &key, &usage, band_of(&row)?)?;
            set_outcome(sql, &attempt, "completed")?;
            set_state(sql, &input.request, ReqState::Settled, None)?;
            receipt
        }
        Evidence::NotStarted => {
            let receipt =
                ledger.release(&input.request, &key, ReleaseReason::ReconciledNoCharge)?;
            set_state(sql, &input.request, ReqState::Released, None)?;
            receipt
        }
        Evidence::Inconclusive => return resolved(ReqState::Pending),
    };
    Ok(Reconciled {
        state: parse_state(
            &request_row(sql, &input.request)?
                .ok_or(Fail::Http(500, "invariant"))?
                .state,
        )?,
        receipt: Some(receipt),
        applied: true,
    })
}

fn to_pending(
    sql: &SqlStorage,
    ledger: &Ledger,
    request: &RequestKey,
    cause: PendingCause,
) -> Result<(), Fail> {
    ledger.mark_pending(
        request,
        &event("pending", request),
        PendingReason::UsageUnknown,
    )?;
    set_state(sql, request, ReqState::Pending, Some(cause))
}

fn status(sql: &SqlStorage, ledger: &Ledger, request: &RequestKey) -> Result<RequestStatus, Fail> {
    let row = request_row(sql, request)?.ok_or(Fail::Http(404, "unknown_request"))?;
    let state = parse_state(&row.state)?;
    let receipts = ledger.receipts(request)?;
    let debited = receipts
        .iter()
        .filter_map(|r| match &r.status {
            Status::Settled { charged, .. } => Some(charged.total),
            _ => None,
        })
        .try_fold(Amount::ZERO, |sum, a| sum.checked_add(a))
        .map_err(LedgerError::from)?;
    let disputed = receipts.iter().rev().find_map(|r| match &r.status {
        Status::Pending { disputed, .. } if state == ReqState::Pending => Some(disputed.total),
        _ => None,
    });
    let cause = row
        .reason
        .as_deref()
        .map(|r| serde_json::from_value(serde_json::Value::String(r.to_owned())))
        .transpose()?;
    let remedy = disputed.map(|amount| {
        format!(
            "{amount} USD stays reserved and is not charged while Gannet reconciles request {request} with supplier evidence. \
             It is excluded from your spendable balance until then. Support can review the request by its ID."
        )
    });
    Ok(RequestStatus {
        request: request.clone(),
        state,
        cause,
        band: band_of(&row)?,
        attempts: attempts(sql, request)?,
        forwarded: row.forwarded,
        signal_aborted: row.signal_aborted.map(|v| v != 0),
        receipts,
        balance: ledger.balance()?,
        disputed,
        debited,
        remedy,
    })
}

/// The row for a request whose lease `epoch` is current and unexpired. Anything else is
/// a stale writer: its renewals and completions are refused.
fn live(sql: &SqlStorage, request: &RequestKey, epoch: i64, now: i64) -> Result<RequestRow, Fail> {
    let row = request_row(sql, request)?.ok_or(Fail::Http(404, "unknown_request"))?;
    if row.state != ReqState::Active.as_str()
        || row.lease_epoch != epoch
        || row.lease_expires_ms < now
    {
        return Err(Fail::Http(409, "stale_lease"));
    }
    Ok(row)
}

fn all_refused(sql: &SqlStorage, request: &RequestKey) -> Result<bool, Fail> {
    Ok(attempts(sql, request)?
        .iter()
        .all(|a| a.outcome == "refused"))
}

fn attempts(sql: &SqlStorage, request: &RequestKey) -> Result<Vec<AttemptView>, Fail> {
    let rows: Vec<AttemptRow> = sql
        .exec(
            "SELECT attempt, CAST(n AS TEXT) AS n, route, outcome FROM attempt WHERE request = ?1 ORDER BY n",
            vec![request.as_str().into()],
        )?
        .to_array()?;
    Ok(rows
        .into_iter()
        .map(|r| AttemptView {
            attempt: r.attempt,
            n: r.n,
            route: r.route,
            outcome: r.outcome,
        })
        .collect())
}

fn set_outcome(sql: &SqlStorage, attempt: &str, outcome: &str) -> Result<(), Fail> {
    sql.exec(
        "UPDATE attempt SET outcome = ?1 WHERE attempt = ?2",
        vec![outcome.into(), attempt.into()],
    )?;
    Ok(())
}

fn set_state(
    sql: &SqlStorage,
    request: &RequestKey,
    state: ReqState,
    cause: Option<PendingCause>,
) -> Result<(), Fail> {
    let reason = match cause {
        Some(c) => SqlStorageValue::String(
            serde_json::to_value(c)?
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        ),
        None => SqlStorageValue::Null,
    };
    let keep = if cause.is_none() { "reason" } else { "?2" };
    sql.exec(
        &format!("UPDATE request SET state = ?1, reason = {keep} WHERE request = ?3"),
        vec![state.as_str().into(), reason, request.as_str().into()],
    )?;
    Ok(())
}

fn plan(sql: &SqlStorage) -> Result<Plan, Fail> {
    let rows: Vec<PlanRow> = sql
        .exec(
            "SELECT seat_price, CAST(members AS TEXT) AS members, CAST(purchased AS TEXT) AS purchased,
                    CAST(burst_enabled AS TEXT) AS burst_enabled, CAST(burst_cap AS TEXT) AS burst_cap
             FROM plan WHERE id = 1",
            None,
        )?
        .to_array()?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(Plan::default());
    };
    Ok(Plan {
        seat_price: Amount::parse(&row.seat_price).map_err(|_| LedgerError::Invariant)?,
        members: u64::try_from(row.members).map_err(|_| LedgerError::Invariant)?,
        purchased: u64::try_from(row.purchased).map_err(|_| LedgerError::Invariant)?,
        burst_enabled: row.burst_enabled == 1,
        burst_cap: Amount::from_pico(
            u64::try_from(row.burst_cap).map_err(|_| LedgerError::Invariant)?,
        )
        .map_err(LedgerError::from)?,
    })
}

fn request_row(sql: &SqlStorage, request: &RequestKey) -> Result<Option<RequestRow>, Fail> {
    let rows: Vec<RequestRow> = sql
        .exec(
            "SELECT request, fingerprint, state, reason, band, CAST(lease_epoch AS TEXT) AS lease_epoch,
                    CAST(lease_expires_ms AS TEXT) AS lease_expires_ms, CAST(cancel_requested AS TEXT) AS cancel_requested,
                    CAST(forwarded AS TEXT) AS forwarded, CAST(signal_aborted AS TEXT) AS signal_aborted
             FROM request WHERE request = ?1",
            vec![request.as_str().into()],
        )?
        .to_array()?;
    Ok(rows.into_iter().next())
}

/// Ledger event keys derived from a request key. Hashing keeps them within the
/// 128-byte limit for any request key.
pub fn event(kind: &str, request: &RequestKey) -> EventKey {
    let digest = Sha256::digest(request.as_str().as_bytes());
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    EventKey::parse(format!("{kind}:{hex}")).expect("printable and short")
}

fn band_of(row: &RequestRow) -> Result<Band, Fail> {
    Band::parse(&row.band).ok_or(Fail::Http(500, "invalid_band"))
}

fn parse_state(s: &str) -> Result<ReqState, Fail> {
    serde_json::from_value(serde_json::Value::String(s.to_owned()))
        .map_err(|_| Fail::Http(500, "invalid_state"))
}

fn receipt_status(receipt: &Receipt) -> u16 {
    match receipt.status {
        Status::Denied { .. } => 402,
        _ => 200,
    }
}

fn to_i64(v: u64) -> Result<i64, Fail> {
    i64::try_from(v).map_err(|_| Fail::Http(422, "overflow"))
}

pub fn var_i64(env: &Env, name: &str, default: i64) -> i64 {
    env.var(name)
        .ok()
        .and_then(|v| v.to_string().parse().ok())
        .unwrap_or(default)
}

fn statements(schema: &str) -> impl Iterator<Item = &str> {
    schema.split(';').map(str::trim).filter(|s| !s.is_empty())
}

fn ledger_statements() -> impl Iterator<Item = &'static str> {
    statements(crate::ledger::M1_SCHEMA)
}

#[derive(Deserialize)]
struct NameRow {
    name: String,
}

#[derive(Deserialize)]
struct ValueRow {
    v: String,
}

#[derive(Deserialize)]
struct OptIntRow {
    #[serde(deserialize_with = "exact::de_opt")]
    v: Option<i64>,
}

#[derive(Deserialize)]
struct RequestKeyRow {
    request: String,
}

#[derive(Deserialize)]
struct CountRow {
    #[serde(deserialize_with = "exact::de")]
    n: i64,
    #[serde(deserialize_with = "exact::de")]
    tokens: i64,
    #[serde(deserialize_with = "exact::de_opt")]
    oldest: Option<i64>,
}

#[derive(Deserialize)]
struct PlanRow {
    seat_price: String,
    #[serde(deserialize_with = "exact::de")]
    members: i64,
    #[serde(deserialize_with = "exact::de")]
    purchased: i64,
    #[serde(deserialize_with = "exact::de")]
    burst_enabled: i64,
    #[serde(deserialize_with = "exact::de")]
    burst_cap: i64,
}

#[derive(Deserialize)]
struct AttemptRow {
    attempt: String,
    #[serde(deserialize_with = "exact::de")]
    n: i64,
    route: String,
    outcome: String,
}

#[derive(Deserialize, Serialize)]
struct EntryRow {
    #[serde(serialize_with = "as_text", deserialize_with = "exact::de")]
    seq: i64,
    event_key: String,
    kind: String,
    #[serde(serialize_with = "as_text_opt", deserialize_with = "exact::de_opt")]
    hold_seq: Option<i64>,
    #[serde(serialize_with = "as_text", deserialize_with = "exact::de")]
    monthly_available: i64,
    monthly_type: String,
    #[serde(serialize_with = "as_text", deserialize_with = "exact::de")]
    monthly_held: i64,
    #[serde(serialize_with = "as_text", deserialize_with = "exact::de")]
    wallet_available: i64,
    #[serde(serialize_with = "as_text", deserialize_with = "exact::de")]
    wallet_held: i64,
    receipt: Option<String>,
}

fn as_text<S: serde::Serializer>(v: &i64, s: S) -> Result<S::Ok, S::Error> {
    s.collect_str(v)
}

fn as_text_opt<S: serde::Serializer>(v: &Option<i64>, s: S) -> Result<S::Ok, S::Error> {
    match v {
        Some(v) => s.collect_str(v),
        None => s.serialize_none(),
    }
}

#[derive(Deserialize)]
struct RequestRow {
    request: String,
    fingerprint: String,
    state: String,
    reason: Option<String>,
    band: String,
    #[serde(deserialize_with = "exact::de")]
    lease_epoch: i64,
    #[serde(deserialize_with = "exact::de")]
    lease_expires_ms: i64,
    #[serde(deserialize_with = "exact::de")]
    cancel_requested: i64,
    #[serde(deserialize_with = "exact::de")]
    forwarded: i64,
    #[serde(deserialize_with = "exact::de_opt")]
    signal_aborted: Option<i64>,
}
