//! One writer for each account and for each pool, also while one deployment replaces another.
//!
//! Each deployment has a number, its term. A store belongs to one term, and inside that term to
//! the object that claimed it last. Both are stored with the rows, and each change compares the
//! claim in its own transaction. So the change of a replaced object is refused at commit, however
//! long it was on its way and whatever any clock says.
//!
//! `term.rs` knows which stores the last term may write. A higher term fences each of them before
//! it opens. Until then it writes nothing.
//!
//! An earlier Worker knows no term. Triggers refuse everything that it writes, in every account and
//! in every pool. A store that such a Worker could write is closed first, and then its books are
//! compared. Each closure has a number, and the registry admits the one closure whose books agreed.
//! The Worker from before billing gets a store back only through `release`.
//!
//! An admission says what the rows were. So nobody is served from them before they were read again,
//! in the transaction that makes the claim.

use std::cell::Cell;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use worker::{Env, SqlStorage, State};

use crate::account::{Fail, transaction};
use crate::exact::{self, int};
use crate::term;

pub type Guarded = &'static [(&'static str, &'static str)];

/// What needs the claim. Each change of an account's money, access, plan, computers or calls does at
/// least one of these.
pub const ACCOUNT: Guarded = &[
    ("entry", "INSERT"),
    ("gateway_meta", "INSERT"),
    ("journal", "INSERT"),
    ("request", "UPDATE"),
    ("attempt", "INSERT"),
    ("attempt", "UPDATE"),
    ("plan", "INSERT"),
    ("plan", "UPDATE"),
    ("burst_allowance", "UPDATE"),
];
/// An earlier Worker writes `headroom` each time it loads a pool, so it does not even get that far.
pub const POOL: Guarded = &[
    ("headroom", "INSERT"),
    ("estimate", "INSERT"),
    ("allocation", "INSERT"),
    ("proof", "INSERT"),
    ("revocation", "INSERT"),
];

/// `granted` says that the registry knows this store as one that the term writes. `build` is the last
/// one that claimed it, and empty while nobody has since the closure. `closure` counts up, and 0 is a
/// store that this protocol started. `open` is 1 inside a change and 2 while the Worker from before
/// billing may serve.
const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS tenure (
   id INTEGER PRIMARY KEY CHECK (id = 1), term INTEGER NOT NULL CHECK (term > 0), build TEXT NOT NULL,
   granted INTEGER NOT NULL CHECK (granted IN (0, 1)), closure INTEGER NOT NULL CHECK (closure >= 0),
   claim INTEGER NOT NULL, open INTEGER NOT NULL CHECK (open IN (0, 1, 2))
 ) STRICT";

/// The sums of an account's entries, as its writers left them. `billing.rs` keeps them. They are null in
/// a pool, and in an account that no build with these sums has started or closed.
pub const SUMS: [&str; 5] = [
    "entries",
    "monthly",
    "monthly_held",
    "wallet",
    "wallet_held",
];

const STALE: Fail = Fail::Http(503, "stale_writer");
const DIFFER: Fail = Fail::Http(409, "books_differ");

#[derive(Deserialize)]
struct Tenure {
    #[serde(deserialize_with = "exact::de")]
    term: i64,
    build: String,
    #[serde(deserialize_with = "exact::de")]
    granted: i64,
    #[serde(deserialize_with = "exact::de")]
    closure: i64,
    #[serde(deserialize_with = "exact::de")]
    open: i64,
}

/// What the registry has to know about a store before it gives a grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    /// Whether the tables of an account or of a pool are there.
    pub stored: bool,
    /// The last closure. None while an earlier Worker can write what is there.
    pub closure: Option<i64>,
}

/// The right to write a store in one term, under the closure that it had when that was asked.
/// `admitted` are the books of that closure, and None if this term has the store already.
pub struct Grant {
    term: i64,
    closure: Option<i64>,
    admitted: Option<Value>,
}

