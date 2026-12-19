//! One synthetic seat pool, separate from the burst pot. A claim is an account's
//! total at its last committed billing revision. An attempt is the total that one
//! checkout would commit at the next revision, held before the account decides.
//! Each account reserves the larger of the two. Only a committed snapshot can lower
//! a claim, and only a refusal from the account can release an attempt early.
//!
//! A timeout alone never frees a seat. If an attempt is still open after a while, the
//! pool's alarm asks the account to close it. The account answers with its committed
//! snapshot, and from then on refuses that checkout if it was not part of it. Without
//! an answer the seats stay reserved and the alarm asks again.
//!
//! A previous Worker has no such alarm. Before one may serve, the pool is paused, so that
//! no attempt can open, and every open one has to end as above.

use gannet_core::api::from_wire;
use gannet_core::billing::{Action, Owner, Purchase, Stock, View};
use gannet_core::receipt::AccountId;
use serde::{Deserialize, Serialize};
use wasm_bindgen::JsValue;
use worker::{Env, Response, ScheduledTime, SqlStorage, State};

use crate::account::{Fail, json, transaction, var_i64};
use crate::exact::{self, int};
use crate::writer::{self, change};
use crate::{CallError, Gate, error, passthrough, raw_json};

pub const POT: &str = "billing";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Limit {
    seats: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pause {
    paused: bool,
}

#[derive(Serialize, Deserialize)]
struct Change {
    account: AccountId,
    step: Step,
}

#[derive(Serialize, Deserialize)]
enum Step {
    Committed(Stock),
    Checkout { committed: Stock, units: u64 },
    Refused { attempt: i64 },
}

enum Command {
    Set(Limit),
    Pause(Pause),
    Reconcile(Change),
}

#[derive(Deserialize)]
struct Claim {
    #[serde(deserialize_with = "exact::de")]
    revision: i64,
    #[serde(deserialize_with = "exact::de")]
    units: i64,
    #[serde(deserialize_with = "exact::de")]
    held: i64,
}

#[derive(Deserialize)]
struct Attempt {
    #[serde(deserialize_with = "exact::de")]
    id: i64,
}

#[derive(Deserialize, Serialize)]
struct Inventory {
    #[serde(deserialize_with = "exact::de")]
    seats: i64,
    #[serde(deserialize_with = "exact::de")]
    reserved: i64,
}

/// Whether the pool is paused, and how many attempts are open.
#[derive(Deserialize)]
struct Checkouts {
    #[serde(deserialize_with = "exact::de")]
    paused: i64,
    #[serde(deserialize_with = "exact::de")]
    open: i64,
}

/// The pause is stored with the pool, so that it also refuses a previous Worker, which
/// does not know it.
const PAUSE: &str = "CREATE TRIGGER IF NOT EXISTS seat_pause BEFORE INSERT ON seat_attempt
    BEGIN SELECT RAISE(ABORT, 'seat checkouts are paused'); END";

/// Prepares the tables. The pool is claimed unless a handoff is under way, and then the claim is zero.
pub fn prepare(state: &State, serves: bool) -> Result<i64, Fail> {
    let sql = state.storage().sql();
    transaction(state, move || {
        sql.exec(
            "CREATE TABLE IF NOT EXISTS seat_limit (
               id INTEGER PRIMARY KEY CHECK(id = 1), seats INTEGER NOT NULL CHECK(seats >= 0)
             ) STRICT",
            None,
        )?;
        sql.exec(
            "CREATE TABLE IF NOT EXISTS seat_claim (
               account TEXT PRIMARY KEY, revision INTEGER NOT NULL CHECK(revision >= 0),
               units INTEGER NOT NULL CHECK(units >= 0)
             ) STRICT",
            None,
        )?;
        sql.exec(
            "CREATE TABLE IF NOT EXISTS seat_attempt (
               id INTEGER PRIMARY KEY AUTOINCREMENT, account TEXT NOT NULL,
               revision INTEGER NOT NULL, units INTEGER NOT NULL CHECK(units >= 0)
             ) STRICT",
            None,
        )?;
        // An attempt from before this column counts as old.
        let timed: Vec<Attempt> = sql
            .exec(
                "SELECT '1' AS id FROM pragma_table_info('seat_attempt') WHERE name = 'at_ms'",
                None,
            )?
            .to_array()?;
        if timed.is_empty() {
            sql.exec(
                "ALTER TABLE seat_attempt ADD COLUMN at_ms INTEGER NOT NULL DEFAULT 0",
                None,
            )?;
        }
        if serves {
            writer::claim(&sql, &writer::POOL)
        } else {
            Ok(0)
        }
    })
}

