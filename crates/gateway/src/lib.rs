//! Gannet gateway: routes a metered model request to a qualified synthetic supplier,
//! streams it without buffering and settles one receipt in the account's Durable Object.
//!
//! `/v1/*` takes an M4 API key as `Authorization: Bearer`; the account is
//! the key's own, and the account object authenticates it before any read or hold.
//! Signed routes require a fresh nonce. System operations use `SYSTEM_KEY`,
//! except synthetic billing owner calls which use `BILLING_OWNER_KEY`.
//! Synthetic `/web/*` uses `WEB_KEY` and checks each membership generation.
//!
//! A paid burst also spends the one burst pot that every account and model shares
//! (`capacity`), after the account holds its funds and before any supplier is asked.
//! The pot lends only against a current, independent capacity proof, never the estimate.

mod access;
mod account;
mod billing;
mod capacity;
mod exact;
mod inventory;
mod ledger;
pub mod limits;
pub mod prompt;
mod relay;
mod stripe;
mod system;
mod term;
mod web;
mod writer;

use std::cell::Cell;
use std::collections::VecDeque;
use std::convert::Infallible;
use std::time::Duration;

use futures_channel::oneshot;
use futures_util::StreamExt;
use futures_util::future::{Either, join_all, select};
use gannet_core::access::policy::Refusal;
use gannet_core::access::{AccessError, ApiKey};
use gannet_core::catalog::{Catalog, Usage};
use gannet_core::receipt::{AccountId, RequestKey};
use limits::Band;
use prompt::Chat;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use worker::{
    AbortSignal, Context, Delay, Env, Fetch, Headers, Method, Request, RequestInit,
    RequestRedirect, Response, Stub, Url, event,
};

pub use account::Account;
use account::{
    AbandonIn, AttemptIn, AttemptRef, AttemptView, Evidence, Fail, Lease,
    PendingCause::{self, ClientGone, UpstreamUncertain},
    PendingItem, ReconcileIn, Reconciled, Renewed, RequestRef, RequestStatus, ReserveIn, Reserved,
    json, var_i64,
};
pub use capacity::Capacity;
use capacity::{AllocateIn, Allocation};

/// Signed operations any deployment serves.
const SYSTEM_OPS: &[&str] = &[
    "create",
    "members/add",
    "members/remove",
    "members/burst",
    "members/jobs",
    "caps/member",
    "caps/account",
    "keys/issue",
    "keys/rotate",
    "keys/revoke",
    "recover",
    "spend",
    "plan",
    "ledger/credit",
    "leases/recover",
    "reconcile",
    "capacity/headroom",
    // The downgrade guard, confirmed per account and per pot before a previous Worker serves.
    "downgrade/check",
    "capacity/guard",
    // The term of this deployment, the migration from an earlier Worker store by store, and the way
    // back to the one from before billing.
    "term/open",
    "term/adopt",
    "term/inventory",
    "term/release",
];
/// Signed test operations, served only in synthetic mode.
const SYNTHETIC_OPS: &[&str] = &[
    "ledger/state",
    "ledger/receipt",
    "ledger/settle",
    "ledger/release",
    "computers/control",
    "probe/int",
    "probe/sequence",
    "reconcile/apply",
    "settle",
    "capacity/state",
    "capacity/proof",
    "capacity/revoke",
    "billing/owner",
    "billing/event",
    "billing/stripe-link",
    "billing/report",
    "billing/recheck",
    "capacity/inventory",
    "capacity/pause",
];

/// One supplier path for one exact model version. Routes for a model are tried in
/// order; a route whose terms or tool behavior differ from the first is never used.
#[derive(Clone, Debug, Deserialize)]
pub struct Route {
    pub id: String,
    pub model: String,
    pub url: String,
    pub terms: String,
    pub tools: String,
}

/// A supplier's own usage record, as its evidence endpoint reports it.
#[derive(Deserialize)]
struct SupplierUsage {
    input: u64,
    output: u64,
    cached: u64,
}

#[derive(Deserialize)]
struct SupplierEvidence {
    attempt: String,
    state: String,
    model: Option<String>,
    usage: Option<SupplierUsage>,
}

/// Fault switches for controls. Honored only in synthetic mode.
#[derive(Clone, Copy, Default)]
pub struct Faults {
    pub no_keepalive: bool,
    pub renew_on_chunks: bool,
    pub stall_renewal: bool,
    /// The burst pot cannot be reached.
    pub pot_down: bool,
}

pub struct Gate {
    pub env: Env,
    pub stub: Stub,
    pub account: AccountId,
    /// The caller's `Authorization` header, for the account object to authenticate.
    pub authorization: Option<String>,
}

#[derive(Debug)]
pub struct CallError {
    pub status: u16,
    pub body: String,
}