/// What the rows of a store have to agree with before anybody is served from them.
pub enum Against<'a> {
    /// Nobody has written since the closure, so they are the admitted books.
    Books(&'a Value),
    /// Writers of this protocol have worked here since. The rows are what they left, and they still
    /// begin with the admitted books. Null is a store that began empty.
    Since(&'a Value),
    /// This term has the store already. What it serves is what the last writer left.
    Left,
}

/// The admission that a store is asked about.
#[derive(Serialize, Deserialize)]
pub struct Admission {
    pub term: i64,
    pub closure: i64,
    pub books: Value,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Agrees,
    /// The store is closed now, and holds these books. Null if it has none under that closure.
    Differs(Value),
}

/// One closure, as the registry orders it. `admitted` is the one that it last admitted.
#[derive(Serialize, Deserialize)]
pub struct Order {
    pub term: i64,
    pub closure: i64,
    pub admitted: Option<i64>,
}

/// What the store answers to an order.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Closed {
    /// Nobody can write these books now.
    Books(Value),
    /// The admitted closure still holds, or a writer has this store in this term.
    InService,
    /// The order came after a later one.
    Later(i64),
}

pub fn exists(sql: &SqlStorage, object: &str) -> Result<bool, Fail> {
    let found: Vec<Value> = sql
        .exec(
            &format!("SELECT 1 AS one FROM sqlite_master WHERE {object}"),
            None,
        )?
        .to_array()?;
    Ok(!found.is_empty())
}

fn schema(sql: &SqlStorage) -> Result<(), Fail> {
    sql.exec(SCHEMA, None)?;
    if !exists(sql, "name = 'tenure' AND sql GLOB '*wallet_held*'")? {
        for sum in SUMS {
            sql.exec(
                &format!("ALTER TABLE tenure ADD COLUMN {sum} INTEGER"),
                None,
            )?;
        }
    }
    Ok(())
}

fn tenure(sql: &SqlStorage) -> Result<Option<Tenure>, Fail> {
    if !exists(sql, "type = 'table' AND name = 'tenure'")? {
        return Ok(None);
    }
    let rows: Vec<Tenure> = sql
        .exec(
            "SELECT CAST(term AS TEXT) AS term, build, CAST(granted AS TEXT) AS granted,
                    CAST(closure AS TEXT) AS closure, CAST(open AS TEXT) AS open FROM tenure",
            None,
        )?
        .to_array()?;
    Ok(rows.into_iter().next())
}

fn held(sql: &SqlStorage, stored: bool, known: Option<&Tenure>) -> Result<Held, Fail> {
    let guarded = exists(sql, "type = 'trigger' AND name GLOB 'tenure_*'")?;
    let closure = match known {
        Some(Tenure { open: 2, .. }) => None,
        _ if stored && !guarded => None,
        Some(known) => Some(known.closure),
        None => Some(0),
    };
    Ok(Held { stored, closure })
}

/// Asks for the right to write this store in the term of this deployment. Nothing is stored here
/// yet. The registry keeps its record first, so that it can never miss a store that the term
/// writes. A store that has the grant needs no registry any more.
pub async fn admit(state: &State, env: &Env, binding: &str, stored: bool) -> Result<Grant, Fail> {
    let term = term::own(env)?;
    let sql = state.storage().sql();
    let known = tenure(&sql)?;
    let held = held(&sql, stored, known.as_ref())?;
    let closure = held.closure;
    if let Some(known) = known {
        if known.term > term {
            return Err(term::ENDED);
        }
        if known.term == term && known.granted == 1 {
            return if known.build == term::BUILD {
                Ok(Grant {
                    term,
                    closure,
                    admitted: None,
                })
            } else {
                Err(term::TAKEN)
            };
        }
    }
    let name = state.id().name().ok_or(Fail::Http(503, "unnamed_store"))?;
    let admitted = term::grant(env, term, binding, name, held).await?;
    Ok(Grant {
        term,
        closure,
        admitted: Some(admitted),
    })
}

