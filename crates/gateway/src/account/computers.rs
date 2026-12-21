//! Synthetic managed machines. The account transaction owns admission, supplier
//! simulation and the ledger. A missing reply never frees a slot or authorizes a retry.
mod find;
mod rates;
mod supplier;

use super::{
    AccessError, AccountId, Amount, ApiKey, Band, BurstAsk, Catalog, Fail, Hold, Item, Ledger,
    LedgerError, PRICE_VERSION, PendingReason, ReleaseReason, RequestKey, Role, Scope, SqlStorage,
    Status, Usage, UserId, access, burst_used, event, limits, plan as settings_for, policy,
    spend_sync,
};
use crate::exact;
use crate::ledger::ComputerFee;
use gannet_core::catalog::MachineSize;
use gannet_core::plan::{self, Seats, TierId};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use supplier::{Attempt, Fault, Probe};
use worker::Url;

const DAY: i64 = 86_400;
/// Jobs in one bounded reply, and overdue jobs that one request or alarm brings up to date.
/// With the longest IDs and lost stops a reply takes 146 kB.
const PAGE: usize = 100;
/// Less than any open job takes in a reply. An ended job or a paid day takes twice as much,
/// because it has at least two receipts.
const LEAST: usize = 500;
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
    /// When to look at this job before it expires, and `find` needs it. For a pending job that is
    /// when the supplier's report is due. For a running one it is the time of a Stop that waits,
    /// because more jobs ended before it than one request settles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    report_at: Option<i64>,
}

impl Run {
    fn active(&self) -> bool {
        matches!(self.state, State::Running | State::Pending)
    }

    /// When a running or pending job is due. Of two at the same time, a Stop comes last.
    fn due(&self) -> (i64, bool) {
        (
            self.report_at.unwrap_or(self.expires),
            self.report_at.is_some(),
        )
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
    attempt: Option<String>,
    parent: Option<String>,
}

#[derive(Deserialize)]
struct Number {
    #[serde(deserialize_with = "exact::de_opt")]
    v: Option<i64>,
}

fn select<T: DeserializeOwned>(
    sql: &SqlStorage,
    (query, values): find::Query,
) -> Result<Vec<T>, Fail> {
    Ok(sql.exec(&query, values)?.to_array()?)
}

fn parse<T: DeserializeOwned>(json: &str) -> Result<T, Fail> {
    serde_json::from_str(json).map_err(|_| INCONSISTENT)
}

impl Row {
    fn id(&self) -> Result<RequestKey, Fail> {
        let id = self.k.rsplit('/').next().ok_or(INCONSISTENT)?;
        RequestKey::parse(id).map_err(|_| INCONSISTENT)
    }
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
        .map(|row| Ok((row.id()?, parse(&row.v)?)))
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

fn control(sql: &SqlStorage) -> Result<Option<Simulation>, Fail> {
    let rows: Vec<Row> = sql
        .exec("SELECT k,v FROM gateway_meta WHERE k='vm1/control'", None)?
        .to_array()?;
    Ok(rows
        .first()
        .map(|row| serde_json::from_str(&row.v))
        .transpose()?)
}

/// The records in hand are all of them after `load`, or else only the ones in use.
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
        find::prepare(sql).map_err(|_| INCONSISTENT)?;
        let sim = control(sql)?.unwrap_or_default();
        Ok(Self {
            sql,
            account,
            ledger,
            now_ms,
            now: sim.at.unwrap_or(now_ms / 1000),
            sim,
            runs: BTreeMap::new(),
            supply: BTreeMap::new(),
            snapshots: BTreeMap::new(),
        })
    }

    /// Takes every record in hand. Whatever can spend or delete checks the whole inventory.
    fn load(&mut self) -> Result<(), Fail> {
        let (mut runs, mut supply) = (BTreeMap::new(), BTreeMap::new());
        self.each(None, "run", |row| {
            let (run, attempt) = self.check(row)?;
            supply.insert(run.id.clone(), attempt);
            runs.insert(run.id.clone(), run);
            Ok(true)
        })?;
        if self.number(find::attempts())? != Some(runs.len() as i64) {
            return Err(INCONSISTENT);
        }
        (self.runs, self.supply) = (runs, supply);
        self.snapshots = records(self.sql, "snapshot")?;
        Ok(())
    }

    /// Takes only these jobs in hand.
    fn hold(&mut self, jobs: find::Query) -> Result<(), Fail> {
        self.runs.clear();
        self.supply.clear();
        for row in select(self.sql, jobs)? {
            let (run, attempt) = self.check(row)?;
            self.supply.insert(run.id.clone(), attempt);
            self.runs.insert(run.id.clone(), run);
        }
        Ok(())
    }

