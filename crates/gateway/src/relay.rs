//! Streams one supplier attempt to the client without buffering.
//!
//! Three tasks share one [`Shared`]: the driver reads the supplier and settles, the
//! renewer extends the lease on a timer whatever the supplier is doing, and the
//! response stream writes a keepalive line while the supplier is silent. A failed
//! write is how a client that closed its connection is noticed: locally `request.signal`
//! fires only in the same tick as that failure, never during silence. Once a byte has
//! been forwarded the attempt is never retried.

use std::cell::Cell;
use std::future::Future;
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use futures_channel::mpsc;
use futures_util::future::{Either, select};
use futures_util::{Stream, StreamExt};
use gannet_core::catalog::Usage;
use gannet_core::receipt::{Receipt, RequestKey};
use serde::Deserialize;
use worker::{Context, Delay, Response};

use crate::account::{AbandonIn, Lease, PendingCause, Renewed, RequestStatus, SettleIn};
use crate::limits::Band;
use crate::{Faults, Gate, Route, account_deadline, var_i64};

pub struct Start {
    pub gate: Gate,
    pub ctx: Context,
    pub request: RequestKey,
    pub epoch: i64,
    /// When the caller last asked for the lease and got it.
    pub leased_at: f64,
    pub band: Band,
    pub attempt: String,
    pub route: Route,
    pub upstream: Response,
    pub controller: web_sys::AbortController,
    pub client_signal: web_sys::AbortSignal,
    pub faults: Faults,
    pub hold: Receipt,
}

struct Shared {
    controller: web_sys::AbortController,
    client_signal: web_sys::AbortSignal,
    /// Whether `request.signal` had fired when the gateway itself found the client gone.
    signal_at_detection: Cell<Option<bool>>,
    finished: Cell<bool>,
    client_gone: Cell<bool>,
    cancel: Cell<bool>,
    lease_lost: Cell<bool>,
    /// When the last successful renewal was sent. The account object counts the lease from
    /// a later moment, so the lease lasts at least `lease_ms` from here.
    leased_at: Cell<f64>,
    lease_ms: f64,
    forwarded: Cell<i64>,
}

impl Shared {
    fn stop(&self, flag: &Cell<bool>) {
        flag.set(true);
        if std::ptr::eq(flag, &self.client_gone) && self.signal_at_detection.get().is_none() {
            self.signal_at_detection
                .set(Some(self.client_signal.aborted()));
        }
        self.controller.abort();
    }