/// Reads the rows again and gives the books that disagree. A store without rows agrees only if
/// nothing was admitted either.
fn disagrees(
    known: Option<&Tenure>,
    stored: bool,
    admitted: Option<&Value>,
    differs: impl FnOnce(Against) -> Result<Option<Value>, Fail>,
) -> Result<Option<Value>, Fail> {
    if !stored {
        return Ok(admitted
            .is_some_and(|books| !books.is_null())
            .then_some(Value::Null));
    }
    differs(match admitted {
        None => Against::Left,
        Some(books) if known.is_some_and(|known| known.build.is_empty()) => Against::Books(books),
        Some(books) => Against::Since(books),
    })
}

/// Makes the caller the only writer. Call this in a transaction, after `admit`. `differs` reads the
/// rows, and nothing is claimed if they disagree. `layout` prepares the tables. The grant can come
/// late. Then a later term, a closure, a release or the first row of an earlier Worker has ended it.
/// The claim is random, so that a restored copy never gives an old one again. It has 53 bits, because
/// the `lossy-control` build has to find its own claim through a JS number.
pub fn claim(
    sql: &SqlStorage,
    grant: &Grant,
    stored: bool,
    guarded: Guarded,
    differs: impl FnOnce(Against) -> Result<Option<Value>, Fail>,
    layout: impl FnOnce() -> Result<(), Fail>,
) -> Result<i64, Fail> {
    let known = tenure(sql)?;
    if known.as_ref().is_some_and(|t| t.term > grant.term) {
        return Err(term::ENDED);
    }
    let now = held(sql, stored, known.as_ref())?.closure;
    if now.is_none() || now != grant.closure {
        return Err(STALE);
    }
    schema(sql)?;
    if disagrees(known.as_ref(), stored, grant.admitted.as_ref(), differs)?.is_some() {
        return Err(DIFFER);
    }
    retire(sql)?;
    let claim: Claim = sql
        .exec(
            "INSERT INTO tenure (id, term, build, granted, closure, claim, open)
             VALUES (1, ?1, ?2, 1, 0, random() >> 11, 1)
             ON CONFLICT (id) DO UPDATE SET term = excluded.term, build = excluded.build,
               granted = 1, claim = excluded.claim, open = 1
             RETURNING CAST(claim AS TEXT) AS claim",
            vec![int(grant.term), term::BUILD.into()],
        )?
        .one()?;
    layout()?;
    guard(sql, guarded)?;
    shut(sql)?;
    Ok(claim.claim)
}

#[derive(Deserialize)]
struct Claim {
    #[serde(deserialize_with = "exact::de")]
    claim: i64,
}

/// Closes a store to every Worker and reads its books. Call this in a transaction. `layout` prepares
/// the tables and tells whether there are any. The order can come twice or late, so it never
/// touches a store that is in service or that a later order closed.
pub fn close(
    sql: &SqlStorage,
    order: &Order,
    stored: bool,
    guarded: Guarded,
    layout: impl FnOnce() -> Result<bool, Fail>,
    books: impl FnOnce() -> Result<Value, Fail>,
) -> Result<Closed, Fail> {
    let known = tenure(sql)?;
    let now = held(sql, stored, known.as_ref())?;
    if let Some(known) = known {
        if known.term > order.term || (known.term == order.term && known.open == 2) {
            return Err(term::ENDED);
        }
        let granted = known.term == order.term && known.granted == 1;
        if now.closure.is_some() && (granted || order.admitted == now.closure) {
            return Ok(Closed::InService);
        }
        if known.closure >= order.closure {
            return Ok(Closed::Later(known.closure));
        }
    }
    retire(sql)?;
    schema(sql)?;
    sql.exec(
        "INSERT INTO tenure (id, term, build, granted, closure, claim, open)
         VALUES (1, ?1, '', 0, ?2, random() >> 11, 1)
         ON CONFLICT (id) DO UPDATE SET term = excluded.term, build = '', granted = 0,
           closure = excluded.closure, claim = excluded.claim, open = 1",
        vec![int(order.term), int(order.closure)],
    )?;
    let books = if layout()? {
        guard(sql, guarded)?;
        books()?
    } else {
        Value::Null
    };
    shut(sql)?;
    Ok(Closed::Books(books))
}