impl CallError {
    /// Whether the account object failed with this code.
    fn is(&self, code: &str) -> bool {
        serde_json::from_str::<serde_json::Value>(&self.body).is_ok_and(|v| v["error"] == code)
    }
}

impl Gate {
    pub async fn call<T: Serialize, R: DeserializeOwned>(
        &self,
        op: &str,
        body: &T,
    ) -> Result<R, CallError> {
        let text = self.call_text(op, body).await?;
        serde_json::from_str(&text).map_err(|e| CallError {
            status: 500,
            body: e.to_string(),
        })
    }

    pub async fn call_within<T: Serialize, R: DeserializeOwned>(
        &self,
        limit: Duration,
        op: &str,
        body: &T,
    ) -> Option<Result<R, CallError>> {
        let call = std::pin::pin!(self.call(op, body));
        let deadline = std::pin::pin!(Delay::from(limit));
        match select(call, deadline).await {
            Either::Left((result, _)) => Some(result),
            Either::Right((_, _)) => None,
        }
    }

    pub async fn call_text<T: Serialize>(&self, op: &str, body: &T) -> Result<String, CallError> {
        let body = serde_json::to_string(body).map_err(|e| CallError {
            status: 500,
            body: e.to_string(),
        })?;
        self.call_raw(op, body).await
    }

    /// Sends `body` to the account object byte for byte.
    pub async fn call_raw(&self, op: &str, body: String) -> Result<String, CallError> {
        let fail = |e: worker::Error| CallError {
            status: 500,
            body: e.to_string(),
        };
        let headers = Headers::new();
        headers
            .set("x-gannet-account", self.account.as_str())
            .map_err(fail)?;
        if let Some(authorization) = &self.authorization {
            headers.set("authorization", authorization).map_err(fail)?;
        }
        let mut init = RequestInit::new();
        init.with_method(Method::Post)
            .with_headers(headers)
            .with_body(Some(body.into()));
        let req = Request::new_with_init(&format!("https://account/{op}"), &init).map_err(fail)?;
        let mut resp = self.stub.fetch_with_request(req).await.map_err(fail)?;
        let status = resp.status_code();
        let text = resp.text().await.map_err(fail)?;
        if status == 200 {
            Ok(text)
        } else {
            Err(CallError { status, body: text })
        }
    }
}

pub(crate) fn account_deadline(env: &Env) -> Duration {
    Duration::from_millis((var_i64(env, "LEASE_MS", 3_000).max(1) as u64).saturating_mul(2))
}

pub(crate) fn synthetic(env: &Env) -> bool {
    env.var("GANNET_MODE")
        .map(|v| v.to_string() == "synthetic")
        .unwrap_or(false)
}

fn routes(env: &Env) -> worker::Result<Vec<Route>> {
    let text = env.var("ROUTES")?.to_string();
    serde_json::from_str(&text).map_err(|e| worker::Error::RustError(format!("ROUTES: {e}")))
}

fn qualified(routes: Vec<Route>, model: &str) -> Vec<Route> {
    let mut for_model = routes.into_iter().filter(|r| r.model == model);
    let Some(first) = for_model.next() else {
        return Vec::new();
    };
    let mut out: Vec<Route> = for_model
        .filter(|r| r.terms == first.terms && r.tools == first.tools)
        .collect();
    out.insert(0, first);
    out
}

fn error(status: u16, code: &str) -> worker::Result<Response> {
    json(status, &serde_json::json!({ "error": code }))
}

fn passthrough(e: CallError) -> worker::Result<Response> {
    let mut resp = Response::ok(e.body)?.with_status(e.status);
    resp.headers_mut().set("content-type", "application/json")?;
    Ok(resp)
}

async fn body<T: DeserializeOwned>(req: &mut Request) -> Result<T, worker::Result<Response>> {
    let text = req.text().await.map_err(Err)?;
    serde_json::from_str(&text).map_err(|e| {
        json(
            400,
            &serde_json::json!({ "error": "invalid_json", "detail": e.to_string() }),
        )
    })
}