    /// A job and its supplier record. Never turn a previously confirmed allocation into a
    /// no-charge refusal just because restored inventory lost its start time.
    fn check(&self, row: Row) -> Result<(Run, Attempt), Fail> {
        let account = self.account;
        let id = row.id()?;
        let r: Run = parse(&row.v)?;
        let a: Attempt = parse(row.attempt.as_deref().ok_or(INCONSISTENT)?)?;
        if a.tenant != *account
            || r.id != id
            || a.attempt != format!("{account}/attempt/{id}")
            || a.size != r.size
            || (r.start.is_some() && r.start != a.start)
            || r.stop.is_some_and(|stop| stop != a.stop)
            || (a.start.is_none() && !a.removed)
            || (r.active() && a.start.is_some() && a.removed)
            || !a.machine.starts_with(&format!("{account}/vm/"))
            || (r.fresh && a.machine != format!("{account}/vm/{id}"))
        {
            return Err(INCONSISTENT);
        }
        if !r.fresh {
            let parent: Attempt = parse(row.parent.as_deref().ok_or(INCONSISTENT)?)?;
            if parent.machine != a.machine {
                return Err(INCONSISTENT);
            }
        }
        Ok((r, a))
    }

    /// Gives `take` each record of one kind that the member can see, in ID order, until it
    /// returns false. Returns whether it took them all.
    fn each(
        &self,
        member: Option<&access::Member>,
        kind: &str,
        mut take: impl FnMut(Row) -> Result<bool, Fail>,
    ) -> Result<bool, Fail> {
        let mut after = format!("vm1/{kind}/");
        loop {
            let rows: Vec<Row> = select(self.sql, find::records(member, kind, after))?;
            let last = rows.last().map(|row| row.k.clone());
            let full = rows.len() == PAGE;
            for row in rows {
                if !take(row)? {
                    return Ok(false);
                }
            }
            match last {
                Some(k) if full => after = k,
                _ => return Ok(true),
            }
        }
    }

