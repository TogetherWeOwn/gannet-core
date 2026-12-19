//! One writer for each account and for the seat pool. After a switch the replaced object can still
//! run for a while, and a call that began before the switch can arrive there. So the claim is
//! stored with the rows. An object claims its store when it starts, and each of its changes first
//! compares the claim. The change of a replaced object is refused.
//!
//! An earlier Worker does not know the claim. A process of it that was retired sends the same
//! statements as one that may serve, so a store that is open to one is open to both. That is why
//! no store with a billing record ever opens to one. Here triggers refuse what it writes to an
//! account. `inventory.rs` keeps it out of the seat pool.

use serde::Deserialize;
use worker::{SqlStorage, State};

use crate::account::{Fail, transaction};
use crate::exact::{self, int};

const MANAGED: &str = "EXISTS (SELECT 1 FROM gateway_meta WHERE k = 'billing')";
/// What needs the claim in a managed account. Each change of its money, access, computers or calls
/// does at least one of these. An account without a billing record stays open to the Worker from
/// before billing.
const GUARDED: [(&str, &str); 6] = [
    ("entry", "INSERT"),
    ("gateway_meta", "INSERT"),
    ("journal", "INSERT"),
    ("request", "UPDATE"),
    ("attempt", "INSERT"),
    ("attempt", "UPDATE"),
];

/// Makes the caller the only writer. Call this in a transaction. The claim is random, so that a
/// restored copy never gives an old one again. It has 53 bits, because the `lossy-control` build
/// has to find its own claim through a JS number.
pub fn claim(sql: &SqlStorage) -> Result<i64, Fail> {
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

/// Claims an account and closes it to every earlier Worker. Call this in a transaction.
pub fn claim_account(sql: &SqlStorage) -> Result<i64, Fail> {
    let claim = claim(sql)?;
    for (table, change) in GUARDED {
        // The Worker from before billing never writes a first billing record.
        let first = match (table, change) {
            ("gateway_meta", "INSERT") => "NEW.k = 'billing' OR",
            _ => "",
        };
        sql.exec(
            &format!(
                "CREATE TRIGGER IF NOT EXISTS writer_{table}_{change} BEFORE {change} ON {table}
                 WHEN (SELECT open FROM writer) = 0 AND ({first} {MANAGED})
                 BEGIN SELECT RAISE(ABORT, 'stale writer'); END"
            ),
            None,
        )?;
    }
    Ok(claim)
}

/// Lets the rest of the transaction write to the account, before its first billing record.
pub fn open(sql: &SqlStorage) -> Result<(), Fail> {
    sql.exec("UPDATE writer SET open = 1 WHERE open = 0", None)?;
    Ok(())
}

/// One change by the holder of `claim`.
pub fn change<T: 'static>(
    state: &State,
    claim: i64,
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
        f()
    })
}

/// The same for an account, where the triggers have to let the change pass.
pub fn change_account<T: 'static>(
    state: &State,
    claim: i64,
    f: impl FnOnce() -> Result<T, Fail> + 'static,
) -> Result<T, Fail> {
    let sql = state.storage().sql();
    change(state, claim, move || {
        sql.exec(&format!("UPDATE writer SET open = 1 WHERE {MANAGED}"), None)?;
        let out = f()?;
        sql.exec("UPDATE writer SET open = 0 WHERE open = 1", None)?;
        Ok(out)
    })
}
