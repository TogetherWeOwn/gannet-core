//! Gannet gateway: routes a metered model request to a qualified synthetic supplier,
//! streams it without buffering and settles one receipt in the account's Durable Object.

mod account;
mod exact;
mod ledger;
pub mod limits;
mod relay;

use std::time::Duration;

use futures_util::future::{Either, select};
use gannet_core::catalog::{Catalog, Usage};
use gannet_core::receipt::{AccountId, RequestKey};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use worker::{
    AbortSignal, Context, Delay, Env, Fetch, Headers, Method, Request, RequestInit, Response, Stub,
    Url, event,
};

pub use account::Account;
use account::{
    AbandonIn, AttemptIn, AttemptRef, Evidence, Lease, PendingCause, PendingItem, ReconcileIn,
    Reconciled, RequestRef, RequestStatus, ReserveIn, Reserved, json, var_i64,
};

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

#[derive(Deserialize, Serialize)]
struct ChatIn {
    request: RequestKey,
    model: String,
    input_tokens: u64,
    max_output_tokens: u64,
}

/// A supplier's own usage record, as its evidence endpoint reports it.
#[derive(Deserialize)]
struct SupplierUsage {
    input: u64,
    output: u64,
    cached: u64,
}

/// Fault switches for controls. Honored only in synthetic mode.
#[derive(Clone, Copy, Default)]
pub struct Faults {
    pub no_keepalive: bool,
    pub renew_on_chunks: bool,
    pub stall_renewal: bool,
}

pub struct Gate {
    pub env: Env,
    pub stub: Stub,
    pub account: AccountId,
}

#[derive(Debug)]
pub struct CallError {
    pub status: u16,
    pub body: String,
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

fn synthetic(env: &Env) -> bool {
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
    let account = match req.headers().get("x-gannet-account")?.map(AccountId::parse) {
        Some(Ok(a)) => a,
        _ => return error(400, "invalid_account"),
    };
    let stub = env
        .durable_object("ACCOUNT")?
        .get_by_name(account.as_str())?;
    let gate = Gate { env, stub, account };
    match (req.method(), path.as_str()) {
        (Method::Post, "/v1/chat") => chat(req, gate, ctx).await,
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
            let Ok(request) = RequestKey::parse(&p["/v1/requests/".len()..]) else {
                return error(400, "invalid_request_key");
            };
            match gate.call_text("status", &RequestRef { request }).await {
                Ok(text) => {
                    let mut resp = Response::ok(text)?;
                    resp.headers_mut().set("content-type", "application/json")?;
                    Ok(resp)
                }
                Err(e) => passthrough(e),
            }
        }
        (Method::Post, "/admin/reconcile") if synthetic(&gate.env) => reconcile(gate).await,
        (Method::Post, p) if p.starts_with("/admin/") && synthetic(&gate.env) => {
            let op = &p["/admin/".len()..];
            let text = req.text().await?;
            if serde_json::from_str::<serde::de::IgnoredAny>(&text).is_err() {
                return error(400, "invalid_json");
            }
            match gate.call_raw(op, text).await {
                Ok(text) => {
                    let mut resp = Response::ok(text)?;
                    resp.headers_mut().set("content-type", "application/json")?;
                    Ok(resp)
                }
                Err(e) => passthrough(e),
            }
        }
        _ => error(404, "no_route"),
    }
}

