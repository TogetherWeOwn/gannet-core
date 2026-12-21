//! Synthetic managed machines. The account transaction owns admission, supplier
//! simulation and the ledger. A missing reply never frees a slot or authorizes a retry.
mod rates;
mod supplier;

use super::{
    AccessError, AccountId, Amount, ApiKey, Band, BurstAsk, Catalog, Fail, Hold, Item, Ledger,
    LedgerError, PRICE_VERSION, PendingReason, ReleaseReason, RequestKey, Role, Scope, SqlStorage,
    Status, Usage, UserId, access, burst_used, event, limits, plan as settings_for, policy,
    spend_sync,
};
use crate::ledger::ComputerFee;
use gannet_core::catalog::MachineSize;
use gannet_core::plan::{self, Seats, TierId};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Included, Unbounded};
use supplier::{Attempt, Fault, Probe};
use worker::Url;

const DAY: i64 = 86_400;
/// Jobs in one bounded reply. With the longest IDs and lost stops they take 146 kB.
const PAGE: usize = 100;
const UNKNOWN: Fail = Fail::Http(404, "unknown_resource");
const INCONSISTENT: Fail = Fail::Http(503, "computer_evidence_missing");

fn daily() -> Amount {
    Amount::from_pico(80_000_000_000).expect("eight cents")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Command {
    expected_user: Option<UserId>,
    request: RequestKey,
    action: Action,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Create {
        size: MachineSize,
        seconds: u32,
        max_fee: Amount,
    },
    Fork {
        source: RequestKey,
        seconds: u32,
        max_fee: Amount,
    },
    Resume {
        source: RequestKey,
        seconds: u32,
        max_fee: Amount,
    },
    Stop {
        source: RequestKey,
    },
    Remove {
        source: RequestKey,
    },
    Snapshot {
        source: RequestKey,
        name: String,
        max_fee: Amount,
    },
    Renew {
        source: RequestKey,
        max_fee: Amount,
    },
    DeleteSnapshot {
        source: RequestKey,
    },
}

/// The largest whole view a caller can read, from its `max_bytes`. `after` is the last job
/// of the page before. It selects rows and grants nothing.
pub(super) struct Bound {
    max_bytes: usize,
    after: Option<RequestKey>,
}

impl Bound {
    const NONE: Self = Self {
        max_bytes: usize::MAX,
        after: None,
    };

    /// Callers that send no `max_bytes` get the whole view, as before.
    pub(super) fn parse(url: &Url) -> Result<Option<Self>, Fail> {
        let find = |name: &str| {
            url.query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        let invalid = Fail::Http(400, "invalid_request");
        let Some(max) = find("max_bytes") else {
            return Ok(None);
        };
        let (Ok(max_bytes), Ok(after)) = (
            max.parse(),
            find("after").map(RequestKey::parse).transpose(),
        ) else {
            return Err(invalid);
        };
        Ok(Some(Self { max_bytes, after }))
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Control {
    at: Option<i64>,
    spare: Option<bool>,
    isolated: Option<bool>,
    fault: Option<Fault>,
    probe: Option<Probe>,
    // Conflicting inventory is a review case until the simulator can attest again.
    conflicting: Option<bool>,
}

#[derive(Default, Serialize, Deserialize)]
struct Simulation {
    at: Option<i64>,
    spare: bool,
    unisolated: bool,
    conflicting: bool,
    fault: Fault,
}

#[derive(PartialEq, Eq, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Running,
    Pending,
    Kept,
    Removed,
    Refused,
}

#[derive(Serialize, Deserialize)]
struct Run {
    id: RequestKey,
    actor: UserId,
    size: MachineSize,
    state: State,
    start: Option<i64>,
    stop: Option<i64>,
    expires: i64,
    fee: Amount,
    fresh: bool,
}

impl Run {
    fn active(&self) -> bool {
        matches!(self.state, State::Running | State::Pending)
    }
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    id: RequestKey,
    actor: UserId,
    name: String,
    size: MachineSize,
    expires: i64,
    paid: bool,
}

#[derive(Serialize, Deserialize)]
struct Retention {
    id: RequestKey,
    actor: UserId,
    snapshot: RequestKey,
    fee: Amount,
}

enum Purchase {
    Runtime { base: Amount, fee: Amount },
    SnapshotDay,
}

// Prefixes in the existing account-local key/value table keep old readers
// compatible. Store separate immutable commands, effects and supplier records.
#[derive(Deserialize)]
struct Row {
    k: String,
    v: String,
}

fn records<T: DeserializeOwned>(
    sql: &SqlStorage,
    prefix: &str,
) -> Result<BTreeMap<RequestKey, T>, Fail> {
    let glob = format!("vm1/{prefix}/*");
    let rows: Vec<Row> = sql
        .exec(
            "SELECT k,v FROM gateway_meta WHERE k GLOB ?1",
            vec![glob.into()],
        )?
        .to_array()?;
    rows.into_iter()
        .map(|row| {
            let id = RequestKey::parse(row.k.rsplit('/').next().ok_or(INCONSISTENT)?)
                .map_err(|_| INCONSISTENT)?;
            Ok((id, serde_json::from_str(&row.v).map_err(|_| INCONSISTENT)?))
        })
        .collect()
}

fn save(sql: &SqlStorage, kind: &str, id: &RequestKey, data: &impl Serialize) -> Result<(), Fail> {
    sql.exec(
        "INSERT INTO gateway_meta(k,v) VALUES(?1,?2) ON CONFLICT(k) DO UPDATE SET v=excluded.v",
        vec![
            format!("vm1/{kind}/{id}").into(),
            serde_json::to_string(data)?.into(),
        ],
    )?;
    Ok(())
}

pub(super) fn owns(sql: &SqlStorage, request: &RequestKey) -> Result<bool, Fail> {
    Ok(!command(sql, request)?.is_empty())
}

fn command(sql: &SqlStorage, id: &RequestKey) -> Result<Vec<Row>, Fail> {
    Ok(sql
        .exec(
            "SELECT k,v FROM gateway_meta WHERE k=?1",
            vec![format!("vm1/command/{id}").into()],
        )?
        .to_array()?)
}

fn visible(member: &access::Member, actor: &UserId) -> bool {
    member.role == Role::Owner || member.user == *actor
}

fn valid(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

struct Book<'a> {
    sql: &'a SqlStorage,
    account: &'a AccountId,
    ledger: &'a Ledger,
    now_ms: i64,
    now: i64,
    sim: Simulation,
    runs: BTreeMap<RequestKey, Run>,
    supply: BTreeMap<RequestKey, Attempt>,
    snapshots: BTreeMap<RequestKey, Snapshot>,
}

impl<'a> Book<'a> {
    fn open(
        sql: &'a SqlStorage,
        account: &'a AccountId,
        ledger: &'a Ledger,
        now_ms: i64,
    ) -> Result<Self, Fail> {
        let rows: Vec<Row> = sql
            .exec("SELECT k,v FROM gateway_meta WHERE k='vm1/control'", None)?
            .to_array()?;
        let sim: Simulation = rows
            .first()
            .map(|row| serde_json::from_str(&row.v))
            .transpose()?
            .unwrap_or_default();
        let runs = records::<Run>(sql, "run")?;
        let supply = records::<Attempt>(sql, "attempt")?;
        // Never turn a previously confirmed allocation into a no-charge
        // refusal just because restored inventory lost its start time.
        if supply.len() != runs.len()
            || runs.iter().any(|(id, r)| {
                supply.get(id).is_none_or(|a| {
                    a.tenant != *account
                        || r.id != *id
                        || a.attempt != format!("{account}/attempt/{id}")
                        || a.size != r.size
                        || (r.start.is_some() && r.start != a.start)
                        || r.stop.is_some_and(|stop| stop != a.stop)
                        || (a.start.is_none() && !a.removed)
                        || (r.active() && a.start.is_some() && a.removed)
                        || !a.machine.starts_with(&format!("{account}/vm/"))
                        || (r.fresh && a.machine != format!("{account}/vm/{id}"))
                        || (!r.fresh
                            && a.source
                                .as_ref()
                                .and_then(|parent| supply.get(parent))
                                .is_none_or(|parent| parent.machine != a.machine))
                })
            })
        {
            return Err(INCONSISTENT);
        }
        Ok(Self {
            sql,
            account,
            ledger,
            now_ms,
            now: sim.at.unwrap_or(now_ms / 1000),
            sim,
            runs,
            supply,
            snapshots: records(sql, "snapshot")?,
        })
    }

    fn set_control(&mut self, c: Control, clock: bool) -> Result<Option<Probe>, Fail> {
        if let Some(at) = c.at {
            if !clock
                || !(0..=4_000_000_000).contains(&at)
                || self.sim.at.is_some_and(|prev| at < prev)
                || (self.sim.at.is_none() && !self.runs.is_empty())
            {
                return Err(Fail::Http(400, "invalid_clock"));
            }
            self.sim.at = Some(at);
            self.now = at;
        }
        if let Some(spare) = c.spare {
            self.sim.spare = spare;
        }
        if let Some(isolated) = c.isolated {
            self.sim.unisolated = !isolated;
        }
        if let Some(conflict) = c.conflicting {
            self.sim.conflicting = conflict;
        }
        if let Some(fault) = c.fault {
            self.sim.fault = fault;
        }
        Ok(c.probe)
    }

    fn save_control(&self) -> Result<(), Fail> {
        self.sql.exec("INSERT INTO gateway_meta(k,v) VALUES('vm1/control',?1) ON CONFLICT(k) DO UPDATE SET v=excluded.v",
            vec![serde_json::to_string(&self.sim)?.into()])?;
        Ok(())
    }

    fn blocked(&self) -> bool {
        self.sim.unisolated
            || self.sim.conflicting
            || self.runs.values().any(|r| r.state == State::Pending)
    }

    fn active(&self) -> u64 {
        self.runs.values().filter(|r| r.active()).count() as u64
    }

    fn next_alarm(&self) -> Option<i64> {
        if self.sim.at.is_some() {
            return None;
        }
        self.runs
            .values()
            .filter_map(|r| match r.state {
                State::Running => Some(r.expires),
                State::Kept => Some(r.stop? + DAY),
                State::Pending if !self.sim.conflicting && !self.sim.unisolated => {
                    Some(self.supply[&r.id].report_at)
                }
                _ => None,
            })
            .chain(
                self.snapshots
                    .values()
                    .filter(|s| s.paid)
                    .map(|s| s.expires),
            )
            .min()
            .map(|s| s * 1000)
    }

    fn refresh(&mut self) -> Result<(), Fail> {
        let now = self.now;
        for (id, run) in &mut self.runs {
            let a = self.supply.get_mut(id).ok_or(INCONSISTENT)?;
            match run.state {
                State::Removed | State::Refused => continue,
                State::Running | State::Pending if self.sim.unisolated => {
                    a.isolate(now);
                    save(self.sql, "attempt", id, a)?;
                }
                State::Running if a.stop_requested.is_none() => {
                    if now < run.expires {
                        continue;
                    }
                    a.stop(now.min(run.expires), &std::mem::take(&mut self.sim.fault));
                    save(self.sql, "attempt", id, a)?;
                }
                _ => {}
            }
            if run.active() {
                if self.sim.unisolated || self.sim.conflicting || now < a.report_at {
                    if run.state == State::Pending {
                        continue;
                    }
                    self.ledger.mark_pending(
                        id,
                        &event("vm-pending", id),
                        PendingReason::UsageUnknown,
                    )?;
                    run.state = State::Pending;
                } else if let Some(start) = a.start {
                    if run.start.is_some_and(|known| known != start)
                        || a.stop < start
                        || a.stop > run.expires
                    {
                        return Err(INCONSISTENT);
                    }
                    if run.start.is_none() && now < a.stop {
                        // A lost allocation is found running. Stop it before admitting
                        // any replacement, even if the caller has since been revoked.
                        a.stop(now, &Fault::None);
                        save(self.sql, "attempt", id, a)?;
                    }
                    run.start = Some(start);
                    if now < a.stop {
                        return Err(INCONSISTENT);
                    }
                    let fee = (run.fee != Amount::ZERO).then_some(ComputerFee::Start(run.fee));
                    self.ledger.settle_with_fee(
                        id,
                        &event("vm-settle", id),
                        &Usage::MachineSeconds((a.stop - start) as u64),
                        Band::Base,
                        fee,
                    )?;
                    run.stop = Some(a.stop);
                    run.state = State::Kept;
                } else {
                    self.ledger.release(
                        id,
                        &event("vm-release", id),
                        ReleaseReason::ReconciledNoCharge,
                    )?;
                    run.state = State::Refused;
                    run.fee = Amount::ZERO;
                }
                spend_sync(self.sql, self.ledger, id, self.now_ms)?;
                save(self.sql, "run", id, run)?;
            }
            if run.state == State::Kept && now >= run.stop.ok_or(INCONSISTENT)? + DAY {
                run.state = State::Removed;
                a.removed = true;
                save(self.sql, "run", id, run)?;
                save(self.sql, "attempt", id, a)?;
            }
        }
        for s in self
            .snapshots
            .values()
            .filter(|s| s.paid && s.expires <= now)
        {
            self.sql.exec(
                "DELETE FROM gateway_meta WHERE k=?1",
                vec![format!("vm1/snapshot/{}", s.id).into()],
            )?;
        }
        self.snapshots.retain(|_, s| !s.paid || s.expires > now);
        Ok(())
    }

    fn reserve(
        &self,
        key: &ApiKey,
        fingerprint: &str,
        request: &RequestKey,
        item: Item,
        purchase: Purchase,
    ) -> Result<(), Fail> {
        let (holder, prior) = access::admit(self.sql, self.account, key, request, &item)?;
        if prior.is_some() {
            return Err(AccessError::Conflict.into());
        }
        let (base, fee) = match purchase {
            Purchase::Runtime { base, fee } => (base, fee),
            Purchase::SnapshotDay => (Amount::ZERO, daily()),
        };
        let max = base.checked_add(fee).map_err(LedgerError::from)?;
        access::caps(self.sql, self.now_ms, &holder, max)?;
        let receipt = self.ledger.hold(
            request,
            &Hold {
                price_version: PRICE_VERSION.into(),
                item,
                max,
                surcharge: fee,
            },
        )?;
        if matches!(receipt.status, Status::Denied { .. }) {
            return Err(Fail::Http(402, "insufficient_funds"));
        }
        // A prepaid day closes in this transaction. Give M4 its full history
        // so the spend counts against caps without taking another job slot.
        if matches!(purchase, Purchase::SnapshotDay) {
            self.ledger.settle_with_fee(
                request,
                &event("vm-day", request),
                &Usage::MachineSeconds(0),
                Band::Base,
                Some(ComputerFee::SnapshotDay(fee)),
            )?;
        }
        access::reserved(
            self.sql,
            self.now_ms,
            &holder,
            key.id(),
            request,
            fingerprint,
            &self.ledger.receipts(request)?,
        )
    }

    fn price(&self, member: &access::Member) -> Result<Price, Fail> {
        let settings = settings_for(self.sql)?;
        let tier = TierId::ALL
            .into_iter()
            .find(|t| t.seat_price() == settings.seat_price)
            .ok_or(INCONSISTENT)?;
        let seats =
            Seats::new(settings.members.max(settings.purchased)).map_err(|_| INCONSISTENT)?;
        let limits = plan::quote(tier, seats).map_err(|_| INCONSISTENT)?.limits;
        let history: Vec<_> = self
            .runs
            .values()
            .filter(|r| r.fresh)
            .filter_map(|r| r.start)
            .collect();
        let paid = settings.burst_enabled && policy::may_burst(member.role, member.burst);
        let (fee, retry) = rates::quote(limits.starts, &history, self.now, paid);
        let saved = self.snapshots.values().filter(|s| !s.paid).count() as u64;
        let storage = if saved < limits.saved_slots.get() {
            Amount::ZERO
        } else {
            daily()
        };
        Ok(Price {
            tier,
            limits,
            fee,
            retry,
            storage,
        })
    }

    fn act(&mut self, member: &access::Member, key: &ApiKey, cmd: Command) -> Result<(), Fail> {
        if cmd
            .expected_user
            .as_ref()
            .is_some_and(|user| *user != member.user)
        {
            return Err(AccessError::Forbidden.into());
        }
        let id = cmd.request;
        if !valid(id.as_str()) {
            return Err(Fail::Http(400, "invalid_request"));
        }
        let fingerprint = serde_json::to_string(&(&member.user, &cmd.action))?;
        if let Some(prior) = command(self.sql, &id)?.first() {
            if prior.v != fingerprint {
                return Err(AccessError::Conflict.into());
            }
            return Ok(());
        }
        if self
            .ledger
            .receipt_json(&super::EventKey::from(&id))?
            .is_some()
        {
            return Err(AccessError::Conflict.into());
        }
        // M7 publishes this account-local UTC deadline. Never let a paused
        // subscription prevent a stop, removal, evidence read or replay.
        if !matches!(
            cmd.action,
            Action::Stop { .. } | Action::Remove { .. } | Action::DeleteSnapshot { .. }
        ) {
            let pause: Vec<Row> = self
                .sql
                .exec("SELECT k,v FROM gateway_meta WHERE k='billing_stop'", None)?
                .to_array()?;
            if let Some(deadline) = pause.first()
                && self.now_ms >= deadline.v.parse::<i64>().map_err(|_| INCONSISTENT)?
            {
                return Err(Fail::Http(409, "billing_reconciliation"));
            }
        }
        let price = self.price(member)?;
        let source_run = |source: &RequestKey| {
            self.runs
                .get(source)
                .filter(|r| visible(member, &r.actor))
                .ok_or(UNKNOWN)
        };
        let source_snapshot = |source: &RequestKey| {
            self.snapshots
                .get(source)
                .filter(|s| visible(member, &s.actor))
                .ok_or(UNKNOWN)
        };
        let now = self.now;
        match &cmd.action {
            Action::Create {
                seconds, max_fee, ..
            }
            | Action::Fork {
                seconds, max_fee, ..
            }
            | Action::Resume {
                seconds, max_fee, ..
            } => {
                if self.blocked() {
                    return Err(Fail::Http(409, "reconciliation_required"));
                }
                if !(1..=604_800).contains(seconds) {
                    return Err(Fail::Http(400, "invalid_duration"));
                }
                let (size, source, reuse) = match &cmd.action {
                    Action::Create { size, .. } => (*size, None, None),
                    Action::Fork { source, .. } => {
                        let parent = source_run(source)?;
                        if !matches!(parent.state, State::Running | State::Kept) {
                            return Err(UNKNOWN);
                        }
                        (parent.size, Some(source), None)
                    }
                    Action::Resume { source, .. } if self.snapshots.contains_key(source) => {
                        (source_snapshot(source)?.size, Some(source), None)
                    }
                    Action::Resume { source, .. } => {
                        let parent = source_run(source)?;
                        if parent.state != State::Kept {
                            return Err(UNKNOWN);
                        }
                        (parent.size, Some(source), Some(source))
                    }
                    _ => unreachable!(),
                };
                if !price.tier.plan().machine_sizes.contains(&size) {
                    return Err(AccessError::Forbidden.into());
                }
                if self.active() >= price.limits.computers.get() {
                    return Err(Fail::Http(429, "computer_limit"));
                }
                policy::job(member.jobs, access::running(self.sql, &member.user)?)
                    .map_err(AccessError::from)?;
                let fee = if reuse.is_some() {
                    Amount::ZERO
                } else {
                    price.fee.ok_or(Fail::Http(429, "start_limit"))?
                };
                if fee > *max_fee {
                    return Err(Fail::Http(409, "quote_changed"));
                }
                if fee != Amount::ZERO {
                    policy::burst(&BurstAsk {
                        permitted: policy::may_burst(member.role, member.burst),
                        allowance: access::allowance(self.sql)?,
                        used: burst_used(self.sql, self.account)?,
                        surcharge: fee,
                        wallet: self.ledger.balance()?.wallet,
                        spare: self.sim.spare,
                    })
                    .map_err(AccessError::from)?;
                }
                let item = Item::Machine { size };
                let lines = Catalog::current()
                    .price(&item, &Usage::MachineSeconds(u64::from(*seconds)))
                    .map_err(LedgerError::from)?;
                let base = limits::total(&lines).map_err(LedgerError::from)?;
                self.reserve(
                    key,
                    &fingerprint,
                    &id,
                    item,
                    Purchase::Runtime { base, fee },
                )?;
                let expires = now + i64::from(*seconds);
                let fault = std::mem::take(&mut self.sim.fault);
                let attempt = Attempt::allocate(
                    self.account,
                    &id,
                    source,
                    reuse.map(|s| &self.supply[s]),
                    size,
                    now..expires,
                    &fault,
                );
                if let Some(old) = reuse
                    && (attempt.start.is_some() || matches!(fault, Fault::MissingKept { .. }))
                {
                    self.remove(old)?;
                }
                let mut run = Run {
                    id: id.clone(),
                    actor: member.user.clone(),
                    size,
                    state: State::Running,
                    start: attempt.start,
                    stop: None,
                    expires,
                    fee,
                    fresh: reuse.is_none(),
                };
                if attempt.report_at > now {
                    run.state = State::Pending;
                    run.start = None;
                    self.ledger.mark_pending(
                        &id,
                        &event("vm-pending", &id),
                        PendingReason::UsageUnknown,
                    )?;
                    spend_sync(self.sql, self.ledger, &id, self.now_ms)?;
                } else if attempt.start.is_none() {
                    run.state = State::Refused;
                    run.fee = Amount::ZERO;
                    self.ledger.release(
                        &id,
                        &event("vm-release", &id),
                        ReleaseReason::NotDispatched,
                    )?;
                    spend_sync(self.sql, self.ledger, &id, self.now_ms)?;
                }
                save(self.sql, "attempt", &id, &attempt)?;
                save(self.sql, "run", &id, &run)?;
                self.supply.insert(id.clone(), attempt);
                self.runs.insert(id.clone(), run);
            }
            Action::Stop { source } => {
                if source_run(source)?.state != State::Running {
                    return Err(Fail::Http(409, "not_running"));
                }
                let attempt = self.supply.get_mut(source).ok_or(INCONSISTENT)?;
                attempt.stop(now, &std::mem::take(&mut self.sim.fault));
                save(self.sql, "attempt", source, attempt)?;
                self.refresh()?;
            }
            Action::Remove { source } => {
                if source_run(source)?.state != State::Kept {
                    return Err(Fail::Http(409, "stop_required"));
                }
                self.remove(source)?;
            }
            Action::Snapshot {
                source,
                name,
                max_fee,
            } => {
                if self.blocked() {
                    return Err(Fail::Http(409, "reconciliation_required"));
                }
                let parent = source_run(source)?;
                if !matches!(parent.state, State::Kept | State::Running) || !valid(name) {
                    return Err(Fail::Http(400, "invalid_snapshot"));
                }
                if self.snapshots.values().any(|s| s.name == *name) {
                    return Err(AccessError::Conflict.into());
                }
                if price.limits.saved_slots.get() == 0 {
                    return Err(AccessError::Forbidden.into());
                }
                let mut snapshot = Snapshot {
                    id: id.clone(),
                    actor: member.user.clone(),
                    name: name.clone(),
                    size: parent.size,
                    expires: 0,
                    paid: price.storage != Amount::ZERO,
                };
                if snapshot.paid {
                    self.retain(key, &member.user, &fingerprint, &id, &snapshot, *max_fee)?;
                    snapshot.expires = now + DAY;
                }
                save(self.sql, "snapshot", &id, &snapshot)?;
                self.snapshots.insert(id.clone(), snapshot);
            }
            Action::Renew { source, max_fee } => {
                let snapshot = source_snapshot(source)?;
                if self.blocked() || !snapshot.paid || price.limits.saved_slots.get() == 0 {
                    return Err(AccessError::Forbidden.into());
                }
                if snapshot.expires > now + DAY {
                    return Err(Fail::Http(409, "already_renewed"));
                }
                self.retain(key, &member.user, &fingerprint, &id, snapshot, *max_fee)?;
                let s = self.snapshots.get_mut(source).ok_or(UNKNOWN)?;
                s.expires += DAY;
                save(self.sql, "snapshot", source, s)?;
            }
            Action::DeleteSnapshot { source } => {
                source_snapshot(source)?;
                self.snapshots.remove(source);
                self.sql.exec(
                    "DELETE FROM gateway_meta WHERE k=?1",
                    vec![format!("vm1/snapshot/{source}").into()],
                )?;
            }
        }
        self.sql.exec(
            "INSERT INTO gateway_meta(k,v) VALUES(?1,?2)",
            vec![format!("vm1/command/{id}").into(), fingerprint.into()],
        )?;
        Ok(())
    }

    fn remove(&mut self, id: &RequestKey) -> Result<(), Fail> {
        let run = self.runs.get_mut(id).ok_or(UNKNOWN)?;
        run.state = State::Removed;
        let attempt = self.supply.get_mut(id).ok_or(INCONSISTENT)?;
        attempt.removed = true;
        save(self.sql, "run", id, run)?;
        save(self.sql, "attempt", id, attempt)
    }

    fn retain(
        &self,
        key: &ApiKey,
        actor: &UserId,
        fingerprint: &str,
        id: &RequestKey,
        snapshot: &Snapshot,
        max_fee: Amount,
    ) -> Result<(), Fail> {
        if daily() > max_fee {
            return Err(Fail::Http(409, "quote_changed"));
        }
        let item = Item::Machine {
            size: snapshot.size,
        };
        self.reserve(key, fingerprint, id, item, Purchase::SnapshotDay)?;
        save(
            self.sql,
            "day",
            id,
            &Retention {
                id: id.clone(),
                actor: actor.clone(),
                snapshot: snapshot.id.clone(),
                fee: daily(),
            },
        )
    }

    fn receipts(&self, id: &RequestKey) -> Result<Vec<Value>, Fail> {
        let receipts = self.ledger.receipts(id)?;
        if receipts.is_empty()
            || receipts
                .iter()
                .any(|r| r.account != *self.account || r.request != *id)
        {
            return Err(INCONSISTENT);
        }
        receipts
            .iter()
            .map(|r| {
                let raw = self.ledger.receipt_json(&r.event)?.ok_or(INCONSISTENT)?;
                serde_json::from_str(&raw).map_err(|_| INCONSISTENT)
            })
            .collect()
    }

    fn job(&self, r: &Run) -> Result<Value, Fail> {
        Ok(
            json!({"id":r.id,"size":r.size,"state":r.state,"start":r.start,"stop":r.stop,
                "expires":r.expires,"fee":r.fee,"receipts":self.receipts(&r.id)?}),
        )
    }

    /// Everything this member can see, or nothing if that takes more than `max_bytes`.
    fn view(&self, member: &access::Member, max_bytes: usize) -> Result<Option<Value>, Fail> {
        let price = self.price(member)?;
        let sizes = price.tier.plan().machine_sizes;
        let mut left = max_bytes;
        let mut runs = Vec::new();
        for r in self.runs.values().filter(|r| visible(member, &r.actor)) {
            let row = self.job(r)?;
            let Some(rest) = left.checked_sub(row.to_string().len()) else {
                return Ok(None);
            };
            left = rest;
            runs.push(row);
        }
        let mut storage = Vec::new();
        for day in records::<Retention>(self.sql, "day")?
            .into_values()
            .filter(|d| visible(member, &d.actor))
        {
            let row = json!({"id":day.id,"snapshot":day.snapshot,"fee":day.fee,"receipts":self.receipts(&day.id)?});
            let Some(rest) = left.checked_sub(row.to_string().len()) else {
                return Ok(None);
            };
            left = rest;
            storage.push(row);
        }
        let snapshots:Vec<_> = self.snapshots.values().filter(|s|visible(member,&s.actor))
            .map(|s|json!({"id":s.id,"size":s.size,"name":s.name,"expires":s.expires,"paid":s.paid})).collect();
        let view = json!({
            "contract":"gannet.computers.v1","account":self.account,"user":member.user,"as_of":self.now,
            "balance":self.ledger.balance()?,"active":self.active(),"limit":price.limits.computers,
            "starts":price.limits.starts,"saved_slots":price.limits.saved_slots,
            "sizes":Catalog::current().machines.iter().filter(|m| sizes.contains(&m.size)).collect::<Vec<_>>(),
            "next_fee":price.fee,"retry_at":price.retry,"snapshot_fee":price.storage,"extra_day":daily(),
            "blocked":self.blocked(),"runs":runs,"snapshots":snapshots,"storage":storage,
        });
        Ok((view.to_string().len() <= max_bytes).then_some(view))
    }

    /// The job a Stop named, or else one page of the jobs this member can stop or must wait
    /// for. Its size never depends on the history, the snapshots or the other jobs.
    fn jobs(
        &self,
        member: &access::Member,
        after: Option<&RequestKey>,
        stopped: Option<&RequestKey>,
    ) -> Result<Value, Fail> {
        let range = match stopped {
            Some(id) => (Included(id), Included(id)),
            None => (after.map_or(Unbounded, Excluded), Unbounded),
        };
        let mut found = self
            .runs
            .range(range)
            .map(|(_, r)| r)
            .filter(|r| visible(member, &r.actor) && (stopped.is_some() || r.active()));
        let page: Vec<_> = found.by_ref().take(PAGE).collect();
        let next = found.next().and(page.last()).map(|r| &r.id);
        let runs = page
            .iter()
            .map(|r| self.job(r))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(json!({
            "contract":"gannet.computers.jobs.v1","account":self.account,"user":member.user,
            "as_of":self.now,"active":self.active(),"blocked":self.blocked(),"runs":runs,"next":next,
        }))
    }

    fn audit(&mut self, probe: Option<Probe>) -> Result<Value, Fail> {
        if let Some(probe) = probe {
            if self.blocked() {
                return Err(AccessError::Forbidden.into());
            }
            let id = probe.request.clone();
            let a = self.supply.get_mut(&id).ok_or(UNKNOWN)?;
            let guest = a.probe(self.now, probe)?;
            save(self.sql, "attempt", &id, a)?;
            return Ok(json!(guest));
        }
        let attempts:Vec<_> = self.supply.iter().map(|(id,a)|json!({
            "request":id,"record":a,"running":a.start.is_some() && self.now<a.stop && !a.removed,
            "supplier_runtime_cost":a.cost(self.now),
        })).collect();
        Ok(json!({"attempts":attempts,"snapshots":self.snapshots.len(),"blocked":self.blocked()}))
    }
}

struct Price {
    tier: TierId,
    limits: plan::Limits,
    fee: Option<Amount>,
    retry: Option<i64>,
    storage: Amount,
}

pub(super) enum Operation {
    User(ApiKey, Option<Command>, Option<Bound>),
    Control(Control, bool),
}

pub(super) fn handle(
    sql: &SqlStorage,
    ledger: &Ledger,
    account: &AccountId,
    now: i64,
    op: Operation,
) -> Result<(Value, Option<i64>), Fail> {
    let (book, view) = match op {
        Operation::Control(c, clock) => {
            let mut book = Book::open(sql, account, ledger, now)?;
            let probe = book.set_control(c, clock)?;
            book.refresh()?;
            let view = book.audit(probe)?;
            (book, view)
        }
        Operation::User(key, cmd, bound) => {
            let (member, scope) = access::authenticate(sql, account, &key)?;
            if scope == Scope::Models {
                return Err(AccessError::Forbidden.into());
            }
            let mut book = Book::open(sql, account, ledger, now)?;
            book.refresh()?;
            let stopped = match &cmd {
                Some(Command {
                    action: Action::Stop { source },
                    ..
                }) => Some(source.clone()),
                _ => None,
            };
            if let Some(cmd) = cmd {
                book.act(&member, &key, cmd)?;
            }
            let Bound { max_bytes, after } = bound.unwrap_or(Bound::NONE);
            // A page after the first one is only for jobs, so don't build the whole view.
            let whole = match after {
                Some(_) => None,
                None => book.view(&member, max_bytes)?,
            };
            let view = match whole {
                Some(view) => view,
                None => book.jobs(&member, after.as_ref(), stopped.as_ref())?,
            };
            (book, view)
        }
    };
    book.save_control()?;
    Ok((view, book.next_alarm()))
}

pub(super) fn recover(
    sql: &SqlStorage,
    ledger: &Ledger,
    account: &AccountId,
    now: i64,
) -> Result<Option<i64>, Fail> {
    let mut book = Book::open(sql, account, ledger, now)?;
    if book.runs.is_empty() && book.snapshots.is_empty() {
        return Ok(None);
    }
    book.refresh()?;
    book.save_control()?;
    Ok(book.next_alarm())
}

pub(super) fn guarded(
    sql: &SqlStorage,
    account: &AccountId,
    ledger: &Ledger,
    now: i64,
) -> Result<bool, Fail> {
    // Apply the same one-to-one inventory and tenant checks as recovery.
    let book = Book::open(sql, account, ledger, now)?;
    let paid = book.runs.values().any(|r| r.fee != Amount::ZERO);
    Ok(!book.blocked()
        && !book
            .runs
            .values()
            .any(|r| r.active() || r.state == State::Kept)
        && book.supply.values().all(|a| a.removed)
        && book.snapshots.is_empty()
        && (!paid || access::allowance(sql)?.is_none()))
}

/// M5 and machines share one premium allowance. A stopped run must still
/// have its matching settlement. Missing or contradictory receipts block spend.
pub(super) fn premium(sql: &SqlStorage, account: &AccountId) -> Result<Amount, Fail> {
    let ledger = Ledger::open(sql, account, 0)?;
    let mut used = Amount::ZERO;
    for run in records::<Run>(sql, "run")?
        .into_values()
        .filter(|r| r.fee != Amount::ZERO)
    {
        let history = ledger.receipts(&run.id)?;
        let last = history.last().ok_or(INCONSISTENT)?;
        if last.account != *account
            || last.request != run.id
            || last.item != (Item::Machine { size: run.size })
        {
            return Err(INCONSISTENT);
        }
        match &last.status {
            Status::Held { held } | Status::Pending { disputed: held, .. }
                if run.active() && held.wallet >= run.fee => {}
            Status::Settled { lines, charged, .. } if !run.active() => {
                let base = limits::total(lines).map_err(LedgerError::from)?;
                if charged.total.checked_sub(base) != Some(run.fee) || charged.wallet < run.fee {
                    return Err(INCONSISTENT);
                }
            }
            _ => return Err(INCONSISTENT),
        }
        used = used.checked_add(run.fee).map_err(LedgerError::from)?;
    }
    Ok(used)
}