pub fn handle(state: &State, claim: i64, op: &str, body: &str) -> Result<Response, Fail> {
    let sql = state.storage().sql();
    let update = match op {
        "capacity/inventory" => Command::Set(from_wire(body.as_bytes())?),
        "capacity/pause" => Command::Pause(from_wire(body.as_bytes())?),
        "inventory/apply" => Command::Reconcile(from_wire(body.as_bytes())?),
        _ => return Err(Fail::Http(404, "unknown_op")),
    };
    let now = worker::Date::now().as_millis() as i64;
    change(state, claim, &writer::POOL, move || {
        let setting = matches!(update, Command::Set(_));
        let attempt = match update {
            Command::Set(limit) => {
                sql.exec(
                    "INSERT INTO seat_limit (id, seats) VALUES (1, ?1)
                     ON CONFLICT(id) DO UPDATE SET seats = excluded.seats",
                    vec![int(i64::from(limit.seats))],
                )?;
                None
            }
            Command::Pause(Pause { paused }) => {
                let change = if paused {
                    PAUSE
                } else {
                    "DROP TRIGGER IF EXISTS seat_pause"
                };
                sql.exec(change, None)?;
                let open = checkouts(&sql)?.open;
                let state = serde_json::json!({ "paused": paused, "open": open });
                return Ok(json(200, &state)?);
            }
            Command::Reconcile(change) => apply(&sql, &change, now)?,
        };
        let total: Inventory = sql
            .exec(
                "SELECT CAST(COALESCE((SELECT seats FROM seat_limit), 0) AS TEXT) AS seats,
                    CAST(COALESCE(SUM(units), 0) AS TEXT) AS reserved FROM (
                      SELECT MAX(units) AS units FROM (
                        SELECT account, units FROM seat_claim
                        UNION ALL SELECT account, units FROM seat_attempt
                      ) GROUP BY account
                    )",
                None,
            )?
            .one()?;
        if total.reserved > total.seats {
            return Err(Fail::Http(409, "no_capacity"));
        }
        Ok(if setting {
            json(200, &total)?
        } else {
            json(200, &attempt)?
        })
    })
}

fn checkouts(sql: &SqlStorage) -> Result<Checkouts, Fail> {
    Ok(sql
        .exec(
            "SELECT CAST(COUNT(*) AS TEXT) AS open, (
               SELECT CAST(COUNT(*) AS TEXT) FROM sqlite_master WHERE type = 'trigger' AND name = 'seat_pause'
             ) AS paused FROM seat_attempt",
            None,
        )?
        .one()?)
}

/// Whether a previous Worker may serve this pool. Only a resume can undo a passing answer,
/// because a paused pool opens no attempt. A handoff then releases the pool.
pub fn check_downgrade(state: &State, handoff: bool) -> Result<(), Fail> {
    let sql = state.storage().sql();
    transaction(state, move || match checkouts(&sql)? {
        Checkouts { paused: 0, .. } => Err(Fail::Http(409, "seat_checkouts_not_paused")),
        Checkouts { open: 1.., .. } => Err(Fail::Http(409, "seat_checkouts_open")),
        _ if handoff => writer::release(&sql, &writer::POOL),
        _ => Ok(()),
    })
}

fn number(n: u64) -> Result<i64, Fail> {
    i64::try_from(n).map_err(|_| Fail::Http(422, "overflow"))
}

/// Returns the attempt a checkout now holds.
fn apply(sql: &SqlStorage, change: &Change, now: i64) -> Result<Option<i64>, Fail> {
    let account = change.account.as_str();
    match change.step {
        Step::Committed(stock) => {
            settle(sql, account, stock)?;
            Ok(None)
        }
        Step::Checkout { committed, units } => {
            if checkouts(sql)?.paused != 0 {
                return Err(Fail::Http(409, "no_capacity"));
            }
            if !settle(sql, account, committed)? {
                return Err(Fail::Http(409, "reservation_conflict"));
            }
            let held: Attempt = sql
                .exec(
                    "INSERT INTO seat_attempt (account, revision, units, at_ms)
                     VALUES (?1, ?2, ?3, ?4) RETURNING CAST(id AS TEXT) AS id",
                    vec![
                        account.into(),
                        int(number(committed.revision)? + 1),
                        int(number(units)?),
                        int(now),
                    ],
                )?
                .one()?;
            Ok(Some(held.id))
        }
        Step::Refused { attempt } => {
            sql.exec(
                "DELETE FROM seat_attempt WHERE id = ?1 AND account = ?2",
                vec![int(attempt), account.into()],
            )?;
            Ok(None)
        }
    }
}

