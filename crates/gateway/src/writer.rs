//! One writer for each account and for the seat pool. After a switch the replaced object can still
//! run for a while, and a call that began before the switch can arrive there. So the claim is
//! stored with the rows. An object claims its store when it starts, and each of its changes first
//! compares the claim. The change of a replaced object is refused.
//!
//! An earlier Worker does not know the claim. Triggers refuse what it writes to a managed account
//! and to the pool until a check of a handoff releases them. One that nobody checked stays closed.

use serde::Deserialize;
use worker::{SqlStorage, State};

use crate::account::{Fail, transaction};
use crate::exact::{self, int};

/// Which changes of a store need the claim.
pub struct Guards {
    /// Whether a transaction has to open the store for its changes.
    opens: &'static str,
    /// A table, the kind of change, and when the trigger refuses it.
    tables: &'static [(&'static str, &'static str, &'static str)],
}

const MANAGED: &str = "EXISTS (SELECT 1 FROM gateway_meta WHERE k = 'billing')";
/// An account without a billing record stays open to the Worker from before billing. No such
/// Worker writes the first record, so that one is guarded too.
pub const ACCOUNT: Guards = Guards {
    opens: MANAGED,
    tables: &[
        ("entry", "INSERT", MANAGED),
        ("gateway_meta", "INSERT", "NEW.k = 'billing'"),
    ],
};
pub const POOL: Guards = Guards {
    opens: "1",
    tables: &[
        ("seat_limit", "INSERT", "1"),
        ("seat_claim", "INSERT", "1"),
        ("seat_attempt", "INSERT", "1"),
        ("seat_attempt", "UPDATE", "1"),
        ("seat_attempt", "DELETE", "1"),
    ],
};

/// A new claim. It is random, so that a restored copy never gives an old one again. It has 53
/// bits, because the `lossy-control` build has to find its own claim through a JS number.
fn next(sql: &SqlStorage) -> Result<i64, Fail> {
    #[derive(Deserialize)]
    struct Row {
        #[serde(deserialize_with = "exact::de")]
        claim: i64,
    }
    sql.exec(
        "CREATE TABLE IF NOT EXISTS writer (
           id INTEGER PRIMARY KEY CHECK (id = 1), claim INTEGER NOT NULL,
           open INTEGER NOT NULL CHECK (open IN (0, 1))
         ) STRICT",
        None,
    )?;
    let row: Row = sql
        .exec(
            "INSERT INTO writer (id, claim, open) VALUES (1, random() >> 11, 0)
             ON CONFLICT (id) DO UPDATE SET claim = excluded.claim, open = 0
             RETURNING CAST(claim AS TEXT) AS claim",
            None,
        )?
        .one()?;
    Ok(row.claim)
}

/// Makes the caller the only writer. Call this in a transaction.
pub fn claim(sql: &SqlStorage, guards: &Guards) -> Result<i64, Fail> {
    let claim = next(sql)?;
    for (table, change, refused) in guards.tables {
        sql.exec(
            &format!(
                "CREATE TRIGGER IF NOT EXISTS writer_{table}_{change} BEFORE {change} ON {table}
                 WHEN {refused} AND (SELECT open FROM writer) = 0
                 BEGIN SELECT RAISE(ABORT, 'stale writer'); END"
            ),
            None,
        )?;
    }
    Ok(claim)
}

/// Gives the store to the next Worker. No object of this build holds the new claim. Call this in
/// the transaction of a check that passed.
pub fn release(sql: &SqlStorage, guards: &Guards) -> Result<(), Fail> {
    next(sql)?;
    for (table, change, _) in guards.tables {
        sql.exec(
            &format!("DROP TRIGGER IF EXISTS writer_{table}_{change}"),
            None,
        )?;
    }
    Ok(())
}

/// Opens the store for the rest of the transaction, before the first billing record.
pub fn open(sql: &SqlStorage) -> Result<(), Fail> {
    sql.exec("UPDATE writer SET open = 1 WHERE open = 0", None)?;
    Ok(())
}

/// One change by the holder of `claim`.
pub fn change<T: 'static>(
    state: &State,
    claim: i64,
    guards: &'static Guards,
    f: impl FnOnce() -> Result<T, Fail> + 'static,
) -> Result<T, Fail> {
    let sql = state.storage().sql();
    transaction(state, move || {
        let held: Vec<serde_json::Value> = sql
            .exec(
                "SELECT 1 AS one FROM writer WHERE claim = ?1",
                vec![int(claim)],
            )?
            .to_array()?;
        if held.is_empty() {
            return Err(Fail::Http(503, "stale_writer"));
        }
        sql.exec(
            &format!("UPDATE writer SET open = 1 WHERE {}", guards.opens),
            None,
        )?;
        let out = f()?;
        sql.exec("UPDATE writer SET open = 0 WHERE open = 1", None)?;
        Ok(out)
    })
}