#[event(fetch)]
async fn fetch(mut req: Request, env: Env, ctx: Context) -> worker::Result<Response> {
    let path = req.path();
    if path == "/healthz" {
        return json(200, &serde_json::json!({ "ok": true, "mode": exact::MODE }));
    }
    if path == stripe::PATH {
        return stripe::receive(req, env).await;
    }
    if path.starts_with("/system/") || path.starts_with("/web/") {
        return signed(req, env, &path).await;
    }
    let receipts = req.method() == Method::Get
        && (path == "/v1/receipts" || path.starts_with("/v1/receipts/"));
    let authorization = req.headers().get("authorization")?;
    let key = authorization
        .as_deref()
        .and_then(|a| a.strip_prefix("Bearer "))
        .map(ApiKey::parse);
    let Some(Ok(key)) = key else {
        if receipts {
            return receipt_error(401);
        }
        return Fail::Access(AccessError::Unauthenticated).into_response();
    };
    let account = key.account().clone();
    let stub = env
        .durable_object("ACCOUNT")?
        .get_by_name(account.as_str())?;
    let gate = Gate {
        env,
        stub,
        account,
        authorization,
    };
    if receipts {
        let url = req.url()?;
        let target = match url.query() {
            Some(query) => format!("{path}?{query}"),
            None => path,
        };
        let Ok(request) = gannet_core::api::receipts_request(&target) else {
            return receipt_error(400);
        };
        return receipt_response(gate.call_text("receipts", &RequestRef { request }).await);
    }
    match (req.method(), path.as_str()) {
        (Method::Get | Method::Post, "/v1/computers") if synthetic(&gate.env) => {
            let (op, text) = if req.method() == Method::Post {
                ("computers/act", req.text().await?)
            } else {
                ("computers/view", String::new())
            };
            // The account object reads the caller's own query.
            let op = match req.url()?.query() {
                Some(query) => format!("{op}?{query}"),
                None => op.to_owned(),
            };
            let mut response = match gate.call_raw(&op, text).await {
                Ok(text) => raw_json(text)?,
                Err(e) => passthrough(e)?,
            };
            response
                .headers_mut()
                .set("cache-control", "private, no-store")?;
            Ok(response)
        }
        (Method::Post, "/v1/chat") => {
            // The runtime ends a request whose client hung up, and with it the wait for a supplier.
            // Stay until the hold is returned, pending or in the relay's care.
            let (_working, done) = oneshot::channel::<()>();
            ctx.wait_until(async {
                let _ = done.await;
            });
            chat(req, gate, ctx).await
        }
        (Method::Post, "/v1/cancel") => {
            let input: RequestRef = match body(&mut req).await {
                Ok(v) => v,
                Err(r) => return r,
            };
            match gate.call::<_, RequestStatus>("cancel", &input).await {
                Ok(s) => json(200, &s),
                Err(e) => passthrough(e),
            }
        }
        (Method::Get, p) if p.starts_with("/v1/requests/") => {
            // The path keeps the client's percent-encoding: `chat:7` comes as `chat%3A7`.
            let key = js_sys::decode_uri_component(&p["/v1/requests/".len()..]);
            let Some(Ok(request)) = key.ok().map(|k| RequestKey::parse(String::from(k))) else {
                return error(400, "invalid_request_key");
            };
            match gate.call_text("status", &RequestRef { request }).await {
                Ok(text) => raw_json(text),
                Err(e) => passthrough(e),
            }
        }
        (Method::Get, "/v1/balance") => {
            match gate.call_text("balance", &serde_json::json!({})).await {
                Ok(text) => raw_json(text),
                Err(e) => passthrough(e),
            }
        }
        (Method::Post, "/v1/ledger/hold") if synthetic(&gate.env) => {
            let text = req.text().await?;
            match gate.call_raw("ledger/hold", text).await {
                Ok(text) => raw_json(text),
                Err(e) => passthrough(e),
            }
        }
        _ => error(404, "no_route"),
    }
}

fn raw_json(text: String) -> worker::Result<Response> {
    let mut resp = Response::ok(text)?;
    resp.headers_mut().set("content-type", "application/json")?;
    Ok(resp)
}

// The generated rc.4 client expects {code, message} on refusal. Never forward a
// storage diagnostic or a foreign identifier to a receipt reader.
fn receipt_error(status: u16) -> worker::Result<Response> {
    let (code, message) = match status {
        400 => ("invalid_request", "Invalid request key."),
        401 => ("unauthenticated", "Authentication required."),
        404 => ("unknown_request", "Unknown request."),
        _ => ("unavailable", "Receipt unavailable."),
    };
    json(
        status,
        &serde_json::json!({ "code": code, "message": message }),
    )
}

fn receipt_response(result: Result<String, CallError>) -> worker::Result<Response> {
    let mut resp = match result {
        Ok(text) => raw_json(text)?,
        Err(e) => receipt_error(e.status)?,
    };
    resp.headers_mut().set("cache-control", "no-store")?;
    Ok(resp)
}

fn signing_key(env: &Env, name: &str) -> Option<String> {
    env.secret(name)
        .map(|s| s.to_string())
        .or_else(|_| env.var(name).map(|v| v.to_string()))
        .ok()
        .filter(|k| k.len() >= system::MIN_KEY_BYTES)
}