    fn lease_is_fresh(&self) -> bool {
        now() - self.leased_at.get() < self.lease_ms
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum SupplierLine {
    Chunk {
        seq: u64,
        model: String,
        #[serde(default)]
        p_ts: Option<f64>,
        #[serde(default)]
        data: serde_json::Value,
    },
    ToolCall {
        id: String,
        model: String,
        #[serde(default)]
        name: serde_json::Value,
        #[serde(default)]
        arguments: serde_json::Value,
    },
    Usage {
        model: String,
        input: u64,
        output: u64,
        cached: u64,
    },
}

pub fn now() -> f64 {
    js_sys::Date::now()
}

fn line(v: serde_json::Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(&v).expect("a JSON value always serializes");
    bytes.push(b'\n');
    bytes
}

pub fn start(s: Start) -> worker::Result<Response> {
    let shared = Rc::new(Shared {
        controller: s.controller,
        client_signal: s.client_signal,
        signal_at_detection: Cell::new(None),
        finished: Cell::new(false),
        client_gone: Cell::new(false),
        cancel: Cell::new(false),
        lease_lost: Cell::new(false),
        leased_at: Cell::new(s.leased_at),
        lease_ms: var_i64(&s.gate.env, "LEASE_MS", 3_000) as f64,
        forwarded: Cell::new(0),
    });
    let keepalive_ms =
        (!s.faults.no_keepalive).then(|| var_i64(&s.gate.env, "KEEPALIVE_MS", 1_000) as u64);
    let renew_ms = var_i64(&s.gate.env, "RENEW_MS", 1_000) as u64;
    let (tx, rx) = mpsc::channel::<Vec<u8>>(0);
    let gate = Rc::new(s.gate);
    let renewer = Renewer {
        gate: gate.clone(),
        request: s.request.clone(),
        epoch: s.epoch,
        shared: shared.clone(),
    };
    if !s.faults.renew_on_chunks {
        s.ctx
            .wait_until(renewer.clone().run(renew_ms, s.faults.stall_renewal));
    }
    let driver = Driver {
        gate,
        request: s.request.clone(),
        epoch: s.epoch,
        band: s.band,
        attempt: s.attempt.clone(),
        route: s.route,
        shared: shared.clone(),
        renewer,
        renew_on_chunks: s.faults.renew_on_chunks,
        out: sink::StreamSink::new(tx, shared.clone()),
    };
    s.ctx.wait_until(driver.run(s.upstream, s.hold));
    let out = Out {
        rx,
        keepalive_ms,
        timer: None,
        shared,
    };
    let mut resp = Response::from_stream(out)?;
    let headers = resp.headers_mut();
    headers.set("content-type", "application/x-ndjson")?;
    headers.set("x-gannet-request", s.request.as_str())?;
    headers.set("x-gannet-attempt", &s.attempt)?;
    Ok(resp)
}

#[derive(Clone)]
struct Renewer {
    gate: Rc<Gate>,
    request: RequestKey,
    epoch: i64,
    shared: Rc<Shared>,
}

impl Renewer {
    /// Returns false once the lease is gone or a cancel was requested.
    async fn renew(&self) -> bool {
        let lease = Lease {
            request: self.request.clone(),
            epoch: self.epoch,
        };
        let asked = now();
        match self.gate.call::<_, Renewed>("renew", &lease).await {
            Ok(Renewed { cancel: true }) => {
                self.shared.stop(&self.shared.cancel);
                false
            }
            Ok(_) => {
                self.shared.leased_at.set(asked);
                true
            }
            Err(e) if e.status == 409 => {
                self.shared.stop(&self.shared.lease_lost);
                false
            }
            Err(_) => true,
        }
    }

    /// Whether the request can still be settled. Asks the account object only if the last
    /// renewal is as old as a lease. An error, or no answer within one more lease, counts as
    /// a lost lease unless the timer's own renewal succeeded in the meantime. A later answer
    /// could not help, because the lease counts from when the renewal was sent.
    async fn holds_lease(&self) -> bool {
        let s = &self.shared;
        if s.lease_lost.get() {
            return false;
        }
        if s.lease_is_fresh() {
            return true;
        }
        let renewal = pin!(self.renew());
        let deadline = Delay::from(Duration::from_millis(s.lease_ms as u64));
        if let Either::Left((false, _)) = select(renewal, pin!(deadline)).await {
            return false;
        }
        let fresh = s.lease_is_fresh();
        if !fresh {
            s.stop(&s.lease_lost);
        }
        fresh
    }

    async fn run(self, every_ms: u64, stall: bool) {
        loop {
            Delay::from(Duration::from_millis(every_ms)).await;
            if self.shared.finished.get() || self.shared.client_gone.get() {
                return;
            }
            if !stall && !self.renew().await {
                return;
            }
        }
    }
}

struct Driver {
    gate: Rc<Gate>,
    request: RequestKey,
    epoch: i64,
    band: Band,
    attempt: String,
    route: Route,
    shared: Rc<Shared>,
    renewer: Renewer,
    renew_on_chunks: bool,
    out: sink::StreamSink,
}

enum End {
    Settled,
    Pending(PendingCause),
    LeaseLost,
}

fn broken(s: &Shared) -> End {
    if s.lease_lost.get() {
        End::LeaseLost
    } else if s.client_gone.get() {
        End::Pending(PendingCause::ClientGone)
    } else if s.cancel.get() {
        End::Pending(PendingCause::Cancelled)
    } else {
        End::Pending(PendingCause::StreamBroken)
    }
}

mod sink {
    use std::rc::Rc;

    use futures_channel::mpsc;
    use futures_util::SinkExt;
    use gannet_core::int::SafeUint;
    use gannet_core::receipt::{Receipt, RequestKey};
    use serde::Serialize;

    use super::{End, Renewer, Shared, broken, now};
    use crate::account::{PendingCause, RequestStatus};
    use crate::limits::Band;

    #[derive(Serialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub(super) enum OutputLine<'a> {
        Accepted {
            request: &'a RequestKey,
            attempt: &'a str,
            route: &'a str,
            band: Band,
            hold: &'a Receipt,
        },
        Chunk {
            attempt: &'a str,
            seq: u64,
            p_ts: Option<f64>,
            data: serde_json::Value,
        },
        ToolCall {
            attempt: &'a str,
            id: String,
            name: serde_json::Value,
            arguments: serde_json::Value,
        },
    }

    #[derive(Serialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub(super) enum ControlLine<'a> {
        Stopped {
            reason: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            expected: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            got: Option<&'a str>,
        },
        Pending {
            cause: PendingCause,
            status: Option<RequestStatus>,
        },
        Receipt {
            receipt: Receipt,
        },
        DuplicateUsage {
            result: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            sequence: Option<SafeUint>,
            #[serde(skip_serializing_if = "Option::is_none")]
            status: Option<u16>,
        },
    }