/// Records a committed snapshot. False means the claim is already newer.
fn settle(sql: &SqlStorage, account: &str, stock: Stock) -> Result<bool, Fail> {
    let revision = number(stock.revision)?;
    let units = number(stock.units)?;
    let claim: Claim = sql
        .exec(
            "SELECT CAST(COALESCE(MAX(revision), 0) AS TEXT) AS revision,
                CAST(COALESCE(MAX(units), 0) AS TEXT) AS units,
                CAST(MAX(COALESCE(MAX(units), 0), COALESCE((
                  SELECT MAX(units) FROM seat_attempt WHERE account = ?1
                ), 0)) AS TEXT) AS held
             FROM seat_claim WHERE account = ?1",
            vec![account.into()],
        )?
        .one()?;
    if revision < claim.revision {
        return Ok(false);
    }
    if units > claim.held || (revision == claim.revision && units != claim.units) {
        return Err(Fail::Http(503, "inventory_mismatch"));
    }
    if revision > claim.revision {
        sql.exec(
            "INSERT INTO seat_claim (account, revision, units) VALUES (?1, ?2, ?3)
             ON CONFLICT(account) DO UPDATE SET revision = excluded.revision,
                 units = excluded.units",
            vec![account.into(), int(revision), int(units)],
        )?;
        sql.exec(
            "DELETE FROM seat_attempt WHERE account = ?1 AND revision <= ?2",
            vec![account.into(), int(revision)],
        )?;
    }
    Ok(true)
}

fn check_ms(env: &Env) -> i64 {
    var_i64(env, "SEAT_CHECK_MS", 30_000)
}

/// An alarm is set exactly while an attempt is open. Call this in the same turn as the
/// change to the attempts, so that both are stored together.
pub async fn watch(state: &State, env: &Env) -> Result<(), Fail> {
    #[derive(Deserialize)]
    struct Oldest {
        #[serde(deserialize_with = "exact::de_opt")]
        at_ms: Option<i64>,
    }
    let storage = state.storage();
    let oldest: Oldest = storage
        .sql()
        .exec(
            "SELECT CAST(MIN(at_ms) AS TEXT) AS at_ms FROM seat_attempt",
            None,
        )?
        .one()?;
    match oldest.at_ms {
        Some(at) => {
            let due = JsValue::from_f64((at + check_ms(env) + 50) as f64);
            let due = ScheduledTime::new(js_sys::Date::new(&due));
            storage.set_alarm(due).await?;
        }
        None => storage.delete_alarm().await?,
    }
    Ok(())
}

/// The pool's alarm. It asks each account about attempts that nobody finished.
pub async fn recover(state: &State, claim: i64, env: &Env) -> Result<(), Fail> {
    #[derive(Deserialize)]
    struct Open {
        account: AccountId,
        #[serde(deserialize_with = "exact::de")]
        attempt: i64,
        #[serde(deserialize_with = "exact::de")]
        revision: i64,
    }
    let sql = state.storage().sql();
    let now = worker::Date::now().as_millis() as i64;
    let due = vec![int(now - check_ms(env))];
    // Open attempts of one account all name the revision after its claim.
    let open: Vec<Open> = sql
        .exec(
            "SELECT account, CAST(MAX(id) AS TEXT) AS attempt, CAST(MAX(revision) AS TEXT) AS revision
             FROM seat_attempt WHERE at_ms <= ?1 GROUP BY account",
            due.clone(),
        )?
        .to_array()?;
    // Schedule the next check first. A stop in the middle then only repeats this one.
    let stored = sql.clone();
    change(state, claim, &writer::POOL, move || {
        stored.exec(
            "UPDATE seat_attempt SET at_ms = ?2 WHERE at_ms <= ?1",
            [due, vec![int(now)]].concat(),
        )?;
        Ok(())
    })?;
    watch(state, env).await?;
    for Open {
        account,
        attempt,
        revision,
    } in open
    {
        let stub = env.durable_object("ACCOUNT")?;
        let gate = Gate {
            stub: stub.get_by_name(account.as_str())?,
            env: env.clone(),
            account,
            authorization: None,
        };
        let closed = gate
            .call::<_, Stock>("billing/close-checkout", &(attempt, revision))
            .await;
        // No answer, or one that contradicts the pool, releases nothing.
        if let Ok(stock) = closed {
            let sql = sql.clone();
            let _ = change(state, claim, &writer::POOL, move || {
                settle(&sql, gate.account.as_str(), stock)
            });
        }
    }
    watch(state, env).await
}