/// Keep the web prefix all the way to the object. A web key operation must
/// never dispatch to the system operation of the same name.
async fn signed(mut req: Request, env: Env, path: &str) -> worker::Result<Response> {
    let system_key = signing_key(&env, "SYSTEM_KEY");
    let web_key = signing_key(&env, "WEB_KEY");
    if req.method() != Method::Post || (web_key.is_some() && web_key == system_key) {
        return error(404, "no_route");
    }
    let (op, secret) = match path.strip_prefix("/system/") {
        Some("billing/owner") if synthetic(&env) => {
            let owner_key = signing_key(&env, "BILLING_OWNER_KEY")
                .filter(|key| system_key.as_ref().is_some_and(|system| system != key))
                .filter(|key| web_key.as_ref() != Some(key));
            ("billing/owner", owner_key)
        }
        Some(op)
            if SYSTEM_OPS.contains(&op) || (synthetic(&env) && SYNTHETIC_OPS.contains(&op)) =>
        {
            (op, system_key)
        }
        None if synthetic(&env) && web::OPS.contains(&path) => (&path[1..], web_key),
        _ => return error(404, "no_route"),
    };
    let Some(secret) = secret else {
        return error(404, "no_route");
    };
    let header = |name: &str| req.headers().get(name).ok().flatten();
    let (Some(account), Some(at), Some(nonce), Some(signature)) = (
        header("x-gannet-account"),
        header("x-gannet-time"),
        header("x-gannet-nonce"),
        header("x-gannet-signature"),
    ) else {
        return error(401, "unauthenticated");
    };
    let body = req.text().await?;
    let signed = system::message("POST", path, &account, &at, &nonce, body.as_bytes());
    if !system::verify(secret.as_bytes(), &signed, &signature) || !system::valid_nonce(&nonce) {
        return error(401, "unauthenticated");
    }
    let fresh = at
        .parse::<i64>()
        .is_ok_and(|at| (worker::Date::now().as_millis() as i64 - at).abs() <= system::WINDOW_MS);
    if !fresh {
        return error(401, "stale_signature");
    }
    let Ok(account) = AccountId::parse(account) else {
        return error(400, "invalid_account");
    };
    if serde_json::from_str::<serde::de::IgnoredAny>(&body).is_err() {
        return error(400, "invalid_json");
    }
    // Capacity operations name the pot where the other operations name the account.
    let pot = op.starts_with("capacity/");
    let registry = op.starts_with("term/");
    if (pot && !synthetic(&env) && account.as_str() != capacity::POT)
        || (registry && account.as_str() != term::REGISTRY)
    {
        return error(404, "no_route");
    }
    let stub = env
        .durable_object(if pot || registry {
            "CAPACITY"
        } else {
            "ACCOUNT"
        })?
        .get_by_name(account.as_str())?;
    let gate = Gate {
        env,
        stub,
        account,
        authorization: None,
    };
    if let Err(e) = gate
        .call_text("nonce", &serde_json::json!({ "nonce": nonce, "op": op }))
        .await
    {
        return passthrough(e);
    }
    if matches!(op, "capacity/inventory" | "capacity/pause")
        && gate.account.as_str() != inventory::POT
    {
        return error(404, "no_route");
    }
    if matches!(
        op,
        "billing/owner" | "billing/event" | "billing/stripe-link"
    ) {
        return inventory::dispatch(&gate, op, body).await;
    }
    if op == "billing/recheck" {
        return stripe::recheck(&gate, &body).await;
    }
    if op == "reconcile" {
        return reconcile(gate).await;
    }
    let result = gate.call_raw(op, body).await;
    if op == "web/receipts" {
        return receipt_response(result);
    }
    let mut resp = match result {
        Ok(text) => raw_json(text)?,
        Err(e) => passthrough(e)?,
    };
    resp.headers_mut().set("cache-control", "no-store")?;
    Ok(resp)
}

/// The whole body, or nothing if it passes the read limit.
async fn read_prompt(req: &mut Request) -> worker::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    if req.inner().body().is_none() {
        return Ok(Some(bytes));
    }
    let mut body = req.stream()?;
    while let Some(chunk) = body.next().await {
        bytes.extend_from_slice(&chunk?);
        if bytes.len() > prompt::MAX_BODY_BYTES {
            return Ok(None);
        }
    }
    Ok(Some(bytes))
}