    #[derive(Serialize)]
    struct Stamped<T> {
        #[serde(flatten)]
        event: T,
        g_ts: f64,
    }

    pub(super) fn encode<T: Serialize>(event: T, g_ts: f64) -> Vec<u8> {
        let mut bytes =
            serde_json::to_vec(&Stamped { event, g_ts }).expect("a stream event always serializes");
        bytes.push(b'\n');
        bytes
    }

    pub(super) struct StreamSink {
        tx: mpsc::Sender<Vec<u8>>,
        shared: Rc<Shared>,
    }

    impl StreamSink {
        pub(super) fn new(tx: mpsc::Sender<Vec<u8>>, shared: Rc<Shared>) -> Self {
            Self { tx, shared }
        }

        async fn send(&mut self, bytes: Vec<u8>) -> bool {
            if self.tx.send(bytes).await.is_err() {
                self.shared.stop(&self.shared.client_gone);
                return false;
            }
            true
        }

        pub(super) async fn forward(
            &mut self,
            renewer: &Renewer,
            output: OutputLine<'_>,
        ) -> Result<(), End> {
            if !renewer.holds_lease().await {
                return Err(broken(&self.shared));
            }
            if !self.send(encode(output, now())).await {
                return Err(End::Pending(PendingCause::ClientGone));
            }
            Ok(())
        }

        pub(super) async fn control(&mut self, event: ControlLine<'_>) -> bool {
            self.send(encode(event, now())).await
        }

        pub(super) fn close(&mut self) {
            self.tx.close_channel();
        }
    }
}

use sink::{ControlLine, OutputLine};

impl Driver {
    async fn run(mut self, mut upstream: Response, hold: Receipt) {
        let accepted = OutputLine::Accepted {
            request: &self.request,
            attempt: &self.attempt,
            route: &self.route.id,
            band: self.band,
            hold: &hold,
        };
        let end = match upstream.stream() {
            Err(_) => End::Pending(PendingCause::StreamBroken),
            Ok(body) => match self.out.forward(&self.renewer, accepted).await {
                Ok(()) => self.pump(body).await,
                Err(end) => end,
            },
        };
        match end {
            End::Settled => {}
            End::LeaseLost => {
                self.out
                    .control(ControlLine::Stopped {
                        reason: "lease_lost",
                        expected: None,
                        got: None,
                    })
                    .await;
            }
            End::Pending(cause) => {
                let status: Option<RequestStatus> = self
                    .gate
                    .call_within(
                        account_deadline(&self.gate.env),
                        "abandon",
                        &AbandonIn {
                            request: self.request.clone(),
                            epoch: self.epoch,
                            cause,
                            forwarded: self.shared.forwarded.get(),
                            signal_aborted: self.shared.signal_at_detection.get(),
                        },
                    )
                    .await
                    .and_then(Result::ok);
                if !self.shared.client_gone.get() {
                    self.out
                        .control(ControlLine::Pending { cause, status })
                        .await;
                }
            }
        }
        self.shared.finished.set(true);
        self.out.close();
    }