    fn number(&self, query: find::Query) -> Result<Option<i64>, Fail> {
        let rows: Vec<Number> = select(self.sql, query)?;
        Ok(rows.first().and_then(|row| row.v))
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

    /// Whether supplier evidence can close a pending job now.
    fn reports(&self) -> bool {
        !self.sim.unisolated && !self.sim.conflicting
    }

    fn blocked(&self) -> Result<bool, Fail> {
        Ok(!self.reports() || self.number(find::pending())? != Some(0))
    }

    /// Running and pending jobs, counted up to `most`.
    fn active(&self, most: u64) -> Result<u64, Fail> {
        Ok(self.number(find::active(most))?.unwrap_or_default() as u64)
    }

    /// When the next record is due. A time in the past means that some are overdue.
    fn due(&self) -> Result<Option<i64>, Fail> {
        self.number(find::soonest(self.reports()))
    }

    fn next_alarm(&self) -> Result<Option<i64>, Fail> {
        if self.sim.at.is_some() {
            return Ok(None);
        }
        Ok(self.due()?.map(|s| s * 1000))
    }

    /// Brings up to `PAGE` overdue jobs and `PAGE` snapshots of the whole account up to date. A
    /// bounded request or an alarm does this once and touches no other overdue job. Returns
    /// whether none is left. If some are, the alarm is due at once and does the rest.
    fn lapse(&mut self) -> Result<bool, Fail> {
        self.hold(find::due(self.now, self.reports()))?;
        self.snapshots = select::<Row>(self.sql, find::expired(self.now))?
            .into_iter()
            .map(|row| Ok((row.id()?, parse(&row.v)?)))
            .collect::<Result<_, Fail>>()?;
        self.refresh()?;
        Ok(self.due()?.is_none_or(|at| at > self.now))
    }

    fn refresh(&mut self) -> Result<(), Fail> {
        let now = self.now;
        // The ledger takes the receipts in the order in which the jobs ended.
        let mut runs: Vec<_> = self.runs.iter_mut().collect();
        runs.sort_by_key(|(_, run)| run.due());
        for (id, run) in runs {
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
                    let known = run.report_at.replace(a.report_at);
                    if run.state == State::Pending {
                        if known != run.report_at {
                            // An older Core saved this job.
                            save(self.sql, "run", id, run)?;
                        }
                        continue;
                    }
                    self.ledger.mark_pending(
                        id,
                        &event("vm-pending", id),
                        PendingReason::UsageUnknown,
                    )?;
                    run.state = State::Pending;
                    // The time of a Stop that waited is not confirmed any more.
                    run.stop = None;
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
                    run.report_at = None;
                } else {
                    self.ledger.release(
                        id,
                        &event("vm-release", id),
                        ReleaseReason::ReconciledNoCharge,
                    )?;
                    run.state = State::Refused;
                    run.fee = Amount::ZERO;
                    run.report_at = None;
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
        let paid = settings.burst_enabled && policy::may_burst(member.role, member.burst);
        let since = |time| Ok(self.number(find::starts(time))?.unwrap_or_default() as u64);
        let newest = |nth| self.number(find::newest(nth))?.ok_or(INCONSISTENT);
        let (fee, retry) = rates::quote(limits.starts, self.now, paid, since, newest)?;
        let saved = self.number(find::included())?.unwrap_or_default() as u64;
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
        if let Action::Stop { source } = &cmd.action {
            self.take(member, source)?;
        }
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
                let price = self.price(member)?;
                if self.blocked()? {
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
                let limit = price.limits.computers.get();
                if self.active(limit)? >= limit {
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
                    report_at: None,
                };
                if attempt.report_at > now {
                    run.state = State::Pending;
                    run.report_at = Some(attempt.report_at);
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
                let run = source_run(source)?;
                if run.state != State::Running || run.due().0 <= now {
                    return Err(Fail::Http(409, "not_running"));
                }
                // This job runs, so there is one that ends next.
                let first = self.number(find::ending())? > Some(now);
                let attempt = self.supply.get_mut(source).ok_or(INCONSISTENT)?;
                attempt.stop(now, &std::mem::take(&mut self.sim.fault));
                save(self.sql, "attempt", source, attempt)?;
                if first {
                    self.refresh()?;
                } else {
                    // The machine has stopped. Its receipt follows those of the jobs that ended
                    // before it, because a reader of the ledger relies on that order.
                    let run = self.runs.get_mut(source).ok_or(UNKNOWN)?;
                    run.report_at = Some(now);
                    run.stop = (attempt.report_at <= now).then_some(attempt.stop);
                    save(self.sql, "run", source, run)?;
                }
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
                let price = self.price(member)?;
                if self.blocked()? {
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
                let price = self.price(member)?;
                let snapshot = source_snapshot(source)?;
                if self.blocked()? || !snapshot.paid || price.limits.saved_slots.get() == 0 {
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

    /// Takes one job in hand, if the member can see it. The jobs that `lapse` had in hand can
    /// belong to anyone.
    fn take(&mut self, member: &access::Member, id: &RequestKey) -> Result<(), Fail> {
        self.hold(find::job(member, id))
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
        // Count first, so a history that is far too long is not built only to be thrown away.
        let most = max_bytes / LEAST + 1;
        let least =
            |kind| Ok::<_, Fail>(self.number(find::least(member, kind, most))?.unwrap_or(0));
        if least("run")? + least("day")? >= most as i64 {
            return Ok(None);
        }
        let mut left = max_bytes;
        let mut fits = |row: &Value| match left.checked_sub(row.to_string().len()) {
            Some(rest) => {
                left = rest;
                true
            }
            None => false,
        };
        let (mut runs, mut storage, mut snapshots) = (Vec::new(), Vec::new(), Vec::new());
        let whole = self.each(Some(member), "run", |row| {
            let (run, _) = self.check(row)?;
            runs.push(self.job(&run)?);
            Ok(fits(&runs[runs.len() - 1]))
        })? && self.each(Some(member), "day", |row| {
            let day: Retention = parse(&row.v)?;
            storage.push(json!({"id":day.id,"snapshot":day.snapshot,"fee":day.fee,"receipts":self.receipts(&day.id)?}));
            Ok(fits(&storage[storage.len() - 1]))
        })? && self.each(Some(member), "snapshot", |row| {
            let s: Snapshot = parse(&row.v)?;
            snapshots.push(json!({"id":s.id,"size":s.size,"name":s.name,"expires":s.expires,"paid":s.paid}));
            Ok(fits(&snapshots[snapshots.len() - 1]))
        })?;
        if !whole {
            return Ok(None);
        }
        let price = self.price(member)?;
        let sizes = price.tier.plan().machine_sizes;
        let view = json!({
            "contract":"gannet.computers.v1","account":self.account,"user":member.user,"as_of":self.now,
            "balance":self.ledger.balance()?,"active":self.active(u32::MAX.into())?,"limit":price.limits.computers,
            "starts":price.limits.starts,"saved_slots":price.limits.saved_slots,
            "sizes":Catalog::current().machines.iter().filter(|m| sizes.contains(&m.size)).collect::<Vec<_>>(),
            "next_fee":price.fee,"retry_at":price.retry,"snapshot_fee":price.storage,"extra_day":daily(),
            "blocked":self.blocked()?,"runs":runs,"snapshots":snapshots,"storage":storage,
        });
        Ok((view.to_string().len() <= max_bytes).then_some(view))
    }

    /// One page of the jobs this member can stop or must wait for. Neither its size nor what it
    /// loads depends on the history, the snapshots or the other jobs. A job whose time is over
    /// isn't listed as running, also while it still waits for `lapse`.
    fn page(&mut self, member: &access::Member, after: Option<RequestKey>) -> Result<Value, Fail> {
        let after = after.map_or_else(String::new, String::from);
        self.hold(find::live(member, &after, self.now))?;
        let more = self.runs.len() > PAGE;
        if more {
            self.runs.pop_last();
        }
        let open: Vec<_> = self.runs.values().collect();
        let next = open.last().filter(|_| more).map(|r| &r.id);
        self.jobs(member, &open, next)
    }

    fn jobs(
        &self,
        member: &access::Member,
        runs: &[&Run],
        next: Option<&RequestKey>,
    ) -> Result<Value, Fail> {
        let runs = runs
            .iter()
            .map(|r| self.job(r))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(json!({
            "contract":"gannet.computers.jobs.v1","account":self.account,"user":member.user,
            "as_of":self.now,"active":self.active(PAGE as u64 + 1)?,"blocked":self.blocked()?,
            "runs":runs,"next":next,
        }))
    }

    fn audit(&mut self, probe: Option<Probe>) -> Result<Value, Fail> {
        if let Some(probe) = probe {
            if self.blocked()? {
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
        Ok(json!({"attempts":attempts,"snapshots":self.snapshots.len(),"blocked":self.blocked()?}))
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
            book.load()?;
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
            let stop = match &cmd {
                Some(Command {
                    action: Action::Stop { source },
                    ..
                }) => Some(source.clone()),
                _ => None,
            };
            let current = if bound.is_some() {
                let current = book.lapse()?;
                // A page, a Stop and a replay take only the jobs that they need in hand.
                if let Some(cmd) = &cmd
                    && stop.is_none()
                    && !owns(sql, &cmd.request)?
                {
                    if !current {
                        return Err(Fail::Http(409, "reconciliation_required"));
                    }
                    book.load()?;
                }
                current
            } else {
                // The whole view shows how every job ended.
                book.load()?;
                book.refresh()?;
                true
            };
            if let Some(cmd) = cmd {
                book.act(&member, &key, cmd)?;
            }
            let view = match (bound, stop) {
                (None, _) => book.view(&member, usize::MAX)?.ok_or(INCONSISTENT)?,
                (Some(_), Some(source)) => {
                    book.take(&member, &source)?;
                    let run: Vec<_> = book.runs.get(&source).into_iter().collect();
                    book.jobs(&member, &run, None)?
                }
                (Some(Bound { max_bytes, after }), None) => {
                    // A later page is only for jobs. The whole view also needs every overdue
                    // record up to date.
                    let whole = match after {
                        None if current => book.view(&member, max_bytes)?,
                        _ => None,
                    };
                    match whole {
                        Some(view) => view,
                        None => book.page(&member, after)?,
                    }
                }
            };
            (book, view)
        }
    };
    book.save_control()?;
    let next = book.next_alarm()?;
    Ok((view, next))
}

pub(super) fn recover(
    sql: &SqlStorage,
    ledger: &Ledger,
    account: &AccountId,
    now: i64,
) -> Result<Option<i64>, Fail> {
    // Every request saves the control record, so this account has never used a machine.
    if control(sql)?.is_none() {
        return Ok(None);
    }
    let mut book = Book::open(sql, account, ledger, now)?;
    book.lapse()?;
    book.save_control()?;
    book.next_alarm()
}

pub(super) fn guarded(
    sql: &SqlStorage,
    account: &AccountId,
    ledger: &Ledger,
    now: i64,
) -> Result<bool, Fail> {
    // Apply the same one-to-one inventory and tenant checks as recovery.
    let mut book = Book::open(sql, account, ledger, now)?;
    book.load()?;
    let paid = book.runs.values().any(|r| r.fee != Amount::ZERO);
    Ok(!book.blocked()?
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
