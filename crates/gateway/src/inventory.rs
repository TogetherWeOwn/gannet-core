//! One synthetic seat pool, separate from the burst pot. A reservation is the
//! account's total at the next billing revision. Only a committed account snapshot
//! at that revision or later can lower it. A timeout alone never frees a seat.

use gannet_core::api::from_wire;
use gannet_core::billing::{Action, Owner, Purchase, Stock, View};
use gannet_core::receipt::AccountId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use worker::{Response, SqlStorage, State};

use crate::account::{Fail, json, transaction};
use crate::exact::{self, int};
use crate::{CallError, Gate, error, passthrough, raw_json};

pub const POT: &str = "billing";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Limit {
    seats: u32,
}

#[derive(Serialize, Deserialize)]
struct Hold {
    previous_units: u64,
    fingerprint: String,
}

#[derive(Serialize, Deserialize)]
struct Change {
    account: AccountId,
    stock: Stock,
    hold: Option<Hold>,
}

enum Command {
    Set(Limit),
    Reconcile(Change),
}

#[derive(Default, Deserialize)]
struct Claim {
    #[serde(deserialize_with = "exact::de")]
    revision: i64,
    #[serde(deserialize_with = "exact::de")]
    units: i64,
    fingerprint: String,
}

#[derive(Deserialize, Serialize)]
struct Inventory {
    #[serde(deserialize_with = "exact::de")]
    seats: i64,
    #[serde(deserialize_with = "exact::de")]
    reserved: i64,
}

pub fn handle(state: &State, op: &str, body: &str) -> Result<Response, Fail> {
    let sql = state.storage().sql();
    let update = match op {
        "capacity/inventory" => Command::Set(from_wire(body.as_bytes())?),
        "inventory/apply" => Command::Reconcile(from_wire(body.as_bytes())?),
        _ => return Err(Fail::Http(404, "unknown_op")),
    };
    let total = transaction(state, move || {
        sql.exec(
            "CREATE TABLE IF NOT EXISTS seat_limit (
               id INTEGER PRIMARY KEY CHECK(id = 1), seats INTEGER NOT NULL CHECK(seats >= 0)
             ) STRICT",
            None,
        )?;
        sql.exec(
            "CREATE TABLE IF NOT EXISTS seat_claim (
               account TEXT PRIMARY KEY, revision INTEGER NOT NULL CHECK(revision >= 0),
               units INTEGER NOT NULL CHECK(units >= 0), fingerprint TEXT NOT NULL
             ) STRICT",
            None,
        )?;
        match update {
            Command::Set(limit) => {
                sql.exec(
                    "INSERT INTO seat_limit (id, seats) VALUES (1, ?1)
                     ON CONFLICT(id) DO UPDATE SET seats = excluded.seats",
                    vec![int(i64::from(limit.seats))],
                )?;
            }
            Command::Reconcile(change) => apply(&sql, change)?,
        }
        let total: Inventory = sql
            .exec(
                "SELECT CAST(COALESCE((SELECT seats FROM seat_limit), 0) AS TEXT) AS seats,
                    CAST(COALESCE(SUM(units), 0) AS TEXT) AS reserved FROM seat_claim",
                None,
            )?
            .one()?;
        if total.reserved > total.seats {
            return Err(Fail::Http(409, "no_capacity"));
        }
        Ok(total)
    })?;
    Ok(json(200, &total)?)
}

fn apply(sql: &SqlStorage, change: Change) -> Result<(), Fail> {
    let account = change.account.as_str();
    let rows: Vec<Claim> = sql
        .exec(
            "SELECT CAST(revision AS TEXT) AS revision, CAST(units AS TEXT) AS units, fingerprint
             FROM seat_claim WHERE account = ?1",
            vec![account.into()],
        )?
        .to_array()?;
    let old = rows.into_iter().next().unwrap_or_default();
    let number = |n: u64| i64::try_from(n).map_err(|_| Fail::Http(422, "overflow"));
    let revision = number(change.stock.revision)?;
    let units = number(change.stock.units)?;
    let mismatch = Fail::Http(503, "inventory_mismatch");
    let fingerprint = if let Some(hold) = change.hold {
        if revision <= old.revision {
            return if revision == old.revision
                && units == old.units
                && hold.fingerprint == old.fingerprint
            {
                Ok(())
            } else {
                Err(Fail::Http(409, "reservation_conflict"))
            };
        }
        if number(hold.previous_units)? > old.units {
            return Err(mismatch);
        }
        hold.fingerprint
    } else {
        if revision < old.revision {
            return Ok(());
        }
        if units > old.units
            || (revision == old.revision && old.fingerprint.is_empty() && units != old.units)
        {
            return Err(mismatch);
        }
        if revision == old.revision && old.fingerprint.is_empty() {
            return Ok(());
        }
        String::new()
    };
    sql.exec(
        "INSERT INTO seat_claim (account, revision, units, fingerprint) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(account) DO UPDATE SET revision = excluded.revision,
             units = excluded.units, fingerprint = excluded.fingerprint",
        vec![
            account.into(),
            int(revision),
            int(units),
            fingerprint.into(),
        ],
    )?;
    Ok(())
}

async fn update(gate: &Gate, stock: Stock, hold: Option<Hold>) -> Result<(), CallError> {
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
        stock,
        hold,
    };
    pool.call_text("inventory/apply", &change).await?;
    Ok(())
}

/// Signed system calls only. A replay rechecks current ownership, then returns
/// the recorded outcome. The account compares the revision again inside its
/// transaction so a stale preflight can never use a superseded reservation.
pub async fn dispatch(gate: Gate, op: &str, body: String) -> worker::Result<Response> {
    let mut reading = false;
    let reply = if op == "billing/owner" {
        let Ok(mut owner) = from_wire::<Owner>(body.as_bytes()) else {
            return error(400, "invalid_billing_action");
        };
        reading = matches!(owner.action, Action::View | Action::Quote { .. });
        if matches!(
            owner.action,
            Action::Checkout {
                purchase: Purchase::Subscribe { .. } | Purchase::AddSeats { .. },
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
            if proposed.stock.units > current.units
                && expected == current.revision
                && expected.checked_add(1) == Some(proposed.stock.revision)
            {
                let identity = serde_json::to_vec(&(&owner.by, &owner.action))?;
                let hold = Hold {
                    previous_units: current.units,
                    fingerprint: Sha256::digest(identity)
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect(),
                };
                // The same checkout may have committed between preflight and
                // reserve. Once the account advances, the original revision
                // only permits a replay of the exact recorded command.
                if let Err(e) = update(&gate, proposed.stock, Some(hold)).await
                    && !gate
                        .call::<_, Stock>("billing/stock", &())
                        .await
                        .is_ok_and(|s| s.revision > expected)
                {
                    return passthrough(e);
                }
            }
        }
        gate.call_text(op, &owner).await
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
    if update(&gate, view.stock, None).await.is_err() && !reading {
        return error(503, "inventory_reconciliation_pending");
    }
    raw_json(text)
}
