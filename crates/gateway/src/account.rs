//! The Account Durable Object: the single writer for one account's ledger, M4 access
//! tables, request states, attempts, rolling window and leases. Every operation runs in
//! one `transactionSync`, so a failure leaves no partial write. Key operations
//! authenticate inside that transaction; lease operations are reachable only from the
//! Worker's own chat path; system operations only after the Worker verified a signature.

mod computers;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gannet_core::access::policy::{self, BurstAsk};
use gannet_core::access::{
    AccessError, AccountKind, ApiKey, DisplayName, KeyId, Role, Scope, UserId,
};
use gannet_core::api::from_wire;
use gannet_core::billing::{ChargeRead, Notification, Owner, StripeLink};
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
use crate::ledger::{Credit, Hold, Ledger, LedgerError, M1_SCHEMA};
use crate::limits::{self, Band, Limits, WINDOW_MS};
use crate::{access, billing, writer};

pub(crate) const SCHEMA_VERSION: &str = "2";
/// A system nonce is kept longer than any signature time can still be accepted.
const NONCE_KEEP_MS: i64 = 900_000;
/// How long an alarm waits while this deployment may not write.
const CLOSED_MS: i64 = 5_000;
const GATEWAY_SCHEMA: &str = "
CREATE TABLE gateway_meta (k TEXT PRIMARY KEY, v TEXT NOT NULL) STRICT;
CREATE TABLE system_nonce (nonce TEXT PRIMARY KEY, at_ms INTEGER NOT NULL) STRICT;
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

/// Why a request was refused before any hold: the plan's own stream or rate limit, or
/// M4's policy (aef129d `access::policy::Refusal`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Streams,
    Rate,
    Policy(policy::Refusal),
}

impl Refusal {
    /// The wire's `reason`: `streams`, `rate`, or M4's own name for its refusal.
    pub fn reason(self) -> String {
        match self {
            Refusal::Streams => "streams".to_owned(),
            Refusal::Rate => "rate".to_owned(),
            Refusal::Policy(r) => policy_name(r),
        }
    }

    fn policy(self) -> Option<policy::Refusal> {
        match self {
            Refusal::Policy(r) => Some(r),
            _ => None,
        }
    }
}

/// M4's serde tag for `r`, e.g. `burst_no_capacity`.
pub fn policy_name(r: policy::Refusal) -> String {
    serde_json::to_value(r)
        .ok()
        .and_then(|v| v["refusal"].as_str().map(str::to_owned))
        .unwrap_or_default()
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
    /// Both limits are Gannet's own for a prompt, so usage past either is never charged.
    #[serde(default)]
    pub measured: bool,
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
        reason: String,
        /// M4's refusal as M4 serializes it; absent for the plan's own limits.
        refusal: Option<policy::Refusal>,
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
    pub model: String,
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
    Completed {
        attempt: String,
        model: String,
        usage: Usage,
    },
    /// Every attempt: the supplier confirms it never started work.
    NotStarted,
    /// Every attempt that started: the supplier confirms it stopped, without a final usage
    /// record. The job ends; its money stays pending.
    Ended,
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
    pub model: String,
    pub attempts: Vec<AttemptView>,
}

