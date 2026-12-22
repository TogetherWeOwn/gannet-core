//! Finds machine records by index, so a page, a Stop or an alarm reads only the records it
//! needs. SQLite keeps the indexes right under an older Core too. A rollback needs no repair.
use super::{PAGE, RequestKey, Role, access::Member};
use crate::exact::int;
use worker::{Result, SqlStorage, SqlStorageValue};

pub(super) type Query = (String, Vec<SqlStorageValue>);

// SQLite uses a partial index only for a query that repeats its condition. Other keys hold
// text that is not JSON, so every condition looks at the key first. Compare a time with
// `?1+0`. SQLite can't search these indexes for a `CAST`, because its affinity differs.
const RUN: &str = "substr(k,1,8)='vm1/run/'";
const SNAPSHOT: &str = "substr(k,1,13)='vm1/snapshot/'";
const OWNED: &str = "substr(k,1,5) IN ('vm1/r','vm1/d','vm1/s')";
const LIVE: &str = "json_extract(v,'$.state') IN ('running','pending')";
const TIMED: &str = "json_extract(v,'$.state') IN ('running','pending','kept')";
const STATE: &str = "json_extract(v,'$.state')";
const ACTOR: &str = "json_extract(v,'$.actor')";
const FRESH: &str = "json_extract(v,'$.fresh')";
const START: &str = "json_extract(v,'$.start')";
const PAID: &str = "json_extract(v,'$.paid')";
const EXPIRES: &str = "json_extract(v,'$.expires')";
const REPORT: &str = "json_extract(v,'$.report_at')";
/// When a job next changes by itself. An older Core stores no `report_at`, so look at once.
const DUE: &str = "CASE json_extract(v,'$.state')
  WHEN 'running' THEN COALESCE(json_extract(v,'$.report_at'),json_extract(v,'$.expires'))
  WHEN 'kept' THEN json_extract(v,'$.stop')+86400 ELSE COALESCE(json_extract(v,'$.report_at'),0) END";

/// Idempotent. The first call on an existing history reads it once for each index.
pub(super) fn prepare(sql: &SqlStorage) -> Result<()> {
    for index in [
        format!("vm_open ON gateway_meta(k,{STATE},{DUE}) WHERE {RUN} AND {LIVE}"),
        format!("vm_open_actor ON gateway_meta({ACTOR},k,{STATE},{DUE}) WHERE {RUN} AND {LIVE}"),
        format!("vm_next ON gateway_meta({STATE},{DUE},{REPORT}) WHERE {RUN} AND {TIMED}"),
        format!("vm_start ON gateway_meta({START}) WHERE {RUN} AND {FRESH}"),
        format!("vm_actor ON gateway_meta({ACTOR},k) WHERE {OWNED}"),
        format!("vm_paid ON gateway_meta({PAID},{EXPIRES}) WHERE {SNAPSHOT}"),
    ] {
        sql.exec(&format!("CREATE INDEX IF NOT EXISTS {index}"), None)?;
    }
    Ok(())
}

/// Adds its supplier record to each job, and the one that a resumed job took its machine from.
fn supplied((jobs, values): Query) -> Query {
    let query = format!(
        "SELECT r.k, r.v, a.v AS attempt, p.v AS parent FROM ({jobs}) r
         LEFT JOIN gateway_meta a ON a.k='vm1/attempt/'||substr(r.k,9)
         LEFT JOIN gateway_meta p ON p.k='vm1/attempt/'||IIF(json_valid(a.v),json_extract(a.v,'$.source'),NULL)
         ORDER BY r.k"
    );
    (query, values)
}

/// The records of one kind after the key `after`. Without a member, and for an owner, everyone's.
fn owned(member: Option<&Member>, kind: &str, after: String) -> Query {
    let mut values = vec![after.into(), format!("vm1/{kind}0").into()];
    let from = match member.filter(|m| m.role != Role::Owner) {
        Some(member) => {
            values.push(member.user.as_str().into());
            format!("INDEXED BY vm_actor WHERE {OWNED} AND {ACTOR}=?3 AND")
        }
        None => "WHERE".into(),
    };
    (format!("FROM gateway_meta {from} k>?1 AND k<?2"), values)
}

/// The next `PAGE` of these records in ID order.
pub(super) fn records(member: Option<&Member>, kind: &str, after: String) -> Query {
    let (from, values) = owned(member, kind, after);
    let query = (format!("SELECT k,v {from} ORDER BY k LIMIT {PAGE}"), values);
    if kind == "run" {
        supplied(query)
    } else {
        query
    }
}

/// The least that these records take in a reply, in units of `LEAST` bytes. Reads up to `most`.
pub(super) fn least(member: &Member, kind: &str, most: usize) -> Query {
    let (from, values) = owned(Some(member), kind, format!("vm1/{kind}/"));
    let query = format!(
        "SELECT CAST(SUM(IIF({LIVE},1,2)) AS TEXT) AS v FROM (SELECT v {from} LIMIT {most})"
    );
    (query, values)
}

/// The job with this ID, if the member can see it.
pub(super) fn job(member: &Member, id: &RequestKey) -> Query {
    let mut query = "SELECT k,v FROM gateway_meta WHERE k=?1".to_owned();
    let mut values = vec![format!("vm1/run/{id}").into()];
    if member.role != Role::Owner {
        query += &format!(" AND {ACTOR}=?2");
        values.push(member.user.as_str().into());
    }
    supplied((query, values))
}