/// Reads the rows of an admitted store again. If they disagree, the store is closed before it answers,
/// and only another adoption opens it. Call this in a transaction.
pub fn verify(
    sql: &SqlStorage,
    admission: &Admission,
    stored: bool,
    differs: impl FnOnce(Against) -> Result<Option<Value>, Fail>,
) -> Result<Verdict, Fail> {
    let known = tenure(sql)?;
    if known.as_ref().is_some_and(|t| t.term > admission.term) {
        return Err(term::ENDED);
    }
    let closure = held(sql, stored, known.as_ref())?.closure;
    if known.is_some() {
        schema(sql)?;
    }
    let found = if closure == Some(admission.closure) {
        match disagrees(known.as_ref(), stored, Some(&admission.books), differs) {
            // Rows that this build refuses to read agree with no books either.
            Err(Fail::Http(_, why)) => Some(serde_json::json!({ "unreadable": why })),
            found => found?,
        }
    } else {
        Some(Value::Null)
    };
    let Some(books) = found else {
        return Ok(Verdict::Agrees);
    };
    if known.is_some() {
        sql.exec(
            "UPDATE tenure SET granted = 0, claim = random() >> 11, open = 0",
            None,
        )?;
    }
    Ok(Verdict::Differs(books))
}

/// The end of one term's work, before any store goes back to the Worker from before billing.
#[derive(Serialize, Deserialize)]
pub struct Stop {
    pub term: i64,
    pub closure: i64,
}

/// Closes the store under a number that nobody admits. So a grant that is still on its way comes too
/// late.
pub fn stop(state: &State, order: Stop) -> Result<(), Fail> {
    let sql = state.storage().sql();
    transaction(state, move || {
        if tenure(&sql)?.is_some_and(|known| known.term > order.term) {
            return Err(term::ENDED);
        }
        schema(&sql)?;
        sql.exec(
            "INSERT INTO tenure (id, term, build, granted, closure, claim, open)
             VALUES (1, ?1, '', 0, ?2, random() >> 11, 0)
             ON CONFLICT (id) DO UPDATE SET term = excluded.term, granted = 0,
               closure = excluded.closure, claim = excluded.claim, open = 0
             WHERE open != 2 AND closure < excluded.closure",
            vec![int(order.term), int(order.closure)],
        )?;
        Ok(())
    })
}

/// Ends every earlier term in this store, also one that has never written here. It can come late,
/// twice or after the store has a writer in this term, and then it changes nothing.
pub fn fence(state: &State, term: i64) -> Result<(), Fail> {
    let sql = state.storage().sql();
    transaction(state, move || {
        schema(&sql)?;
        sql.exec(
            "INSERT INTO tenure (id, term, build, granted, closure, claim, open)
             VALUES (1, ?1, '', 0, 0, random() >> 11, 0)
             ON CONFLICT (id) DO UPDATE SET term = excluded.term, granted = 0,
               claim = excluded.claim, open = 0
             WHERE term < excluded.term",
            vec![int(term)],
        )?;
        Ok(())
    })
}