async fn chat(mut req: Request, gate: Gate, ctx: Context) -> worker::Result<Response> {
    let input: ChatIn = match body(&mut req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let synthetic = synthetic(&gate.env);
    let header = |name: &str| req.headers().get(name).ok().flatten();
    let scenario = header("x-synthetic-scenario").filter(|_| synthetic);
    let faults = header("x-gannet-fault")
        .filter(|_| synthetic)
        .map(|f| Faults {
            no_keepalive: f.contains("no-keepalive"),
            renew_on_chunks: f.contains("renew-on-chunks"),
            stall_renewal: f.contains("stall-renewal"),
        })
        .unwrap_or_default();
    let window_now_ms = header("x-gannet-clock-ms").and_then(|v| v.parse().ok());
    if Catalog::current()
        .models
        .iter()
        .all(|m| m.id != input.model)
    {
        return error(400, "unknown_model");
    }
    let routes = qualified(routes(&gate.env)?, &input.model);
    if routes.is_empty() {
        return error(503, "no_route_for_model");
    }
    let fingerprint = {
        let canonical = serde_json::to_vec(&input).expect("serializes");
        Sha256::digest(&canonical)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    let reserved: Reserved = match gate
        .call(
            "reserve",
            &ReserveIn {
                request: input.request.clone(),
                fingerprint,
                model: input.model.clone(),
                input_tokens: input.input_tokens,
                max_output_tokens: input.max_output_tokens,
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
    let request = input.request.clone();
    let first_byte_ms = var_i64(&gate.env, "FIRST_BYTE_TIMEOUT_MS", 10_000) as u64;
    for (i, route) in routes.iter().enumerate() {
        let n = i as i64 + 1;
        let attempt = match gate
            .call::<_, serde_json::Value>(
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
            Ok(v) => v["attempt"].as_str().unwrap_or_default().to_owned(),
            Err(e) => return passthrough(e),
        };
        let controller = web_sys::AbortController::new().map_err(worker::Error::from)?;
        let signal = AbortSignal::from(controller.signal());
        let supplier_req = supplier_request(route, &attempt, &input, scenario.as_deref())?;
        let sent = Fetch::Request(supplier_req);
        let outcome = {
            let send = Box::pin(sent.send_with_signal(&signal));
            let timeout = Box::pin(Delay::from(Duration::from_millis(first_byte_ms)));
            match select(send, timeout).await {
                Either::Left((result, _)) => Some(result),
                Either::Right(_) => None,
            }
        };
        let mut upstream = match outcome {
            None => {
                controller.abort();
                return uncertain(&gate, &request, epoch).await;
            }
            Some(Err(_)) => return uncertain(&gate, &request, epoch).await,
            Some(Ok(resp)) => resp,
        };
        let status = upstream.status_code();
        if status == 200 {
            return relay::start(relay::Start {
                gate,
                ctx,
                request,
                epoch,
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
        let definitive = (status == 429 || status == 503)
            && upstream
                .text()
                .await
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                .is_some_and(|v| v["error"]["work_started"] == serde_json::Value::Bool(false));
        if !definitive {
            return uncertain(&gate, &request, epoch).await;
        }
        if let Err(e) = gate
            .call::<_, serde_json::Value>(
                "attempt/refused",
                &AttemptRef {
                    request: request.clone(),
                    epoch,
                    attempt,
                },
            )
            .await
        {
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

/// The supplier may have started work: keep the hold, never reroute.
async fn uncertain(gate: &Gate, request: &RequestKey, epoch: i64) -> worker::Result<Response> {
    let status: Result<RequestStatus, _> = gate
        .call(
            "abandon",
            &AbandonIn {
                request: request.clone(),
                epoch,
                cause: PendingCause::UpstreamUncertain,
                forwarded: 0,
                signal_aborted: None,
            },
        )
        .await;
    match status {
        Ok(s) => json(502, &serde_json::json!({ "type": "pending", "status": s })),
        Err(e) => passthrough(e),
    }
}

fn supplier_request(
    route: &Route,
    attempt: &str,
    input: &ChatIn,
    scenario: Option<&str>,
) -> worker::Result<Request> {
    let headers = Headers::new();
    headers.set("content-type", "application/json")?;
    headers.set("idempotency-key", attempt)?;
    if let Some(s) = scenario {
        headers.set("x-synthetic-scenario", s)?;
    }
    let body = serde_json::json!({
        "attempt": attempt,
        "route": route.id,
        "model": route.model,
        "input_tokens": input.input_tokens,
        "max_output_tokens": input.max_output_tokens,
        "stream": true,
    });
    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_headers(headers)
        .with_body(Some(body.to_string().into()));
    Request::new_with_init(&format!("{}/v1/stream", route.url), &init)
}

/// Asks each supplier for its own record of every attempt on a pending request and
/// applies the result once. Partial or conflicting evidence stays pending.
async fn reconcile(gate: Gate) -> worker::Result<Response> {
    let pending: Vec<PendingItem> =
        match gate.call("reconcile/pending", &serde_json::json!({})).await {
            Ok(p) => p,
            Err(e) => return passthrough(e),
        };
    let routes = routes(&gate.env)?;
    let mut results = Vec::new();
    for item in pending {
        let mut completed = Vec::new();
        let mut no_work = 0;
        for a in &item.attempts {
            let Some(route) = routes.iter().find(|r| r.id == a.route) else {
                continue;
            };
            // Attempt IDs contain '#': unencoded, the supplier would be asked about the request.
            let mut url = Url::parse(&format!("{}/evidence", route.url))?;
            url.query_pairs_mut().append_pair("attempt", &a.attempt);
            let Ok(mut resp) = Fetch::Url(url).send().await else {
                continue;
            };
            let Ok(v) = resp
                .text()
                .await
                .map(|t| serde_json::from_str::<serde_json::Value>(&t))
            else {
                continue;
            };
            let Ok(v) = v else { continue };
            if v["attempt"].as_str() != Some(a.attempt.as_str()) {
                continue;
            }
            match v["state"].as_str() {
                Some("completed") if v["model"].as_str() == Some(route.model.as_str()) => {
                    if let Ok(u) = serde_json::from_value::<SupplierUsage>(v["usage"].clone()) {
                        let usage = Usage::Tokens {
                            input: u.input,
                            output: u.output,
                            cached: u.cached,
                        };
                        completed.push((a.attempt.clone(), usage));
                    }
                }
                Some("not_received" | "not_started") => no_work += 1,
                _ => {}
            }
        }
        let evidence = match (completed.len(), no_work == item.attempts.len()) {
            (1, _) => {
                let (attempt, usage) = completed.remove(0);
                Evidence::Completed { attempt, usage }
            }
            (0, true) => Evidence::NotStarted,
            _ => Evidence::Inconclusive,
        };
        let applied: Result<Reconciled, _> = gate
            .call(
                "reconcile/apply",
                &ReconcileIn {
                    request: item.request.clone(),
                    evidence,
                },
            )
            .await;
        match applied {
            Ok(r) => results.push(serde_json::json!({ "request": item.request, "result": r })),
            Err(e) => results.push(
                serde_json::json!({ "request": item.request, "error": e.status, "detail": e.body }),
            ),
        }
    }
    json(200, &results)
}