    async fn pump(&mut self, mut body: worker::ByteStream) -> End {
        let mut buf: Vec<u8> = Vec::new();
        // A later record can contradict the first model. Stream output immediately,
        // but defer the debit until clean EOF. Keep one example of each replay result.
        let mut first: Option<SettleIn> = None;
        let mut repeated = None;
        let mut conflict = None;
        let limit = var_i64(&self.gate.env, "STREAM_SILENCE_TIMEOUT_MS", 120_000);
        let limit = Duration::from_millis(limit as u64);
        loop {
            // The limit counts only while the relay waits for the supplier, never for a slow client.
            let next = match select(body.next(), pin!(Delay::from(limit))).await {
                Either::Left((Some(next), _)) => next,
                Either::Left((None, _)) => break,
                // A cancel, a lost client or a lost lease aborted the call first, and is the cause.
                Either::Right(_) if self.shared.controller.signal().aborted() => {
                    return self.broken();
                }
                Either::Right(_) => {
                    self.shared.controller.abort();
                    return End::Pending(PendingCause::UpstreamUncertain);
                }
            };
            let Ok(bytes) = next else {
                return self.broken();
            };
            buf.extend_from_slice(&bytes);
            while let Some(i) = buf.iter().position(|b| *b == b'\n') {
                let raw: Vec<u8> = buf.drain(..=i).collect();
                if raw.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let Ok(parsed) = serde_json::from_slice::<SupplierLine>(&raw) else {
                    self.shared.controller.abort();
                    return self.broken();
                };
                match parsed {
                    SupplierLine::Chunk {
                        seq,
                        model,
                        p_ts,
                        data,
                    } => {
                        if model != self.route.model {
                            return self.substituted(&model).await;
                        }
                        let chunk = OutputLine::Chunk {
                            attempt: &self.attempt,
                            seq,
                            p_ts,
                            data,
                        };
                        if let Err(end) = self.out.forward(&self.renewer, chunk).await {
                            return end;
                        }
                        self.shared.forwarded.set(self.shared.forwarded.get() + 1);
                        if self.renew_on_chunks && !self.renewer.renew().await {
                            return self.broken();
                        }
                    }
                    SupplierLine::ToolCall {
                        id,
                        model,
                        name,
                        arguments,
                    } => {
                        if model != self.route.model {
                            return self.substituted(&model).await;
                        }
                        let tool_call = OutputLine::ToolCall {
                            attempt: &self.attempt,
                            id,
                            name,
                            arguments,
                        };
                        if let Err(end) = self.out.forward(&self.renewer, tool_call).await {
                            return end;
                        }
                        self.shared.forwarded.set(self.shared.forwarded.get() + 1);
                    }
                    SupplierLine::Usage {
                        model,
                        input,
                        output,
                        cached,
                    } => {
                        if model != self.route.model {
                            return self.substituted(&model).await;
                        }
                        let usage = Usage::Tokens {
                            input,
                            output,
                            cached,
                        };
                        match &first {
                            Some(original) if usage == original.usage => repeated = Some(usage),
                            Some(_) => conflict = Some(usage),
                            None => {
                                first = Some(SettleIn {
                                    request: self.request.clone(),
                                    epoch: self.epoch,
                                    attempt: self.attempt.clone(),
                                    model,
                                    usage,
                                });
                            }
                        }
                    }
                }
            }
        }
        if !buf.iter().all(u8::is_ascii_whitespace) || self.shared.controller.signal().aborted() {
            return self.broken();
        }
        let Some(mut input) = first else {
            return End::Pending(PendingCause::MissingUsage);
        };
        let deadline = account_deadline(&self.gate.env);
        let receipt = match self
            .gate
            .call_within::<_, Receipt>(deadline, "settle", &input)
            .await
        {
            Some(Ok(r)) => r,
            Some(Err(e)) if e.is("cancelled") => return End::Pending(PendingCause::Cancelled),
            Some(Err(e)) if e.status == 409 => {
                self.shared.stop(&self.shared.lease_lost);
                return End::LeaseLost;
            }
            Some(Err(_)) | None => return End::Pending(PendingCause::StreamBroken),
        };
        self.out.control(ControlLine::Receipt { receipt }).await;
        for usage in [repeated, conflict].into_iter().flatten() {
            input.usage = usage;
            let event = match self
                .gate
                .call_within::<_, Receipt>(deadline, "settle", &input)
                .await
            {
                Some(Ok(r)) => ControlLine::DuplicateUsage {
                    result: "original_receipt",
                    sequence: Some(r.sequence),
                    status: None,
                },
                Some(Err(e)) => ControlLine::DuplicateUsage {
                    result: "rejected",
                    sequence: None,
                    status: Some(e.status),
                },
                None => ControlLine::DuplicateUsage {
                    result: "rejected",
                    sequence: None,
                    status: Some(504),
                },
            };
            self.out.control(event).await;
        }
        End::Settled
    }