async fn update(gate: &Gate, step: Step) -> Result<Option<i64>, CallError> {
    let stub = gate
        .env
        .durable_object("CAPACITY")
        .and_then(|ns| ns.get_by_name(POT))
        .map_err(|_| CallError {
            status: 503,
            body: r#"{"error":"inventory_unavailable"}"#.into(),
        })?;
    let pool = Gate {
        env: gate.env.clone(),
        stub,
        account: AccountId::parse(POT).expect("fixed capacity name"),
        authorization: None,
    };
    let change = Change {
        account: gate.account.clone(),
        step,
    };
    pool.call("inventory/apply", &change).await
}

/// Signed system calls only. A replay rechecks current ownership, then returns
/// the recorded outcome. The account compares the revision again inside its
/// transaction so a stale preflight can never use a superseded reservation.
pub async fn dispatch(gate: &Gate, op: &str, body: String) -> worker::Result<Response> {
    let mut reading = false;
    let mut attempt = None;
    let reply = if op == "billing/owner" {
        let Ok(mut owner) = from_wire::<Owner>(body.as_bytes()) else {
            return error(400, "invalid_billing_action");
        };
        reading = matches!(owner.action, Action::View | Action::Quote { .. });
        if matches!(
            owner.action,
            Action::Checkout {
                purchase: Purchase::Subscribe { .. }
                    | Purchase::AddSeats { .. }
                    | Purchase::RemoveSeats { .. },
                ..
            }
        ) {
            let current: Stock = match gate.call("billing/stock", &()).await {
                Ok(stock) => stock,
                Err(e) => return passthrough(e),
            };
            let expected = *owner.expected_revision.get_or_insert(current.revision);
            let proposed: View = match gate.call("billing/preflight", &owner).await {
                Ok(view) => view,
                Err(e) => return passthrough(e),
            };
            if expected > current.revision && proposed.stock != current {
                return error(409, "billing_conflict");
            }
            // Preflight advances exactly once for a new command. Any later
            // revision is an already committed replay, checked by the account.
            if proposed.stock.units != current.units
                && expected == current.revision
                && expected.checked_add(1) == Some(proposed.stock.revision)
            {
                let step = Step::Checkout {
                    committed: current,
                    units: proposed.stock.units,
                };
                // The same checkout may have committed between preflight and
                // reserve. Once the account advances, the original revision
                // only permits a replay of the exact recorded command.
                match update(gate, step).await {
                    Ok(held) => attempt = held,
                    Err(e) => {
                        let now = gate.call::<_, Stock>("billing/stock", &()).await;
                        if !now.is_ok_and(|s| s.revision > expected) {
                            return passthrough(e);
                        }
                    }
                }
            }
        }
        let reply = gate.call_text(op, &owner).await;
        // A refusal from the account committed nothing. Any other failure may
        // have, so its attempt stays held. The alarm covers a release that is lost.
        if let (Some(attempt), Err(CallError { status: ..500, .. })) = (attempt, &reply) {
            let _ = update(gate, Step::Refused { attempt }).await;
        }
        reply
    } else {
        gate.call_raw(op, body).await
    };
    let text = match reply {
        Ok(text) => text,
        Err(e) => return passthrough(e),
    };
    let view: View = serde_json::from_str(&text)?;
    // Payment evidence reaches the account even during a pool outage. Ask
    // writers to retry the same operation until both writers have acknowledged.
    if update(gate, Step::Committed(view.stock)).await.is_err() && !reading {
        return error(503, "inventory_reconciliation_pending");
    }
    raw_json(text)
}