async fn chat(mut req: Request, gate: Gate, ctx: Context) -> worker::Result<Response> {
    let parsed = match read_prompt(&mut req).await? {
        Some(bytes) => prompt::parse(&bytes),
        None => Err(prompt::Refused::TooLarge),
    };
    let input = match parsed {
        Ok(input) => input,
        Err(refused) => {
            let (status, body) = refused.answer();
            return json(status, &body);
        }
    };
    let synthetic = synthetic(&gate.env);
    if input.messages.is_none() && !synthetic {
        return error(400, "prompt_required");
    }
    let header = |name: &str| req.headers().get(name).ok().flatten();
    let scenario = header("x-synthetic-scenario").filter(|_| synthetic);
    let faults = header("x-gannet-fault")
        .filter(|_| synthetic)
        .map(|f| Faults {
            no_keepalive: f.contains("no-keepalive"),
            renew_on_chunks: f.contains("renew-on-chunks"),
            stall_renewal: f.contains("stall-renewal"),
            pot_down: f.contains("pot-down"),
        })
        .unwrap_or_default();
    let window_now_ms = header("x-gannet-clock-ms").and_then(|v| v.parse().ok());
    let pot = header("x-synthetic-pot")
        .filter(|_| synthetic)
        .unwrap_or_else(|| capacity::POT.to_owned());
    if Catalog::current()
        .models
        .iter()
        .all(|m| m.id != input.model)
    {
        return error(400, "unknown_model");
    }
    let mut routes = qualified(routes(&gate.env)?, &input.model);
    if input.messages.is_some() {
        routes.retain(|route| supplier_key(&gate.env, route).is_some());
    }
    if routes.is_empty() {
        return error(503, "no_route_for_model");
    }
    // A short prompt can be guessed, and a plain hash would confirm the guess to anyone who
    // reads the stored row. The account object gets a keyed fingerprint and never the text.
    let canonical = input.canonical();
    let fingerprint = if input.messages.is_none() {
        system::hex(&Sha256::digest(&canonical))
    } else if let Some(key) = signing_key(&gate.env, "PROMPT_KEY") {
        system::hex(&system::hmac_sha256(key.as_bytes(), &canonical))
    } else {
        return error(503, "prompts_unavailable");
    };
    let leased_at = Cell::new(relay::now());
    let reserved: Reserved = match gate
        .call(
            "reserve",
            &ReserveIn {
                request: input.request.clone(),
                fingerprint,
                model: input.model.clone(),
                input_tokens: input.input_tokens,
                max_output_tokens: input.max_output_tokens,
                measured: input.messages.is_some(),
                window_now_ms,
            },
        )
        .await
    {
        Ok(r) => r,
        Err(e) => return passthrough(e),
    };
    let (epoch, band, hold) = match reserved {
        Reserved::Held {
            epoch,
            band,
            receipt,
        } => (epoch, band, receipt),
        Reserved::Known { state, receipts } => {
            let status = if state == account::ReqState::Active {
                409
            } else {
                200
            };
            return json(
                status,
                &serde_json::json!({ "type": "known", "state": state, "receipts": receipts }),
            );
        }
        refused @ Reserved::Refused { .. } => return json(429, &refused),
        denied @ Reserved::Denied { .. } => return json(402, &denied),
    };
    if band != Band::Base
        && let Some(refused) =
            spend_pot(&gate, &pot, &input, window_now_ms, epoch, band, faults).await?
    {
        return Ok(refused);
    }
    let request = input.request.clone();
    let first_byte_ms = var_i64(&gate.env, "FIRST_BYTE_TIMEOUT_MS", 10_000) as u64;
    #[derive(Deserialize)]
    struct Admitted {
        attempt: String,
    }
    // Whether the runtime saw the client hang up. It misses a plain TCP close until a write fails.
    let client_gone = || req.inner().signal().aborted();
    // Only a definitive refusal permits one qualified replacement.
    for (i, route) in routes.iter().take(2).enumerate() {
        // Nobody would read the answer, and no supplier has begun work: return the hold.
        if client_gone() {
            break;
        }
        let n = i as i64 + 1;
        let attempt = match gate
            .call::<_, Admitted>(
                "attempt",
                &AttemptIn {
                    request: request.clone(),
                    epoch,
                    n,
                    route: route.id.clone(),
                },
            )
            .await
        {
            Ok(v) => v.attempt,
            Err(e) => return passthrough(e),
        };
        // The client may have left during that call. This supplier was not asked yet, so its
        // attempt began no work either. Nothing may wait between this check and the send.
        if client_gone() {
            if let Err(e) = refused(&gate, &request, epoch, attempt).await {
                return passthrough(e);
            }
            break;
        }
        let controller = web_sys::AbortController::new().map_err(worker::Error::from)?;
        let signal = AbortSignal::from(controller.signal());
        let supplier_req = supplier_request(
            &gate.env,
            route,
            &supplier_attempt(&gate.account, &attempt),
            &input,
            scenario.as_deref(),
        )?;
        let sent = Fetch::Request(supplier_req);
        let outcome = {
            // Only the body of a refusal says that no work began, so the wait includes it.
            let send = Box::pin(async {
                let mut upstream = sent.send_with_signal(&signal).await?;
                let refusal = match upstream.status_code() {
                    401 | 403 | 429 | 503 => upstream.text().await.ok(),
                    _ => None,
                };
                Ok::<_, worker::Error>((upstream, refusal))
            });
            let timeout = Box::pin(Delay::from(Duration::from_millis(first_byte_ms)));
            let renewal = Box::pin(keep_lease(&gate, &request, epoch, &leased_at, faults));
            match select(select(send, timeout), renewal).await {
                Either::Left((Either::Left((result, _)), _)) => Some(result),
                Either::Left((Either::Right(_), _)) => None,
                Either::Right((never, _)) => match never {},
            }
        };
        let (upstream, refusal) = match outcome {
            None => {
                controller.abort();
                return uncertain(&gate, &request, epoch, UpstreamUncertain, "timeout").await;
            }
            Some(Err(_)) => {
                return uncertain(&gate, &request, epoch, UpstreamUncertain, "fetch_error").await;
            }
            Some(Ok(answer)) => answer,
        };
        if upstream.status_code() == 200 {
            // The runtime would never read the relay's stream, and the relay would wait for ever.
            if client_gone() {
                controller.abort();
                return uncertain(&gate, &request, epoch, ClientGone, "client_gone").await;
            }
            return relay::start(relay::Start {
                gate,
                ctx,
                request,
                epoch,
                leased_at: leased_at.get(),
                band,
                attempt,
                route: route.clone(),
                upstream,
                controller,
                client_signal: req.inner().signal(),
                faults,
                hold,
            });
        }
        let definitive = refusal
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .is_some_and(|v| v["error"]["work_started"] == serde_json::Value::Bool(false));
        if !definitive {
            return uncertain(&gate, &request, epoch, UpstreamUncertain, "upstream_status").await;
        }
        if let Err(e) = refused(&gate, &request, epoch, attempt).await {
            return passthrough(e);
        }
    }
    match gate
        .call::<_, serde_json::Value>(
            "release",
            &Lease {
                request: request.clone(),
                epoch,
            },
        )
        .await
    {
        Ok(receipt) => json(
            503,
            &serde_json::json!({
                "type": "no_supply",
                "retry_after_ms": var_i64(&gate.env, "SUPPLY_RETRY_MS", 30_000),
                "receipt": receipt,
            }),
        ),
        Err(e) => passthrough(e),
    }
}