    fn broken(&self) -> End {
        broken(&self.shared)
    }

    async fn substituted(&mut self, model: &str) -> End {
        self.shared.controller.abort();
        self.out
            .control(ControlLine::Stopped {
                reason: "substitution",
                expected: Some(&self.route.model),
                got: Some(model),
            })
            .await;
        End::Pending(PendingCause::Substitution)
    }
}

/// The response body. While the driver has nothing to say it emits a keepalive line
/// every `keepalive_ms`, so a dropped client fails a write within that interval.
struct Out {
    rx: mpsc::Receiver<Vec<u8>>,
    keepalive_ms: Option<u64>,
    timer: Option<Pin<Box<Delay>>>,
    shared: Rc<Shared>,
}

impl Stream for Out {
    type Item = Result<Vec<u8>, worker::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        match self.rx.poll_next_unpin(cx) {
            Poll::Ready(Some(bytes)) => {
                self.timer = None;
                return Poll::Ready(Some(Ok(bytes)));
            }
            Poll::Ready(None) => return Poll::Ready(None),
            Poll::Pending => {}
        }
        let Some(ms) = self.keepalive_ms else {
            return Poll::Pending;
        };
        let timer = self
            .timer
            .get_or_insert_with(|| Box::pin(Delay::from(Duration::from_millis(ms))));
        if timer.as_mut().poll(cx).is_ready() {
            self.timer = None;
            let keepalive = line(serde_json::json!({ "type": "keepalive", "g_ts": now() }));
            return Poll::Ready(Some(Ok(keepalive)));
        }
        Poll::Pending
    }
}

impl Drop for Out {
    fn drop(&mut self) {
        if !self.shared.finished.get() {
            self.shared.stop(&self.shared.client_gone);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::sink::{ControlLine, OutputLine, encode};
    use crate::account::PendingCause;
    use gannet_core::int::SafeUint;

    #[test]
    fn stream_lines_keep_wire_format() {
        let chunk: serde_json::Value = serde_json::from_slice(&encode(
            OutputLine::Chunk {
                attempt: "r1#1",
                seq: 1,
                p_ts: Some(12.5),
                data: serde_json::json!("hi"),
            },
            99.0,
        ))
        .expect("valid json");
        assert_eq!(
            chunk,
            serde_json::json!({
                "type": "chunk",
                "attempt": "r1#1",
                "seq": 1,
                "p_ts": 12.5,
                "data": "hi",
                "g_ts": 99.0,
            })
        );

        let tool: serde_json::Value = serde_json::from_slice(&encode(
            OutputLine::ToolCall {
                attempt: "r1#1",
                id: "c1".into(),
                name: serde_json::json!("lookup"),
                arguments: serde_json::json!({ "q": "a" }),
            },
            100.0,
        ))
        .expect("valid json");
        assert_eq!(
            tool,
            serde_json::json!({
                "type": "tool_call",
                "attempt": "r1#1",
                "id": "c1",
                "name": "lookup",
                "arguments": { "q": "a" },
                "g_ts": 100.0,
            })
        );

        let stopped: serde_json::Value = serde_json::from_slice(&encode(
            ControlLine::Stopped {
                reason: "lease_lost",
                expected: None,
                got: None,
            },
            101.0,
        ))
        .expect("valid json");
        assert_eq!(
            stopped,
            serde_json::json!({ "type": "stopped", "reason": "lease_lost", "g_ts": 101.0 })
        );

        let pending: serde_json::Value = serde_json::from_slice(&encode(
            ControlLine::Pending {
                cause: PendingCause::MissingUsage,
                status: None,
            },
            102.0,
        ))
        .expect("valid json");
        assert_eq!(
            pending,
            serde_json::json!({
                "type": "pending",
                "cause": "missing_usage",
                "status": null,
                "g_ts": 102.0,
            })
        );

        let dup: serde_json::Value = serde_json::from_slice(&encode(
            ControlLine::DuplicateUsage {
                result: "original_receipt",
                sequence: Some(SafeUint::try_from(7_i64).expect("safe")),
                status: None,
            },
            103.0,
        ))
        .expect("valid json");
        assert_eq!(
            dup,
            serde_json::json!({
                "type": "duplicate_usage",
                "result": "original_receipt",
                "sequence": 7,
                "g_ts": 103.0,
            })
        );
    }
}