#[derive(Debug)]
pub enum Fail {
    Access(AccessError),
    Ledger(LedgerError),
    Http(u16, &'static str),
    Json(serde_json::Error),
    Worker(worker::Error),
}

impl From<AccessError> for Fail {
    fn from(e: AccessError) -> Fail {
        Fail::Access(e)
    }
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
            Fail::Access(e) => {
                let (status, code) = match &e {
                    AccessError::Unauthenticated => (401, "unauthenticated"),
                    AccessError::NotFound => (404, "not_found"),
                    AccessError::Forbidden => (403, "forbidden"),
                    AccessError::MemberCapReached {
                        cap,
                        spent,
                        required,
                    } => {
                        return json(
                            403,
                            &serde_json::json!({
                                "error": "member_cap_reached",
                                "detail": e.to_string(),
                                "cap": cap,
                                "spent": spent,
                                "required": required,
                            }),
                        );
                    }
                    AccessError::AccountCapReached => (403, "account_cap_reached"),
                    AccessError::Refused(r) => {
                        return json(
                            429,
                            &serde_json::json!({ "error": policy_name(*r), "refusal": r }),
                        );
                    }
                    AccessError::LastOwner => (409, "last_owner"),
                    AccessError::Conflict => (409, "conflict"),
                    _ => (500, "access"),
                };
                (status, code, e.to_string())
            }
            Fail::Http(status, code) => (status, code, String::new()),
            Fail::Ledger(e) => {
                let (status, code) = match e {
                    LedgerError::Conflict => (409, "conflict"),
                    LedgerError::Resolved => (409, "resolved"),
                    LedgerError::UnknownRequest => (404, "unknown_request"),
                    LedgerError::UsageExceedsHold => (422, "usage_exceeds_hold"),
                    LedgerError::Overflow => (422, "overflow"),
                    LedgerError::UnsafeInteger => (422, "unsafe_integer"),
                    LedgerError::BillingReconciliation => (409, "billing_reconciliation"),
                    LedgerError::BooksDiffer => (409, "books_differ"),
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

fn stored(sql: &SqlStorage) -> Result<bool, Fail> {
    writer::exists(sql, "type = 'table' AND name = 'gateway_meta'")
}

/// Whether the Worker from before billing may serve this account.
fn check_downgrade(
    sql: &SqlStorage,
    account: &AccountId,
    ledger: &Ledger,
    now: i64,
) -> Result<(), Fail> {
    if !computers::guarded(sql, account, ledger, now)? {
        return Err(Fail::Http(409, "computers_require_recovery"));
    }
    if !access::guarded(sql)? {
        return Err(Fail::Http(409, "unsafe_downgrade"));
    }
    billing::check_downgrade(sql)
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
    /// The claim of this object on its store. Zero until the store is open.
    claim: Cell<i64>,
}

impl DurableObject for Account {
    fn new(state: State, env: Env) -> Self {
        Account {
            state,
            env,
            claim: Cell::new(0),
        }
    }

    async fn fetch(&self, mut req: Request) -> worker::Result<Response> {
        let url = req.url()?;
        let account = req.headers().get("x-gannet-account")?.unwrap_or_default();
        let token = req.headers().get("authorization")?;
        let body = req.text().await?;
        let result = match AccountId::parse(account) {
            Err(_) => Err(Fail::Http(400, "invalid_account")),
            Ok(account) => self.handle(&url, &account, token.as_deref(), &body).await,
        };
        result.or_else(Fail::into_response)
    }

    async fn alarm(&self) -> worker::Result<Response> {
        let next = match self.open(false).await {
            Ok(true) => match self.recover_expired() {
                // Nothing is written from a wrong balance. The alarm waits until the rows agree.
                Err(Fail::Ledger(LedgerError::BooksDiffer)) => Ok(Some(self.now() + CLOSED_MS)),
                next => next,
            },
            Ok(false) => Ok(None),
            // The work waits for the deployment that may write, so the alarm has to stay set.
            Err(_) => Ok(Some(self.now() + CLOSED_MS)),
        }
        .map_err(|_| worker::Error::RustError("account recovery failed".into()))?;
        if let Some(at) = next {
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
        controlled_clock(&self.env)
    }

    fn tx<T: 'static>(&self, f: impl FnOnce() -> Result<T, Fail> + 'static) -> Result<T, Fail> {
        writer::change(&self.state, self.claim.get(), f)
    }

    /// Makes this object the writer of its store and tells whether there is one. Only `create` may
    /// start a new one. A call for an unknown account leaves nothing behind.
    async fn open(&self, create: bool) -> Result<bool, Fail> {
        let sql = self.sql();
        if self.claim.get() != 0 {
            // A read needs the claim too. Another writer, a closure or a release may have ended it.
            writer::check(&sql, self.claim.get())?;
            return Ok(true);
        }
        if stored(&sql)? {
            if billing::load(&sql)?.is_some() && !crate::synthetic(&self.env) {
                return Err(Fail::Http(503, "sandbox_required"));
            }
        } else if !create {
            return Ok(false);
        }
        let grant = writer::admit(&self.state, &self.env, "ACCOUNT", stored(&sql)?).await?;
        let claim = transaction(&self.state, move || {
            let stored = stored(&sql)?;
            let differs = |against: writer::Against| billing::differs(&sql, &against);
            writer::claim(&sql, &grant, stored, writer::ACCOUNT, differs, || {
                if !stored {
                    let access_schema = access::schema();
                    for part in [M1_SCHEMA, &access_schema, GATEWAY_SCHEMA] {
                        for stmt in statements(part) {
                            sql.exec(stmt, None)?;
                        }
                    }
                    sql.exec(
                        "INSERT INTO gateway_meta (k, v) VALUES ('schema', ?1)",
                        vec![SCHEMA_VERSION.into()],
                    )?;
                    billing::count(&sql)?;
                }
                access::upgrade(&sql)
            })
        })?;
        self.claim.set(claim);
        Ok(true)
    }

    /// Closes the account to every Worker and tells what it holds. An object without an account has
    /// nothing to close, but it keeps the number, so that the registry can account for it.
    fn close(&self, order: writer::Order) -> Result<Response, Fail> {
        let sql = self.sql();
        let closed = transaction(&self.state, move || {
            let stored = stored(&sql)?;
            let layout = || {
                if stored {
                    access::upgrade(&sql)?;
                    billing::count(&sql)?;
                }
                Ok(stored)
            };
            let books = || billing::books(&sql);
            writer::close(&sql, &order, stored, writer::ACCOUNT, layout, books)
        })?;
        Ok(json(200, &closed)?)
    }

    /// Reads the rows of the account again and closes it if they disagree with its admission.
    fn verify(&self, admission: writer::Admission) -> Result<Response, Fail> {
        let sql = self.sql();
        let verdict = transaction(&self.state, move || {
            let differs = |against: writer::Against| billing::differs(&sql, &against);
            writer::verify(&sql, &admission, stored(&sql)?, differs)
        })?;
        Ok(json(200, &verdict)?)
    }

    /// Gives the account back to the Worker from before billing, if that one can read it.
    fn release(&self, term: i64, now: i64) -> Result<Response, Fail> {
        writer::release(&self.state, term, move |sql| {
            if !stored(sql)? {
                return Ok(());
            }
            let rows: Vec<NameRow> = sql
                .exec("SELECT account AS name FROM access_account", None)?
                .to_array()?;
            if let Some(NameRow { name }) = rows.into_iter().next() {
                let account =
                    AccountId::parse(name).map_err(|_| Fail::Http(503, "schema_mismatch"))?;
                check_downgrade(sql, &account, &Ledger::open(sql, &account, now)?, now)?;
            }
            Ok(())
        })?;
        Ok(json(200, &())?)
    }

    /// Whether a system `create` has bound this object to `account`. Never writes to an unknown one.
    async fn created(&self, account: &AccountId) -> Result<bool, Fail> {
        if !self.open(false).await? {
            return Ok(false);
        }
        let rows: Vec<NameRow> = self
            .sql()
            .exec("SELECT account AS name FROM access_account", None)?
            .to_array()?;
        Ok(rows.first().is_some_and(|r| r.name == account.as_str()))
    }

    /// Records a verified system call's nonce once. Only `create` may reach an object
    /// that no account owns yet.
    async fn nonce(&self, account: &AccountId, body: &str, now: i64) -> Result<Response, Fail> {
        #[derive(Deserialize)]
        struct In {
            nonce: String,
            op: String,
        }
        let input: In = serde_json::from_str(body)?;
        if input.op != "create" && !self.created(account).await? {
            return Err(Fail::Http(404, "unknown_account"));
        }
        self.open(true).await?;
        let sql = self.sql();
        self.tx(move || remember_nonce(&sql, &input.nonce, now))?;
        Ok(json(200, &serde_json::json!({}))?)
    }

    async fn create(&self, account: &AccountId, body: &str, now: i64) -> Result<Response, Fail> {
        #[derive(Deserialize)]
        struct In {
            kind: AccountKind,
            owner: UserId,
            name: String,
        }
        let input: In = serde_json::from_str(body)?;
        let name = DisplayName::parse(input.name).map_err(|_| Fail::Http(400, "invalid_name"))?;
        self.open(true).await?;
        let sql = self.sql();
        let id = account.clone();
        self.tx(move || {
            Ledger::open(&sql, &id, now)?;
            access::create(&sql, now, &id, input.kind, &input.owner, &name)
        })?;
        Ok(json(200, &serde_json::json!({ "account": account }))?)
    }

    async fn handle(
        &self,
        url: &worker::Url,
        account: &AccountId,
        token: Option<&str>,
        body: &str,
    ) -> Result<Response, Fail> {
        let op = url.path().trim_start_matches('/');
        let now = self.now();
        match op {
            // Only the registry of terms calls these. They have no system or bearer route.
            op if op.starts_with("term/") => {
                return writer::obey(&self.state, &self.claim, || match op {
                    "term/fence" => {
                        writer::fence(&self.state, serde_json::from_str(body)?)?;
                        Ok(json(200, &())?)
                    }
                    "term/close" => self.close(serde_json::from_str(body)?),
                    "term/verify" => self.verify(serde_json::from_str(body)?),
                    "term/release" => self.release(serde_json::from_str(body)?, now),
                    _ => Err(Fail::Http(404, "unknown_op")),
                });
            }
            "nonce" => return self.nonce(account, body, now).await,
            "create" => return self.create(account, body, now).await,
            _ => {}
        }
        if !self.created(account).await? {
            return Err(match token {
                Some(_) => AccessError::Unauthenticated.into(),
                None => Fail::Http(404, "unknown_account"),
            });
        }
        let sql = self.sql();
        let ledger = Ledger::open(&sql, account, now)?;
        let lease_ms = self.lease_ms();
        let id = account.clone();
        // Who calls. A key operation asks this before it reads anything else, its own input included. One that
        // writes checks the key again in its transaction.
        let caller = || -> Result<(ApiKey, access::Member), Fail> {
            let token = token
                .and_then(|t| t.strip_prefix("Bearer "))
                .ok_or(AccessError::Unauthenticated)?;
            let key = ApiKey::parse(token)?;
            let (member, _) = access::authenticate(&sql, &id, &key)?;
            Ok((key, member))
        };
        match op {
            "computers/view" | "computers/act" | "computers/control"
                if crate::synthetic(&self.env) =>
            {
                let op = match op {
                    "computers/control" => computers::Operation::Control(
                        serde_json::from_str(body)?,
                        self.controlled_clock(),
                    ),
                    _ => {
                        let (key, _) = caller()?;
                        let command = (op == "computers/act")
                            .then(|| serde_json::from_str(body))
                            .transpose()?;
                        computers::Operation::User(key, command, computers::Bound::parse(url)?)
                    }
                };
                // Arm before the transaction so a lost response cannot strand a new lease.
                if let computers::Operation::User(_, Some(_), _) = op {
                    self.arm(now + 1000).await?;
                }
                let now = self.now();
                let (view, next) =
                    self.tx(move || computers::handle(&sql, &ledger, &id, now, op))?;
                if let Some(at) = next {
                    self.arm(at).await?;
                }
                Ok(json(200, &view)?)
            }
            // ---- key operations: authenticated in the same transaction as their reads and writes
            "reserve" => {
                let (key, _) = caller()?;
                let input: ReserveIn = serde_json::from_str(body)?;
                let window_now = match (self.controlled_clock(), input.window_now_ms) {
                    (true, Some(t)) => t,
                    _ => now,
                };
                let reserved = self.tx(move || {
                    reserve(
                        &sql,
                        &ledger,
                        &id,
                        &key,
                        input,
                        window_now,
                        now,
                        now + lease_ms,
                    )
                })?;
                if let Reserved::Held { .. } = reserved {
                    self.arm(now + lease_ms).await?;
                }
                Ok(json(200, &reserved)?)
            }
            op if op.starts_with("web/") => {
                let op = op.to_owned();
                let input: crate::web::Input = serde_json::from_str(body)?;
                self.tx(move || crate::web::handle(&sql, &ledger, now, &id, &op, input))
            }
            "receipts" => {
                let (_, reader) = caller()?;
                let input: RequestRef = serde_json::from_str(body)?;
                crate::web::receipts(&sql, &ledger, &id, &reader, &input.request)
            }
            "status" => {
                let (_, reader) = caller()?;
                let input: RequestRef = serde_json::from_str(body)?;
                if !access::may_read(&sql, &reader, &input.request)? {
                    return Err(Fail::Http(404, "unknown_request"));
                }
                Ok(json(200, &status(&sql, &ledger, now, &input.request)?)?)
            }
            "cancel" => {
                let (key, _) = caller()?;
                let input: RequestRef = serde_json::from_str(body)?;
                let status = self.tx(move || {
                    let (reader, _) = access::authenticate(&sql, &id, &key)?;
                    if !access::may_read(&sql, &reader, &input.request)? {
                        return Err(Fail::Http(404, "unknown_request"));
                    }
                    sql.exec(
                        "UPDATE request SET cancel_requested = 1 WHERE request = ?1 AND state = 'active'",
                        vec![input.request.as_str().into()],
                    )?;
                    status(&sql, &ledger, now, &input.request)
                })?;
                Ok(json(200, &status)?)
            }
            "balance" => {
                let (_, reader) = caller()?;
                Ok(json(
                    200,
                    &billing::shown(&sql, &ledger, now, reader.role)?,
                )?)
            }
            "ledger/hold" => {
                // M4's `Account::hold` for the M1 vectors: authorize, cap, hold, record spend.
                #[derive(Deserialize)]
                struct In {
                    request: RequestKey,
                    item: Item,
                    max: Amount,
                }
                let (key, _) = caller()?;
                let input: In = serde_json::from_str(body)?;
                let receipt = self.tx(move || {
                    let hold = Hold {
                        price_version: PRICE_VERSION.into(),
                        item: input.item,
                        max: input.max,
                        surcharge: Amount::ZERO,
                    };
                    let (holder, prior) =
                        access::admit(&sql, &id, &key, &input.request, &hold.item)?;
                    if computers::owns(&sql, &input.request)? {
                        return Err(AccessError::Conflict.into());
                    }
                    let fingerprint =
                        access::fingerprint(&holder, &hold.price_version, &hold.item, hold.max);
                    match prior.as_deref() {
                        Some(f) if f != fingerprint => return Err(AccessError::Conflict.into()),
                        Some(_) => {}
                        None => {
                            policy::job(holder.jobs, access::running(&sql, &holder.user)?)
                                .map_err(AccessError::from)?;
                            access::caps(&sql, now, &holder, hold.max)?
                        }
                    }
                    let receipt = ledger.hold(&input.request, &hold)?;
                    let receipts = ledger.receipts(&input.request)?;
                    match prior {
                        None => access::reserved(
                            &sql,
                            now,
                            &holder,
                            key.id(),
                            &input.request,
                            &fingerprint,
                            &receipts,
                        )?,
                        Some(_) => access::sync(&sql, now, &input.request, &receipts)?,
                    }
                    Ok(receipt)
                })?;
                Ok(json(receipt_status(&receipt), &receipt)?)
            }
            // ---- system operations: the Worker verified the caller's signature and nonce
            "billing/owner" | "billing/preflight" if crate::synthetic(&self.env) => {
                let command: Owner = from_wire(body.as_bytes())
                    .map_err(|_| Fail::Http(400, "invalid_billing_request"))?;
                let at = billing::clock(now, self.controlled_clock(), command.clock_ms)?;
                let preflight = op == "billing/preflight";
                let view = self.tx(move || {
                    access::billing_owner(&sql, &command.by, &command.generation)?;
                    let reference = command.action.key().map(|key| format!("owner {key}"));
                    billing::apply(&sql, &ledger, id, at, preflight, reference, |book, ctx| {
                        book.owner(ctx, command)
                    })
                })?;
                Ok(json(200, &view)?)
            }
            "billing/stripe-link" if crate::synthetic(&self.env) => {
                let link: StripeLink = from_wire(body.as_bytes())
                    .map_err(|_| Fail::Http(400, "invalid_stripe_link"))?;
                crate::stripe::check_route(&self.env, &link)?;
                let view = self.tx(move || {
                    let reference = Some(format!("stripe {}", link.invoice));
                    billing::apply(&sql, &ledger, id, now, false, reference, |book, ctx| {
                        book.register_stripe(ctx, link)
                    })
                })?;
                Ok(json(200, &view)?)
            }
            // These two operations have no system or bearer route. Only the
            // receiver can read a registration or supply a verified delivery.
            "stripe/link" if crate::synthetic(&self.env) => {
                let key: String = from_wire(body.as_bytes())?;
                let link = self.tx(move || {
                    billing::load(&sql)?
                        .and_then(|b| {
                            let (link, paid) = b.stripe_purchase(&key)?;
                            let (unpaid, since) = (b.stripe_unpaid(&key), b.stripe_returns(&key)?);
                            let (refunds, reread, failures) = (
                                b.stripe_refunds(&key)?,
                                b.has_open_refund(&key),
                                b.stripe_failures(&key),
                            );
                            Some((link, paid, unpaid, since, refunds, reread, failures))
                        })
                        .ok_or(Fail::Http(409, "unlinked_purchase"))
                })?;
                Ok(json(200, &link)?)
            }
            "stripe/apply" if crate::synthetic(&self.env) => {
                let (link, event, read): (StripeLink, Option<Notification>, ChargeRead) =
                    from_wire(body.as_bytes())?;
                let (view, refused) = self.tx(move || {
                    let reference = match &event {
                        Some(event) => format!("event {}", event.delivery),
                        None => format!("charge {}", link.charge),
                    };
                    let mut refused = None;
                    let view = billing::apply(
                        &sql,
                        &ledger,
                        id,
                        now,
                        false,
                        Some(reference),
                        |book, ctx| {
                            let (view, error) = book.notify_stripe(ctx, &link, event, &read)?;
                            refused = error;
                            Ok(view)
                        },
                    )?;
                    Ok((view, refused))
                })?;
                // A new return is stored even when its event is refused. The refusal
                // still has to reach the processor, so that it repeats the delivery.
                if let Some(error) = refused {
                    return Err(Fail::Http(409, error.code()));
                }
                Ok(json(200, &view)?)
            }
            "billing/event" if crate::synthetic(&self.env) => {
                let event: Notification = from_wire(body.as_bytes())
                    .map_err(|_| Fail::Http(400, "invalid_billing_request"))?;
                if event.account != id {
                    return Err(Fail::Http(409, "wrong_account"));
                }
                let at = billing::clock(now, self.controlled_clock(), event.clock_ms)?;
                let view = self.tx(move || {
                    let reference = Some(format!("event {}", event.delivery));
                    billing::apply(&sql, &ledger, id, at, false, reference, |book, ctx| {
                        book.notify(ctx, event)
                    })
                })?;
                Ok(json(200, &view)?)
            }
            "billing/stock" if crate::synthetic(&self.env) => {
                let stock =
                    self.tx(move || Ok(billing::load(&sql)?.unwrap_or_default().stock()))?;
                Ok(json(200, &stock)?)
            }
            // Only the seat pool calls this. It has no system or bearer route.
            "billing/close-checkout" if crate::synthetic(&self.env) => {
                let (attempt, revision): (u64, u64) = from_wire(body.as_bytes())?;
                let view = self.tx(move || {
                    let reference = Some(format!("seats {attempt}"));
                    billing::apply(&sql, &ledger, id, now, false, reference, |book, ctx| {
                        book.close_checkout(ctx, revision)
                    })
                })?;
                Ok(json(200, &view.stock)?)
            }
            "billing/report" if crate::synthetic(&self.env) => {
                let report = self.tx(move || {
                    billing::load(&sql)?
                        .unwrap_or_default()
                        .report()
                        .map_err(|e| Fail::Http(409, e.code()))
                })?;
                Ok(json(200, &report)?)
            }
            "members/add" => {
                #[derive(Deserialize)]
                struct In {
                    by: UserId,
                    user: UserId,
                    role: Role,
                }
                let input: In = serde_json::from_str(body)?;
                self.tx(move || access::add_member(&sql, now, &input.by, &input.user, input.role))?;
                Ok(json(200, &serde_json::json!({}))?)
            }
            "members/remove" => {
                #[derive(Deserialize)]
                struct In {
                    by: UserId,
                    user: UserId,
                }
                let input: In = serde_json::from_str(body)?;
                self.tx(move || access::remove_member(&sql, now, &input.by, &input.user))?;
                Ok(json(200, &serde_json::json!({}))?)
            }
            "members/burst" => {
                #[derive(Deserialize)]
                struct In {
                    by: UserId,
                    user: UserId,
                    granted: bool,
                }
                let input: In = serde_json::from_str(body)?;
                self.tx(move || {
                    access::set_member_burst(&sql, now, &input.by, &input.user, input.granted)
                })?;
                Ok(json(200, &serde_json::json!({}))?)
            }
            "members/jobs" => {
                #[derive(Deserialize)]
                struct In {
                    by: UserId,
                    user: UserId,
                    jobs: Option<u32>,
                }
                let input: In = serde_json::from_str(body)?;
                self.tx(move || {
                    access::set_member_jobs(&sql, now, &input.by, &input.user, input.jobs)
                })?;
                Ok(json(200, &serde_json::json!({}))?)
            }
            "downgrade/check" => {
                check_downgrade(&sql, &id, &ledger, now)?;
                Ok(json(200, &serde_json::json!({ "guarded": true }))?)
            }
            "caps/member" => {
                #[derive(Deserialize)]
                struct In {
                    by: UserId,
                    user: UserId,
                    cap: Option<Amount>,
                }
                let input: In = serde_json::from_str(body)?;
                self.tx(move || {
                    access::set_member_cap(&sql, now, &input.by, &input.user, input.cap)
                })?;
                Ok(json(200, &serde_json::json!({}))?)
            }
            "caps/account" => {
                #[derive(Deserialize)]
                struct In {
                    by: UserId,
                    cap: Option<Amount>,
                }
                let input: In = serde_json::from_str(body)?;
                self.tx(move || access::set_account_cap(&sql, now, &id, &input.by, input.cap))?;
                Ok(json(200, &serde_json::json!({}))?)
            }
            "keys/issue" | "keys/rotate" => {
                #[derive(Deserialize)]
                struct In {
                    by: UserId,
                    scope: Option<Scope>,
                    key: Option<String>,
                }
                let input: In = serde_json::from_str(body)?;
                let rotate = op == "keys/rotate";
                let issued = self.tx(move || {
                    let issued = match (rotate, input.scope, input.key) {
                        (false, Some(scope), None) => {
                            access::issue_key(&sql, now, &id, &input.by, scope)?
                        }
                        (true, None, Some(key)) => {
                            let key = KeyId::parse(&key).map_err(|_| AccessError::NotFound)?;
                            access::rotate_key(&sql, now, &id, &input.by, &key)?
                        }
                        _ => return Err(Fail::Http(400, "invalid_request")),
                    };
                    Ok(serde_json::json!({
                        "id": issued.id,
                        "scope": issued.scope,
                        "token": issued.token.expose(),
                    }))
                })?;
                Ok(json(200, &issued)?)
            }
            "keys/revoke" => {
                #[derive(Deserialize)]
                struct In {
                    by: UserId,
                    key: String,
                }
                let input: In = serde_json::from_str(body)?;
                let key = KeyId::parse(&input.key).map_err(|_| AccessError::NotFound)?;
                self.tx(move || access::revoke_key(&sql, now, &input.by, &key))?;
                Ok(json(200, &serde_json::json!({}))?)
            }
            "recover" => {
                #[derive(Deserialize)]
                struct In {
                    user: UserId,
                }
                let input: In = serde_json::from_str(body)?;
                self.tx(move || access::recover(&sql, now, &input.user))?;
                Ok(json(200, &serde_json::json!({}))?)
            }
            "spend" => {
                #[derive(Deserialize)]
                struct In {
                    by: UserId,
                }
                let input: In = serde_json::from_str(body)?;
                Ok(json(200, &access::spend(&sql, now, &input.by)?)?)
            }
            "ledger/credit" => {
                #[derive(Deserialize)]
                struct In {
                    event: EventKey,
                    credit: Credit,
                }
                let input: In = serde_json::from_str(body)?;
                let balance = self.tx(move || {
                    billing::require_unmanaged(&sql)?;
                    Ok(ledger.credit(&input.event, &input.credit)?)
                })?;
                Ok(json(200, &balance)?)
            }
            "ledger/settle" => {
                #[derive(Deserialize)]
                struct In {
                    request: RequestKey,
                    event: EventKey,
                    usage: Usage,
                }
                let input: In = serde_json::from_str(body)?;
                let receipt = self.tx(move || {
                    if computers::owns(&sql, &input.request)? {
                        return Err(Fail::Http(409, "computer_request"));
                    }
                    if request_row(&sql, &input.request)?.is_some() {
                        return Err(Fail::Http(409, "chat_request"));
                    }
                    let receipt =
                        ledger.settle(&input.request, &input.event, &input.usage, Band::Base)?;
                    spend_sync(&sql, &ledger, &input.request, now)?;
                    Ok(receipt)
                })?;
                Ok(json(200, &receipt)?)
            }
            "ledger/release" => {
                #[derive(Deserialize)]
                struct In {
                    request: RequestKey,
                    event: EventKey,
                }
                let input: In = serde_json::from_str(body)?;
                let receipt = self.tx(move || {
                    if computers::owns(&sql, &input.request)? {
                        return Err(Fail::Http(409, "computer_request"));
                    }
                    if request_row(&sql, &input.request)?.is_some() {
                        return Err(Fail::Http(409, "chat_request"));
                    }
                    let receipt = ledger.release(
                        &input.request,
                        &input.event,
                        ReleaseReason::NotDispatched,
                    )?;
                    spend_sync(&sql, &ledger, &input.request, now)?;
                    Ok(receipt)
                })?;
                Ok(json(200, &receipt)?)
            }
            "ledger/receipt" => {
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
            "ledger/state" => Ok(json(200, &self.dump(&ledger)?)?),
            "probe/int" => {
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
            "probe/sequence" => {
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
            "plan" => {
                let plan: Plan = serde_json::from_str(body)?;
                let limits = plan.limits().ok_or(Fail::Http(400, "unknown_plan"))?;
                self.tx(move || {
                    billing::require_unmanaged(&sql)?;
                    set_plan(&sql, &plan)
                })?;
                Ok(json(200, &limits)?)
            }
            "leases/recover" => {
                self.recover_expired()?;
                Ok(json(200, &serde_json::json!({}))?)
            }
            "reconcile/pending" => {
                #[derive(Deserialize)]
                struct PendingRow {
                    request: String,
                    model: String,
                }
                let rows: Vec<PendingRow> = sql
                    .exec(
                        "SELECT request, model FROM request WHERE state = 'pending' ORDER BY request",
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
                            model: r.model,
                            request,
                        })
                    })
                    .collect::<Result<Vec<_>, Fail>>()?;
                Ok(json(200, &items)?)
            }
            "reconcile/apply" => {
                let input: ReconcileIn = serde_json::from_str(body)?;
                let out = self.tx(move || reconcile(&sql, &ledger, input, now))?;
                Ok(json(200, &out)?)
            }
            // ---- lease operations: only the chat path that won the reserve holds the epoch
            "attempt" => {
                let input: AttemptIn = serde_json::from_str(body)?;
                self.tx(move || {
                    let row = live(&sql, &input.request, input.epoch, now)?;
                    // Cancellation and admission serialize here, including on failover.
                    if row.cancel_requested != 0 {
                        return release_unstarted(&sql, &ledger, &input.request, now, true);
                    }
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
                    Ok(json(200, &serde_json::json!({ "attempt": attempt }))?)
                })
            }
            "attempt/refused" => {
                let input: AttemptRef = serde_json::from_str(body)?;
                self.tx(move || {
                    live(&sql, &input.request, input.epoch, now)?;
                    set_outcome(&sql, &input.attempt, "refused")
                })?;
                Ok(json(200, &serde_json::json!({}))?)
            }
            "release" => {
                let input: Lease = serde_json::from_str(body)?;
                self.tx(move || {
                    let row = live(&sql, &input.request, input.epoch, now)?;
                    let cancelled = row.cancel_requested != 0;
                    release_unstarted(&sql, &ledger, &input.request, now, cancelled)
                })
            }
            "renew" => {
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
            "settle" => {
                let input: SettleIn = serde_json::from_str(body)?;
                let receipt = self.tx(move || {
                    let row = request_row(&sql, &input.request)?
                        .ok_or(Fail::Http(404, "unknown_request"))?;
                    if input.model != row.model {
                        return Err(Fail::Http(409, "model_mismatch"));
                    }
                    let settle_event = event("settle", &input.request);
                    let replay =
                        row.state == ReqState::Settled.as_str() && row.lease_epoch == input.epoch;
                    if !replay {
                        live(&sql, &input.request, input.epoch, now)?;
                        // The cancel was answered first, so this stream may not settle. Reconciliation
                        // still may, from the supplier's record.
                        if row.cancel_requested != 0 {
                            return Err(Fail::Http(409, "cancelled"));
                        }
                        within_limit(&sql, &input.request, &input.usage)?;
                    }
                    let expected = if replay { "completed" } else { "dispatched" };
                    if !attempts(&sql, &input.request)?
                        .iter()
                        .any(|a| a.attempt == input.attempt && a.outcome == expected)
                    {
                        return Err(Fail::Http(409, "unknown_attempt"));
                    }
                    let receipt = ledger.settle(
                        &input.request,
                        &settle_event,
                        &input.usage,
                        band_of(&row)?,
                    )?;
                    if replay {
                        return Ok(receipt);
                    }
                    set_outcome(&sql, &input.attempt, "completed")?;
                    set_state(&sql, &input.request, ReqState::Settled, None)?;
                    spend_sync(&sql, &ledger, &input.request, now)?;
                    Ok(receipt)
                })?;
                Ok(json(200, &receipt)?)
            }
            "abandon" => {
                let input: AbandonIn = serde_json::from_str(body)?;
                let status = self.tx(move || {
                    let row = request_row(&sql, &input.request)?.ok_or(Fail::Http(404, "unknown_request"))?;
                    if row.state == ReqState::Active.as_str() && row.lease_epoch == input.epoch {
                        // A client that cancels and then hangs up has cancelled. Every other cause says
                        // something about the supplier that a cancel does not change.
                        let cause = match input.cause {
                            PendingCause::ClientGone if row.cancel_requested != 0 => PendingCause::Cancelled,
                            cause => cause,
                        };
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
                        to_pending(&sql, &ledger, &input.request, cause, now)?;
                    }
                    status(&sql, &ledger, now, &input.request)
                })?;
                Ok(json(200, &status)?)
            }
            _ => Err(Fail::Http(404, "no_route")),
        }
    }

    /// The alarm and a stale renewal both land here. A lease past its expiry with no
    /// dispatched attempt releases; any dispatched attempt makes it pending.
    fn recover_expired(&self) -> Result<Option<i64>, Fail> {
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
        let synthetic = crate::synthetic(&self.env);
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
                    spend_sync(&sql, &ledger, &request, now)?;
                } else {
                    sql.exec(
                        "UPDATE attempt SET outcome = 'uncertain' WHERE request = ?1 AND outcome = 'dispatched'",
                        vec![request.as_str().into()],
                    )?;
                    to_pending(&sql, &ledger, &request, PendingCause::LeaseExpired, now)?;
                }
            }
            let next: Vec<OptIntRow> = sql
                .exec(
                    "SELECT CAST(MIN(lease_expires_ms) AS TEXT) AS v FROM request WHERE state = 'active'",
                    None,
                )?
                .to_array()?;
            let computer = if synthetic { computers::recover(&sql, &ledger, &account, now)? } else { None };
            Ok(next.into_iter().filter_map(|r|r.v).chain(computer).min())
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

/// Whether the synthetic run's controlled clock may stand in for the real one.
pub fn controlled_clock(env: &Env) -> bool {
    env.var("CLOCK")
        .map(|v| v.to_string() == "controlled")
        .unwrap_or(false)
}

/// Runs `f` inside `ctx.storage.transactionSync`: an `Err` rolls every write back.
pub fn transaction<T: 'static>(
    state: &State,
    f: impl FnOnce() -> Result<T, Fail> + 'static,
) -> Result<T, Fail> {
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
    let handle = state.storage();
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

/// Accepts a verified system call's nonce once in `NONCE_KEEP_MS`.
pub fn remember_nonce(sql: &SqlStorage, nonce: &str, now: i64) -> Result<(), Fail> {
    sql.exec(
        "DELETE FROM system_nonce WHERE at_ms < ?1",
        vec![int(now - NONCE_KEEP_MS)],
    )?;
    let seen: Vec<NameRow> = sql
        .exec(
            "SELECT nonce AS name FROM system_nonce WHERE nonce = ?1",
            vec![nonce.into()],
        )?
        .to_array()?;
    if !seen.is_empty() {
        return Err(Fail::Http(401, "replayed"));
    }
    sql.exec(
        "INSERT INTO system_nonce (nonce, at_ms) VALUES (?1, ?2)",
        vec![nonce.into(), int(now)],
    )?;
    Ok(())
}

/// A wallet can pay part or all of the base. Recover the premium from the
/// original settlement at its pinned catalog and band, including older rows.
fn settled_premium(receipt: Receipt, band: Band) -> Result<Amount, LedgerError> {
    use gannet_core::catalog::Meter;

    let Status::Settled { lines, charged, .. } = receipt.status else {
        return Err(LedgerError::Invariant);
    };
    let catalog = Catalog::for_version(&receipt.price_version).ok_or(LedgerError::Invariant)?;
    let (mut input, mut output, mut cached) = (0, 0, 0);
    for line in &lines {
        let quantity = line.quantity.get();
        match line.meter {
            Meter::InputTokens => input = quantity,
            Meter::OutputTokens => output = quantity,
            Meter::CachedTokens => cached = quantity,
            Meter::MachineSeconds => return Err(LedgerError::Invariant),
        }
    }
    let usage = Usage::Tokens {
        input,
        output,
        cached,
    };
    let (billed, base) = limits::price(catalog, &receipt.item, &usage, band)?;
    let total = limits::total(&lines)?;
    if billed != lines || total != charged.total {
        return Err(LedgerError::Invariant);
    }
    total.checked_sub(base).ok_or(LedgerError::Invariant)
}

fn burst_used(sql: &SqlStorage, account: &AccountId) -> Result<Amount, Fail> {
    #[derive(Deserialize)]
    struct Burst {
        request: RequestKey,
        model: String,
        state: String,
        band: String,
        #[serde(deserialize_with = "exact::de")]
        reserved: i64,
        receipt: Option<String>,
    }
    // Both live settlement and reconciliation resolve the same hold. A missing
    // settlement must fail closed instead of disappearing from an inner join.
    let rows: Vec<Burst> = sql
        .exec(
            "SELECT r.request, r.model, r.state, r.band, CAST(r.surcharge_max AS TEXT) AS reserved,
                    e.receipt
             FROM request r LEFT JOIN entry h ON h.event_key = r.request AND h.kind = 'hold'
             LEFT JOIN entry e ON e.hold_seq = h.seq AND e.kind IN ('settle','release')
             WHERE r.band != '1.00' AND r.state != 'released'",
            None,
        )?
        .to_array()?;
    let mut used = computers::premium(sql, account)?;
    for row in rows {
        let max = u64::try_from(row.reserved).map_err(|_| LedgerError::Invariant)?;
        let premium = match row.receipt {
            Some(json) if row.state == "settled" => {
                let receipt: Receipt =
                    serde_json::from_str(&json).map_err(|_| LedgerError::Invariant)?;
                if &receipt.account != account
                    || receipt.request != row.request
                    || !matches!(&receipt.item, Item::Model { model } if model == &row.model)
                {
                    return Err(LedgerError::Invariant.into());
                }
                let band = Band::parse(&row.band).ok_or(LedgerError::Invariant)?;
                settled_premium(receipt, band)?
            }
            None if row.state != "settled" => Amount::from_pico(max).map_err(LedgerError::from)?,
            _ => return Err(LedgerError::Invariant.into()),
        };
        if premium.pico() > max {
            return Err(LedgerError::Invariant.into());
        }
        used = used.checked_add(premium).map_err(LedgerError::from)?;
    }
    Ok(used)
}

/// Authenticates the key and refuses another member's request key before anything
/// else; then the plan's limits, a burst's member permission, consent, wallet and cap
/// (M4's order), the member and account caps, and the ledger hold.
#[allow(clippy::too_many_arguments)]
fn reserve(
    sql: &SqlStorage,
    ledger: &Ledger,
    account: &AccountId,
    key: &ApiKey,
    input: ReserveIn,
    window_now: i64,
    now: i64,
    lease_expires: i64,
) -> Result<Reserved, Fail> {
    let item = Item::Model {
        model: input.model.clone(),
    };
    let (holder, prior) = access::admit(sql, account, key, &input.request, &item)?;
    if computers::owns(sql, &input.request)? {
        return Err(AccessError::Conflict.into());
    }
    if let Some(row) = request_row(sql, &input.request)? {
        if row.fingerprint != input.fingerprint {
            return Err(Fail::Http(409, "conflict"));
        }
        return Ok(Reserved::Known {
            state: parse_state(&row.state)?,
            receipts: ledger.receipts(&input.request)?,
        });
    }
    // A denial has no request row. Its hold carries the price of its own moment, so a repeat
    // must not be priced again or measured against the limits of now.
    if let Some(fingerprint) = denied_fingerprint(sql, &input.request)? {
        if fingerprint != input.fingerprint {
            return Err(Fail::Http(409, "conflict"));
        }
        let mut receipts = ledger.receipts(&input.request)?;
        let receipt = receipts.pop().ok_or(LedgerError::Invariant)?;
        return Ok(Reserved::Denied { receipt });
    }
    let plan = plan(sql)?;
    let limits = plan.limits().ok_or(Fail::Http(500, "unknown_plan"))?;
    let refused = |why: Refusal, retry_after_ms, band| {
        Ok(Reserved::Refused {
            reason: why.reason(),
            refusal: why.policy(),
            retry_after_ms,
            limits,
            band,
        })
    };
    if prior.is_none()
        && let Err(r) = policy::job(holder.jobs, access::running(sql, &holder.user)?)
    {
        return refused(Refusal::Policy(r), None, None);
    }
    // A stream keeps its slot until its end is confirmed, as a member's job does: a
    // pending stream may still run at the supplier.
    let streams: CountRow = sql
        .exec(
            "SELECT CAST(COUNT(*) AS TEXT) AS n, '0' AS tokens, NULL AS oldest FROM request r
             WHERE r.state = 'active' OR (r.state = 'pending'
               AND NOT EXISTS (SELECT 1 FROM spend s WHERE s.request = r.request AND s.ended = 1))",
            None,
        )?
        .one()?;
    if streams
        .n
        .checked_add(1)
        .ok_or(Fail::Http(422, "overflow"))?
        > to_i64(limits.streams)?
    {
        return refused(Refusal::Streams, None, None);
    }
    let window: CountRow = sql
        .exec(
            "SELECT CAST(COUNT(*) AS TEXT) AS n, CAST(COALESCE(SUM(window_tokens), 0) AS TEXT) AS tokens,
                    CAST(MIN(window_at_ms) AS TEXT) AS oldest
             FROM request WHERE window_at_ms > ?1 AND state != 'released'",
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
    if band != Band::Base {
        let ask = BurstAsk {
            permitted: policy::may_burst(holder.role, holder.burst),
            allowance: plan.burst_enabled.then_some(plan.burst_cap),
            used: burst_used(sql, account)?,
            surcharge,
            wallet: ledger.balance()?.wallet,
            // Only the shared pot knows: it answers after the hold, and a refusal releases it.
            spare: false,
        };
        match policy::burst(&ask) {
            Ok(()) | Err(policy::Refusal::BurstNoCapacity) => {}
            Err(r @ (policy::Refusal::BurstNotPermitted | policy::Refusal::BurstDisabled)) => {
                return refused(Refusal::Policy(r), retry_after, Some(band));
            }
            Err(r) => return refused(Refusal::Policy(r), None, Some(band)),
        }
    }
    let fingerprint = access::fingerprint(&holder, &catalog.price_version, &item, max);
    if prior.is_none() {
        access::caps(sql, now, &holder, max)?;
    }
    let recorded = !ledger.receipts(&input.request)?.is_empty();
    let receipt = ledger.hold(
        &input.request,
        &Hold {
            price_version: catalog.price_version.clone(),
            item,
            max,
            surcharge,
        },
    )?;
    let receipts = ledger.receipts(&input.request)?;
    match prior {
        None => access::reserved(
            sql,
            now,
            &holder,
            key.id(),
            &input.request,
            &fingerprint,
            &receipts,
        )?,
        Some(_) => access::sync(sql, now, &input.request, &receipts)?,
    }
    if let Status::Denied { .. } = receipt.status {
        // Only a new denial is known to be this request's. The ledger returns an earlier one for any
        // request at the same price, and its first question was never stored.
        if !recorded {
            sql.exec(
                "INSERT INTO gateway_meta (k, v) VALUES (?1, ?2)",
                vec![
                    denied_key(&input.request).into(),
                    input.fingerprint.as_str().into(),
                ],
            )?;
        }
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
    if input.measured {
        sql.exec(
            "INSERT INTO prompt_limit (request, input_max, output_max) VALUES (?1, ?2, ?3)",
            vec![
                input.request.as_str().into(),
                int(to_i64(input.input_tokens)?),
                int(to_i64(input.max_output_tokens)?),
            ],
        )?;
    }
    Ok(Reserved::Held {
        epoch: 1,
        band,
        receipt,
    })
}

fn denied_key(request: &RequestKey) -> String {
    format!("denied/{request}")
}

/// What a denied chat request asked for, as `request.fingerprint` has it for a held one. `None` for a denial from
/// before this was stored, or from `/v1/ledger/hold`.
fn denied_fingerprint(sql: &SqlStorage, request: &RequestKey) -> Result<Option<String>, Fail> {
    #[derive(Deserialize)]
    struct Row {
        fingerprint: String,
    }
    let rows: Vec<Row> = sql
        .exec(
            "SELECT v AS fingerprint FROM gateway_meta WHERE k = ?1",
            vec![denied_key(request).into()],
        )?
        .to_array()?;
    Ok(rows.into_iter().next().map(|row| row.fingerprint))
}

/// Refuses a supplier's usage past what Gannet measured for this prompt. The hold alone
/// would still pay for input that was never sent whenever the answer is short.
fn within_limit(sql: &SqlStorage, request: &RequestKey, usage: &Usage) -> Result<(), Fail> {
    #[derive(Deserialize)]
    struct Limit {
        #[serde(deserialize_with = "exact::de")]
        input_max: i64,
        #[serde(deserialize_with = "exact::de")]
        output_max: i64,
    }
    let limits: Vec<Limit> = sql
        .exec(
            "SELECT CAST(input_max AS TEXT) AS input_max, CAST(output_max AS TEXT) AS output_max
             FROM prompt_limit WHERE request = ?1",
            vec![request.as_str().into()],
        )?
        .to_array()?;
    let Some(limit) = limits.first() else {
        return Ok(());
    };
    let within = match usage {
        Usage::Tokens {
            input,
            output,
            cached,
        } => {
            to_i64(input.saturating_add(*cached))? <= limit.input_max
                && to_i64(*output)? <= limit.output_max
        }
        _ => false,
    };
    if within {
        Ok(())
    } else {
        Err(Fail::Http(422, "usage_exceeds_limit"))
    }
}

fn reconcile(
    sql: &SqlStorage,
    ledger: &Ledger,
    input: ReconcileIn,
    now: i64,
) -> Result<Reconciled, Fail> {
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
    if let Evidence::Completed { model, .. } = &input.evidence
        && model != &row.model
    {
        return Err(Fail::Http(409, "model_mismatch"));
    }
    if state != ReqState::Pending {
        return resolved(state);
    }
    let receipt = match input.evidence {
        Evidence::Completed { attempt, usage, .. } => {
            let known = attempts(sql, &input.request)?
                .into_iter()
                .any(|a| a.attempt == attempt && a.outcome == "uncertain");
            if !known {
                return Err(Fail::Http(409, "unknown_attempt"));
            }
            within_limit(sql, &input.request, &usage)?;
            let receipt = ledger.settle(&input.request, &key, &usage, band_of(&row)?)?;
            set_outcome(sql, &attempt, "completed")?;
            set_state(sql, &input.request, ReqState::Settled, None)?;
            spend_sync(sql, ledger, &input.request, now)?;
            receipt
        }
        Evidence::NotStarted => {
            let receipt =
                ledger.release(&input.request, &key, ReleaseReason::ReconciledNoCharge)?;
            set_state(sql, &input.request, ReqState::Released, None)?;
            spend_sync(sql, ledger, &input.request, now)?;
            receipt
        }
        Evidence::Ended => {
            return Ok(Reconciled {
                state: ReqState::Pending,
                receipt: None,
                applied: access::confirm_end(sql, now, &input.request)?,
            });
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
    now: i64,
) -> Result<(), Fail> {
    ledger.mark_pending(
        request,
        &event("pending", request),
        PendingReason::UsageUnknown,
    )?;
    set_state(sql, request, ReqState::Pending, Some(cause))?;
    spend_sync(sql, ledger, request, now)?;
    // The stream body ended: the job is over, only its usage is unknown.
    if cause == PendingCause::MissingUsage {
        access::confirm_end(sql, now, request)?;
    }
    Ok(())
}

/// Every ledger change to a request also moves its M4 spend row, in the same transaction.
fn spend_sync(
    sql: &SqlStorage,
    ledger: &Ledger,
    request: &RequestKey,
    now: i64,
) -> Result<(), Fail> {
    access::sync(sql, now, request, &ledger.receipts(request)?)
}

fn status(
    sql: &SqlStorage,
    ledger: &Ledger,
    now: i64,
    request: &RequestKey,
) -> Result<RequestStatus, Fail> {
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
        balance: billing::usable(sql, ledger, now)?,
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

fn release_unstarted(
    sql: &SqlStorage,
    ledger: &Ledger,
    request: &RequestKey,
    now: i64,
    cancelled: bool,
) -> Result<Response, Fail> {
    if !all_refused(sql, request)? {
        return Err(Fail::Http(409, "work_may_have_started"));
    }
    let receipt = ledger.release(
        request,
        &event("release", request),
        ReleaseReason::NotDispatched,
    )?;
    set_state(sql, request, ReqState::Released, None)?;
    spend_sync(sql, ledger, request, now)?;
    if cancelled {
        let body = serde_json::json!({ "type": "cancelled", "receipt": receipt });
        return Ok(json(409, &body)?);
    }
    Ok(json(200, &receipt)?)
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

pub(crate) fn set_plan(sql: &SqlStorage, plan: &Plan) -> Result<(), Fail> {
    sql.exec(
        "INSERT INTO plan (id, seat_price, members, purchased, burst_enabled, burst_cap)
         VALUES (1, ?1, ?2, ?3, 0, 0)
         ON CONFLICT (id) DO UPDATE SET seat_price = excluded.seat_price, members = excluded.members,
           purchased = excluded.purchased, burst_enabled = 0, burst_cap = 0",
        vec![
            plan.seat_price.to_string().into(),
            int(to_i64(plan.members)?),
            int(to_i64(plan.purchased)?),
        ],
    )?;
    access::set_allowance(sql, plan.burst_enabled, plan.burst_cap)
}

pub(crate) fn plan(sql: &SqlStorage) -> Result<Plan, Fail> {
    let rows: Vec<PlanRow> = sql
        .exec(
            "SELECT seat_price, CAST(members AS TEXT) AS members, CAST(purchased AS TEXT) AS purchased
             FROM plan WHERE id = 1",
            None,
        )?
        .to_array()?;
    let allowance = access::allowance(sql)?;
    let seats = match rows.into_iter().next() {
        None => Plan::default(),
        Some(row) => Plan {
            seat_price: Amount::parse(&row.seat_price).map_err(|_| LedgerError::Invariant)?,
            members: u64::try_from(row.members).map_err(|_| LedgerError::Invariant)?,
            purchased: u64::try_from(row.purchased).map_err(|_| LedgerError::Invariant)?,
            ..Plan::default()
        },
    };
    // The legacy burst columns are a previous Worker's view, always 0 here.
    Ok(Plan {
        burst_enabled: allowance.is_some(),
        burst_cap: allowance.unwrap_or(Amount::ZERO),
        ..seats
    })
}

fn request_row(sql: &SqlStorage, request: &RequestKey) -> Result<Option<RequestRow>, Fail> {
    let rows: Vec<RequestRow> = sql
        .exec(
            "SELECT request, fingerprint, model, state, reason, band, CAST(lease_epoch AS TEXT) AS lease_epoch,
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

#[derive(Deserialize)]
struct NameRow {
    name: String,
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
    model: String,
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

#[cfg(test)]
mod tests {
    use super::{Refusal, policy, policy_name};

    #[test]
    fn refusals_carry_m4s_own_names() {
        let jobs = policy::Refusal::Jobs {
            limit: 1,
            running: 1,
        };
        assert_eq!(Refusal::Policy(jobs).reason(), "jobs");
        assert_eq!(Refusal::Policy(jobs).policy(), Some(jobs));
        assert_eq!(
            policy_name(policy::Refusal::BurstNoCapacity),
            "burst_no_capacity"
        );
        assert_eq!(
            policy_name(policy::Refusal::BurstNotPermitted),
            "burst_not_permitted"
        );
        assert_eq!(Refusal::Streams.reason(), "streams");
        assert_eq!(Refusal::Rate.policy(), None);
    }
}