/// Renews the lease while a supplier owes its first byte or a whole refusal, which may take
/// longer than a lease. The caller drops this when the wait is over.
///
/// It reports nothing but `leased_at`, when the last successful renewal was sent. After a refusal,
/// the account object checks the lease and a cancel in the caller's next operation. After a 200,
/// `relay` checks the lease before it sends any output, and sees a cancel at its own next renewal
/// or when it settles.
async fn keep_lease(
    gate: &Gate,
    request: &RequestKey,
    epoch: i64,
    leased_at: &Cell<f64>,
    faults: Faults,
) -> Infallible {
    let every = Duration::from_millis(var_i64(&gate.env, "RENEW_MS", 1_000) as u64);
    let lease = Lease {
        request: request.clone(),
        epoch,
    };
    loop {
        Delay::from(every).await;
        if faults.stall_renewal || faults.renew_on_chunks {
            continue;
        }
        let asked = relay::now();
        if gate.call::<_, Renewed>("renew", &lease).await.is_ok() {
            leased_at.set(asked);
        }
    }
}

/// Lends this burst one call and its tokens from the shared pot. If the pot is short,
/// unproven, unsized or unreachable, the hold is released before any supplier is asked and the
/// refusal carries the release receipt. A rerouted attempt never asks again.
async fn spend_pot(
    gate: &Gate,
    pot: &str,
    input: &Chat,
    now_ms: Option<i64>,
    epoch: i64,
    band: Band,
    faults: Faults,
) -> worker::Result<Option<Response>> {
    let allocate = AllocateIn {
        request: input.request.clone(),
        tokens: input.input_tokens.saturating_add(input.max_output_tokens),
        now_ms,
    };
    let stub = gate
        .env
        .durable_object("CAPACITY")
        .and_then(|ns| ns.get_by_name(pot));
    let answer = match stub {
        Ok(stub) if !faults.pot_down => {
            let capacity = Gate {
                env: gate.env.clone(),
                stub,
                account: gate.account.clone(),
                authorization: None,
            };
            capacity.call("allocate", &allocate).await.ok()
        }
        _ => None,
    };
    let (resource, retry_after_ms) = match answer {
        Some(Allocation::Granted { .. }) => return Ok(None),
        Some(Allocation::Refused {
            resource,
            retry_after_ms,
        }) => (Some(resource), retry_after_ms),
        None => (None, None),
    };
    let lease = Lease {
        request: input.request.clone(),
        epoch,
    };
    let receipt = match gate.call::<_, serde_json::Value>("release", &lease).await {
        Ok(receipt) => receipt,
        Err(e) => return passthrough(e).map(Some),
    };
    json(
        429,
        &serde_json::json!({
            "outcome": "refused",
            "reason": account::policy_name(Refusal::BurstNoCapacity),
            "refusal": Refusal::BurstNoCapacity,
            "resource": resource,
            "retry_after_ms": retry_after_ms,
            "band": band,
            "receipt": receipt,
        }),
    )
    .map(Some)
}