/// Gives the store back to the Worker from before billing. `check` says whether that one can read
/// it. The triggers stay and refuse a first billing record, so a later Worker can sell nothing here.
pub fn release(
    state: &State,
    term: i64,
    check: impl FnOnce(&SqlStorage) -> Result<(), Fail> + 'static,
) -> Result<(), Fail> {
    let sql = state.storage().sql();
    transaction(state, move || {
        if tenure(&sql)?.is_some_and(|known| known.term > term) {
            return Err(term::ENDED);
        }
        check(&sql)?;
        schema(&sql)?;
        sql.exec(
            "INSERT INTO tenure (id, term, build, granted, closure, claim, open)
             VALUES (1, ?1, '', 0, 0, random() >> 11, 2)
             ON CONFLICT (id) DO UPDATE SET term = excluded.term, granted = 0,
               claim = excluded.claim, open = 2",
            vec![int(term)],
        )?;
        Ok(())
    })
}

/// 4c2de2c to 9cac851 keep their claim in a table `writer` and drop nothing that is there. A view
/// of that name has no claim for them and takes none.
fn retire(sql: &SqlStorage) -> Result<(), Fail> {
    #[derive(Deserialize)]
    struct Trigger {
        name: String,
    }
    if exists(sql, "type = 'table' AND name = 'writer'")? {
        let triggers: Vec<Trigger> = sql
            .exec(
                "SELECT name FROM sqlite_master WHERE type = 'trigger' AND name GLOB 'writer_*'",
                None,
            )?
            .to_array()?;
        for Trigger { name } in triggers {
            sql.exec(&format!("DROP TRIGGER {name}"), None)?;
        }
        sql.exec("DROP TABLE writer", None)?;
    }
    sql.exec(
        "CREATE VIEW IF NOT EXISTS writer AS SELECT 1 AS id, 0 AS claim, 0 AS open WHERE 0",
        None,
    )?;
    Ok(())
}

/// Installs the triggers. Only a change by the holder of the claim passes them.
fn guard(sql: &SqlStorage, guarded: Guarded) -> Result<(), Fail> {
    for (table, change) in guarded {
        // The Worker from before billing never writes a first billing record.
        let released = match (*table, *change) {
            ("gateway_meta", "INSERT") => "NEW.k = 'billing'",
            _ => "0",
        };
        sql.exec(
            &format!(
                "CREATE TRIGGER IF NOT EXISTS tenure_{table}_{change} BEFORE {change} ON {table}
                 WHEN CASE (SELECT open FROM tenure) WHEN 1 THEN 0 WHEN 2 THEN {released} ELSE 1 END
                 BEGIN SELECT RAISE(ABORT, 'stale writer'); END"
            ),
            None,
        )?;
    }
    Ok(())
}

/// Ends the transaction that was open to its own writes.
fn shut(sql: &SqlStorage) -> Result<(), Fail> {
    sql.exec("UPDATE tenure SET open = 0", None)?;
    Ok(())
}

/// Refuses everyone but the holder of `claim`. Only true until the turn or the transaction ends.
pub fn check(sql: &SqlStorage, claim: i64) -> Result<(), Fail> {
    let held: Vec<Value> = sql
        .exec(
            "SELECT 1 AS one FROM tenure WHERE claim = ?1",
            vec![int(claim)],
        )?
        .to_array()?;
    if held.is_empty() {
        return Err(STALE);
    }
    Ok(())
}

/// Carries out an order of the registry. If it ended the claim of this object, the next call asks for
/// the store again. An object that another one replaced before stays refused.
pub fn obey<T>(state: &State, claim: &Cell<i64>, order: impl FnOnce() -> T) -> T {
    let sql = state.storage().sql();
    let held = || check(&sql, claim.get()).is_ok();
    let before = held();
    let reply = order();
    if before && !held() {
        claim.set(0);
    }
    reply
}

/// One change by the holder of `claim`. The triggers let only this transaction pass.
pub fn change<T: 'static>(
    state: &State,
    claim: i64,
    f: impl FnOnce() -> Result<T, Fail> + 'static,
) -> Result<T, Fail> {
    let sql = state.storage().sql();
    transaction(state, move || {
        check(&sql, claim)?;
        sql.exec("UPDATE tenure SET open = 1", None)?;
        let out = f()?;
        shut(&sql)?;
        Ok(out)
    })
}