/// The next `PAGE` running and pending jobs that the member can see, and one more. Passes a
/// running job that is overdue in the index, without its record.
pub(super) fn live(member: &Member, after: &str, now: i64) -> Query {
    let mut values = vec![format!("vm1/run/{after}").into(), int(now)];
    let from = if member.role == Role::Owner {
        format!("vm_open WHERE {RUN} AND {LIVE}")
    } else {
        values.push(member.user.as_str().into());
        format!("vm_open_actor WHERE {RUN} AND {LIVE} AND {ACTOR}=?3")
    };
    supplied((
        format!(
            "SELECT k,v FROM gateway_meta INDEXED BY {from} AND k>?1
             AND ({STATE}='pending' OR {DUE}>?2+0) ORDER BY k LIMIT {PAGE}+1"
        ),
        values,
    ))
}

/// At most `most` running and pending jobs of the whole account.
pub(super) fn active(most: u64) -> Query {
    let live = format!(
        "SELECT 1 FROM gateway_meta INDEXED BY vm_open WHERE {RUN} AND {LIVE} LIMIT CAST(?1 AS INTEGER)"
    );
    (
        format!("SELECT CAST(COUNT(*) AS TEXT) AS v FROM ({live})"),
        vec![most.to_string().into()],
    )
}

fn timed(state: &str) -> String {
    format!("FROM gateway_meta INDEXED BY vm_next WHERE {RUN} AND {TIMED} AND {STATE}='{state}'")
}

/// One if a job waits for its supplier's report, or else zero.
pub(super) fn pending() -> Query {
    let one = timed("pending");
    let query = format!("SELECT CAST(COUNT(*) AS TEXT) AS v FROM (SELECT 1 {one} LIMIT 1)");
    (query, vec![])
}

/// Pending jobs wait while the supplier's inventory is in conflict or cut off.
fn states(reports: bool) -> &'static [&'static str] {
    if reports {
        &["running", "kept", "pending"]
    } else {
        &["running", "kept"]
    }
}

/// At most `PAGE` jobs that had to change by `now`. Of the running ones, those that ended first.
pub(super) fn due(now: i64, reports: bool) -> Query {
    let jobs: Vec<_> = states(reports)
        .iter()
        .map(|state| {
            let from = timed(state);
            format!("SELECT * FROM (SELECT k,v {from} AND {DUE}<=?1+0 ORDER BY {DUE},{REPORT} LIMIT {PAGE})")
        })
        .collect();
    supplied((
        format!("{} LIMIT {PAGE}", jobs.join(" UNION ALL ")),
        vec![int(now)],
    ))
}

/// At most `PAGE` paid snapshots that had to go by `now`.
pub(super) fn expired(now: i64) -> Query {
    let query = format!(
        "SELECT k,v FROM gateway_meta INDEXED BY vm_paid
         WHERE {SNAPSHOT} AND {PAID}=1 AND {EXPIRES}<=?1+0 ORDER BY {EXPIRES} LIMIT {PAGE}"
    );
    (query, vec![int(now)])
}

/// When the next running job ends.
pub(super) fn ending() -> Query {
    let query = format!("SELECT CAST(MIN({DUE}) AS TEXT) AS v {}", timed("running"));
    (query, vec![])
}

/// When the next job or paid snapshot is due.
pub(super) fn soonest(reports: bool) -> Query {
    let mut times: Vec<_> = states(reports)
        .iter()
        .map(|state| format!("SELECT MIN({DUE}) AS at {}", timed(state)))
        .collect();
    times.push(format!(
        "SELECT MIN({EXPIRES}) FROM gateway_meta INDEXED BY vm_paid WHERE {SNAPSHOT} AND {PAID}=1"
    ));
    let query = format!(
        "SELECT CAST(MIN(at) AS TEXT) AS v FROM ({})",
        times.join(" UNION ALL ")
    );
    (query, vec![])
}

/// How many confirmed starts after `time` count against the plan.
pub(super) fn starts(time: i64) -> Query {
    let query = format!(
        "SELECT CAST(COUNT(*) AS TEXT) AS v FROM gateway_meta INDEXED BY vm_start
         WHERE {RUN} AND {FRESH} AND {START}>?1+0"
    );
    (query, vec![int(time)])
}

pub(super) fn newest(nth: u64) -> Query {
    let query = format!(
        "SELECT CAST({START} AS TEXT) AS v FROM gateway_meta INDEXED BY vm_start
         WHERE {RUN} AND {FRESH} ORDER BY {START} DESC LIMIT 1 OFFSET {nth}-1"
    );
    (query, vec![])
}

/// How many snapshots take one of the plan's saved slots.
pub(super) fn included() -> Query {
    let query = format!(
        "SELECT CAST(COUNT(*) AS TEXT) AS v FROM gateway_meta INDEXED BY vm_paid WHERE {SNAPSHOT} AND {PAID}=0"
    );
    (query, vec![])
}

pub(super) fn attempts() -> Query {
    let query = "SELECT CAST(COUNT(*) AS TEXT) AS v FROM gateway_meta
                 WHERE k>'vm1/attempt/' AND k<'vm1/attempt0'";
    (query.into(), vec![])
}