/// This attempt began no work: its supplier said so, or was never asked.
async fn refused(
    gate: &Gate,
    request: &RequestKey,
    epoch: i64,
    attempt: String,
) -> Result<(), CallError> {
    let attempt = AttemptRef {
        request: request.clone(),
        epoch,
        attempt,
    };
    gate.call::<_, serde_json::Value>("attempt/refused", &attempt)
        .await?;
    Ok(())
}

/// The supplier may have started work: keep the hold, never reroute.
async fn uncertain(
    gate: &Gate,
    request: &RequestKey,
    epoch: i64,
    cause: PendingCause,
    failure: &str,
) -> worker::Result<Response> {
    let status = match gate
        .call_within::<_, RequestStatus>(
            account_deadline(&gate.env),
            "abandon",
            &AbandonIn {
                request: request.clone(),
                epoch,
                cause,
                forwarded: 0,
                signal_aborted: (cause == ClientGone).then_some(true),
            },
        )
        .await
    {
        Some(Ok(s)) => Some(s),
        Some(Err(e)) => return passthrough(e),
        None => None,
    };
    let body = serde_json::json!({ "type": "pending", "status": status });
    let mut response = json(502, &body)?;
    if synthetic(&gate.env) {
        response.headers_mut().set("x-synthetic-failure", failure)?;
    }
    Ok(response)
}

/// The attempt as a supplier sees it. Every account's request keys meet in Gannet's one
/// account with each supplier, so its idempotency key and evidence lookup carry the
/// account: `dup-1#1` from two teams is two attempts there, never one.
fn supplier_attempt(account: &AccountId, attempt: &str) -> String {
    format!("{account}/{attempt}")
}

/// Gannet's own credential at a supplier: a Worker secret named after the route, such as
/// `SUPPLIER_KEY_SYN_A`. It never comes from a user, and a user's key never goes out.
fn supplier_key(env: &Env, route: &Route) -> Option<String> {
    let name = route.id.to_uppercase().replace('-', "_");
    signing_key(env, &format!("SUPPLIER_KEY_{name}"))
}

/// Every call to a supplier starts here. A redirect is never followed: it would carry the
/// credential or a prompt to an address no route names.
fn supplier_init(env: &Env, route: &Route, method: Method) -> worker::Result<RequestInit> {
    let mut init = RequestInit::new();
    init.with_method(method)
        .with_redirect(RequestRedirect::Manual);
    if let Some(key) = supplier_key(env, route) {
        init.headers
            .set("authorization", &format!("Bearer {key}"))?;
    }
    Ok(init)
}

/// PROVISIONAL: this is the simulated supplier's wire. A real supplier needs its own
/// request shape, stream format, credential header and usage record.
fn supplier_request(
    env: &Env,
    route: &Route,
    attempt: &str,
    input: &Chat,
    scenario: Option<&str>,
) -> worker::Result<Request> {
    let mut init = supplier_init(env, route, Method::Post)?;
    init.headers.set("content-type", "application/json")?;
    init.headers.set("idempotency-key", attempt)?;
    if let Some(s) = scenario {
        init.headers.set("x-synthetic-scenario", s)?;
    }
    let mut body = serde_json::json!({
        "attempt": attempt,
        "route": route.id,
        "model": route.model,
        "max_output_tokens": input.max_output_tokens,
        "stream": true,
    });
    match &input.messages {
        Some(messages) => body["messages"] = serde_json::json!(messages),
        None => body["input_tokens"] = input.input_tokens.into(),
    }
    init.with_body(Some(body.to_string().into()));
    Request::new_with_init(&format!("{}/v1/stream", route.url), &init)
}

/// How many pending requests one reconciliation asks about at once. Cloudflare lets a Worker wait
/// for the response headers of six connections.
const EVIDENCE_AT_ONCE: usize = 6;

/// Asks each supplier for its own record of every attempt on a pending request and
/// applies the result once. Partial or conflicting evidence stays pending.
async fn reconcile(gate: Gate) -> worker::Result<Response> {
    let pending: Vec<PendingItem> =
        match gate.call("reconcile/pending", &serde_json::json!({})).await {
            Ok(p) => p,
            Err(e) => return passthrough(e),
        };
    let routes = routes(&gate.env)?;
    // No client waits for this answer, so it may take longer than the first byte of a stream.
    let limit = Duration::from_millis(
        (var_i64(&gate.env, "FIRST_BYTE_TIMEOUT_MS", 10_000).max(1) as u64).saturating_mul(2),
    );
    let (gate, routes) = (&gate, &routes);
    let ask = |item: PendingItem| async move {
        let mut unanswered = Vec::new();
        let mut completed = Vec::new();
        let mut no_work = 0;
        let mut stopped = 0;
        // A refusal already proved that no work began, and a supplier that rejected the key
        // has no record of the attempt to show.
        let uncertain: Vec<_> = item
            .attempts
            .iter()
            .filter(|a| a.outcome != "refused")
            .collect();
        for a in &uncertain {
            // A route ID can be reassigned while the request is pending.
            let Some(route) = routes
                .iter()
                .find(|r| r.id == a.route && r.model == item.model)
            else {
                continue;
            };
            // Attempt IDs contain '#': unencoded, the supplier would be asked about the request.
            let mut url = Url::parse(&format!("{}/evidence", route.url))?;
            let asked = supplier_attempt(&gate.account, &a.attempt);
            url.query_pairs_mut().append_pair("attempt", &asked);
            let init = supplier_init(&gate.env, route, Method::Get)?;
            let ask = Request::new_with_init(url.as_str(), &init)?;
            let controller = web_sys::AbortController::new().map_err(worker::Error::from)?;
            let signal = AbortSignal::from(controller.signal());
            let ask = Fetch::Request(ask);
            let answer = std::pin::pin!(async {
                let mut resp = ask.send_with_signal(&signal).await.ok()?;
                if resp.status_code() != 200 {
                    return None;
                }
                resp.text().await.ok()
            });
            let text = match select(answer, std::pin::pin!(Delay::from(limit))).await {
                Either::Left((Some(text), _)) => text,
                Either::Left((None, _)) => continue,
                Either::Right(_) => {
                    controller.abort();
                    unanswered.push(route.id.clone());
                    continue;
                }
            };
            let Ok(v) = serde_json::from_str::<SupplierEvidence>(&text) else {
                continue;
            };
            if v.attempt != asked {
                continue;
            }
            match (v.state.as_str(), v.model, v.usage) {
                ("completed", Some(model), Some(u)) if model == item.model => {
                    completed.push(Evidence::Completed {
                        attempt: a.attempt.clone(),
                        model,
                        usage: Usage::Tokens {
                            input: u.input,
                            output: u.output,
                            cached: u.cached,
                        },
                    });
                }
                // A missing record can race an in-flight dispatch. Only an explicit
                // non-start allows this attempt's reservation to be released.
                ("not_started", _, _) => no_work += 1,
                ("stopped", Some(model), _) if model == item.model => stopped += 1,
                _ => {}
            }
        }
        let evidence = match (completed.len(), no_work, stopped) {
            (1, n, 0) if n + 1 == uncertain.len() => completed.remove(0),
            (0, n, 0) if n == uncertain.len() => Evidence::NotStarted,
            // Every attempt that started has stopped: the job is over, its usage unknown.
            (0, n, s) if s > 0 && n + s == uncertain.len() => Evidence::Ended,
            _ => Evidence::Inconclusive,
        };
        Ok::<_, worker::Error>((item.request, evidence, unanswered))
    };
    let mut results = Vec::new();
    let mut queue = VecDeque::from(pending);
    // After a question without an answer, the other requests of that supplier go behind those of
    // the others. They are still asked about in this run, because the next one starts like this one.
    let mut silent = Vec::new();
    let mut behind = VecDeque::new();
    while !queue.is_empty() {
        let mut round = Vec::new();
        while round.len() < EVIDENCE_AT_ONCE
            && let Some(item) = queue.pop_front()
        {
            let waits = |a: &AttemptView| a.outcome != "refused" && silent.contains(&a.route);
            if item.attempts.iter().any(waits) {
                behind.push_back(item);
            } else {
                round.push(ask(item));
            }
        }
        for asked in join_all(round).await {
            let (request, evidence, unanswered) = asked?;
            silent.extend(unanswered);
            let input = ReconcileIn { request, evidence };
            let applied: Result<Reconciled, _> = gate.call("reconcile/apply", &input).await;
            results.push(match applied {
                Ok(r) => serde_json::json!({ "request": input.request, "result": r }),
                Err(e) => {
                    serde_json::json!({ "request": input.request, "error": e.status, "detail": e.body })
                }
            });
        }
        if queue.is_empty() {
            silent.clear();
            std::mem::swap(&mut queue, &mut behind);
        }
    }
    json(200, &results)
}
