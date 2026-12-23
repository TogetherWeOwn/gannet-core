//! The terms of the deployments, and the stores that the current one may write.
//!
//! Each deployment gets its own number in `WRITER_TERM`, higher than every one before. One object
//! keeps the current term and a record of each store that a term may write. The record is stored
//! before the first write, so the list is complete. The first call of a higher term ends the one
//! before: it gets no grant any more, and each of its stores is fenced. Only when the last fence is
//! confirmed is the new term ready. A store that does not answer keeps it waiting.
//!
//! Nothing here waits for a time or compares clocks. Each step can be repeated, and a deployment
//! that stops in the middle leaves the rest to the next call. To go back, the other build gets a
//! higher number. So the same steps serve both directions and a switch that is called off.
//!
//! Every term starts closed, and no admission of an earlier one counts. A store can be wrong and still
//! agree with itself, for example an older copy of it. Only books from elsewhere show that. So
//! `term/adopt` closes one store and compares what it holds with the books that the operator expects.
//! That admits this one closure of this one store, and there is no other way to admit stored rows.
//! It serves the first migration, a switch, a restore and a store that was missed alike. Until
//! `term/inventory` has explained every object that the platform lists, nobody gets a grant.
//!
//! An admission is kept with the operator's books, and a grant carries them. The store compares them
//! with its rows once more before it serves anybody. A repeated `term/adopt` and each
//! `term/inventory` ask for the same comparison. A store that disagrees closes and loses its
//! admission, whatever the phase says.

use std::collections::{BTreeMap, BTreeSet};

use gannet_core::api::from_wire;
use gannet_core::int::MAX_SAFE;
use gannet_core::receipt::AccountId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use worker::{Env, Response, SqlStorage, State};

use crate::account::{Fail, controlled_clock, json, remember_nonce, transaction};
use crate::exact::{self, int};
use crate::writer::{Admission, Closed, Held, Order, Verdict};
use crate::{CallError, Gate, capacity, inventory};

/// The name of the registry among the pools.
pub const REGISTRY: &str = "term";
/// The pools of a deployment. `term/inventory` explains no other one, so a record of one would keep
/// every later term closed.
pub const POOLS: [&str; 2] = [inventory::POT, capacity::POT];
/// Two builds must not share a number.
pub const BUILD: &str = "9cac851+term3";
/// How many stores one call fences, compares or releases at most. The next call goes on.
const BATCH: usize = 500;

pub const ENDED: Fail = Fail::Http(503, "term_ended");
pub const TAKEN: Fail = Fail::Http(503, "term_taken");
const NOT_OPEN: Fail = Fail::Http(503, "term_not_open");
const NOT_MIGRATED: Fail = Fail::Http(503, "not_migrated");
const UNREGISTERED: Fail = Fail::Http(409, "unregistered_store");
const UNREACHABLE: Fail = Fail::Http(503, "store_unreachable");
/// No store of that name can be part of a deployment.
pub const INVALID: Fail = Fail::Http(400, "invalid_store");

/// `term` is the last one whose writer or message a store may still see, and 0 once the store
/// confirmed the end of it. `admitted` is the closure whose books agreed, and 0 for a store that
/// this protocol started. `closures` counts the orders, so that each one has its own number.
/// `compared` is the last store that an unfinished `term/inventory` has compared.
const SCHEMA: [&str; 4] = [
    "CREATE TABLE IF NOT EXISTS system_nonce (nonce TEXT PRIMARY KEY, at_ms INTEGER NOT NULL) STRICT",
    "CREATE TABLE IF NOT EXISTS registry (
       id INTEGER PRIMARY KEY CHECK (id = 1), term INTEGER NOT NULL CHECK (term > 0),
       build TEXT NOT NULL, ready INTEGER NOT NULL CHECK (ready IN (0, 1)),
       phase TEXT NOT NULL CHECK (phase IN ('closed', 'open', 'released')),
       closures INTEGER NOT NULL CHECK (closures >= 0)
     ) STRICT",
    "CREATE TABLE IF NOT EXISTS store (
       binding TEXT NOT NULL, name TEXT NOT NULL, term INTEGER NOT NULL CHECK (term >= 0),
       admitted INTEGER CHECK (admitted >= 0), books TEXT,
       PRIMARY KEY (binding, name)
     ) STRICT",
    "CREATE TABLE IF NOT EXISTS compared (
       id INTEGER PRIMARY KEY CHECK (id = 1), binding TEXT NOT NULL, name TEXT NOT NULL
     ) STRICT",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    /// Stores are adopted, and nobody gets a grant.
    Closed,
    /// Every store that was there is explained. One that turns up later needs its own admission.
    Open,
    /// The stores go back to the Worker from before billing. Only a higher term ends that, and it
    /// starts with a new migration.
    Released,
}

#[derive(Serialize, Deserialize)]
struct Ask {
    term: i64,
    build: String,
    binding: String,
    name: String,
    held: Held,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Adoption {
    binding: String,
    name: AccountId,
    /// What the operator expects there. Null for an object that holds nothing.
    books: Value,
}

impl Adoption {
    /// Refuses a pool that this build does not have. Nothing may be stored for it, so this comes
    /// before the call starts a term, takes a number or closes a store. An account can have any name.
    fn known(self) -> Result<Self, Fail> {
        let known = match self.binding.as_str() {
            "ACCOUNT" => true,
            "CAPACITY" => POOLS.contains(&self.name.as_str()),
            _ => false,
        };
        known.then_some(self).ok_or(INVALID)
    }
}

/// What the platform and the operator's own list say. Only the operator can know that no earlier
/// deployment runs any more, so that has to be said each time.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Listing {
    earlier_stopped: bool,
    accounts: BTreeSet<AccountId>,
    /// The id of each object that has stored data, by binding.
    objects: Objects,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Objects {
    #[serde(rename = "ACCOUNT")]
    accounts: BTreeSet<String>,
    #[serde(rename = "CAPACITY")]
    pools: BTreeSet<String>,
}

#[derive(Serialize, Deserialize)]
struct Standing {
    #[serde(deserialize_with = "exact::de")]
    term: i64,
    build: String,
    #[serde(deserialize_with = "exact::de")]
    ready: i64,
    phase: Phase,
    #[serde(deserialize_with = "exact::de")]
    stores: i64,
    /// Stores that an earlier term could still write.
    #[serde(deserialize_with = "exact::de")]
    waiting: i64,
    /// Stores that nobody may write before they are adopted.
    #[serde(deserialize_with = "exact::de")]
    unreconciled: i64,
}

impl Standing {
    fn ready(&self) -> Result<(), Fail> {
        if self.ready == 0 {
            return Err(NOT_OPEN);
        }
        Ok(())
    }

    fn adopts(&self) -> Result<(), Fail> {
        self.ready()?;
        if self.phase == Phase::Released {
            return Err(Fail::Http(409, "released"));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct Store {
    binding: String,
    name: String,
    #[serde(deserialize_with = "exact::de_opt")]
    admitted: Option<i64>,
    books: Option<String>,
}

impl Store {
    /// The books that the operator sent. Null for a store that this protocol started.
    fn books(&self) -> Result<Value, Fail> {
        let books = self.books.as_deref().map(serde_json::from_str).transpose();
        Ok(books?.unwrap_or(Value::Null))
    }
}

const STORE: &str = "SELECT binding, name, CAST(admitted AS TEXT) AS admitted, books FROM store";

fn store(sql: &SqlStorage, binding: &str, name: &str) -> Result<Option<Store>, Fail> {
    let rows: Vec<Store> = sql
        .exec(
            &format!("{STORE} WHERE binding = ?1 AND name = ?2"),
            vec![binding.into(), name.into()],
        )?
        .to_array()?;
    Ok(rows.into_iter().next())
}

/// The term of this deployment. Without a number it is the first one. That is safe, because any
/// other build or a later term refuses it.
pub fn own(env: &Env) -> Result<i64, Fail> {
    let Ok(term) = env.var("WRITER_TERM") else {
        return Ok(1);
    };
    term.to_string()
        .parse()
        .ok()
        .filter(|term| (1..=MAX_SAFE as i64).contains(term))
        .ok_or(Fail::Http(503, "invalid_term"))
}

/// Whether this is the test stand. Only that one has a controlled clock and no number, so it has
/// nothing to migrate, and its cases may name pools of their own.
pub fn stand(env: &Env) -> bool {
    crate::synthetic(env) && controlled_clock(env) && env.var("WRITER_TERM").is_err()
}

fn gate(env: &Env, binding: &str, name: &str) -> Result<Gate, Fail> {
    Ok(Gate {
        stub: env.durable_object(binding)?.get_by_name(name)?,
        env: env.clone(),
        account: AccountId::parse(REGISTRY).expect("fixed registry name"),
        authorization: None,
    })
}

#[derive(Deserialize)]
struct Refusal {
    error: String,
}

fn code(refused: &CallError) -> Option<String> {
    let refusal = serde_json::from_str::<Refusal>(&refused.body);
    refusal.ok().map(|refusal| refusal.error)
}

fn unanswered(refused: CallError) -> Fail {
    match code(&refused).as_deref() {
        Some("term_ended") => ENDED,
        Some("schema_mismatch") => Fail::Http(503, "schema_mismatch"),
        _ => UNREACHABLE,
    }
}

fn books_differ(found: &Value) -> Result<Response, Fail> {
    let differ = serde_json::json!({ "error": "books_differ", "books": found });
    Ok(json(409, &differ)?)
}

/// Asks the registry for one store and gets its admitted books. Without an answer there is no grant.
pub async fn grant(
    env: &Env,
    term: i64,
    binding: &str,
    name: String,
    held: Held,
) -> Result<Value, Fail> {
    let ask = Ask {
        term,
        build: BUILD.into(),
        binding: binding.into(),
        name,
        held,
    };
    let asked = gate(env, "CAPACITY", REGISTRY)?
        .call::<_, Value>("term/grant", &ask)
        .await;
    asked.map_err(|refused| match code(&refused).as_deref() {
        Some("term_ended") => ENDED,
        Some("term_not_open") => NOT_OPEN,
        Some("term_taken") => TAKEN,
        Some("not_migrated") => NOT_MIGRATED,
        Some("unregistered_store") => UNREGISTERED,
        _ => Fail::Http(503, "term_unreachable"),
    })
}

/// The registry object at work for one term. It has no writer of its own. Each change compares the
/// term in its own transaction, so it does not matter which process runs it.
struct Registry<'a> {
    state: &'a State,
    env: &'a Env,
    term: i64,
    build: String,
}

/// Everything that the registry object answers.
pub async fn serve(state: &State, env: &Env, op: &str, body: &str) -> Result<Response, Fail> {
    let sql = state.storage().sql();
    transaction(state, {
        let sql = sql.clone();
        move || {
            for table in SCHEMA {
                sql.exec(table, None)?;
            }
            Ok(())
        }
    })?;
    let own = || -> Result<Registry, Fail> {
        Ok(Registry {
            state,
            env,
            term: own(env)?,
            build: BUILD.into(),
        })
    };
    match op {
        "nonce" => {
            #[derive(Deserialize)]
            struct In {
                nonce: String,
            }
            let input: In = serde_json::from_str(body)?;
            let now = worker::Date::now().as_millis() as i64;
            transaction(state, move || remember_nonce(&sql, &input.nonce, now))?;
            Ok(json(200, &serde_json::json!({}))?)
        }
        "term/grant" => {
            let ask: Ask = serde_json::from_str(body)?;
            let registry = Registry {
                state,
                env,
                term: ask.term,
                build: ask.build.clone(),
            };
            registry.fence().await?;
            Ok(json(
                200,
                &registry.turn(move |sql, now| admit(sql, now, &ask))?,
            )?)
        }
        "term/open" => {
            let registry = own()?;
            registry.fence().await?;
            Ok(json(200, &registry.turn(|_, now| Ok(now))?)?)
        }
        "term/adopt" => {
            let input = from_wire::<Adoption>(body.as_bytes())?.known()?;
            let registry = own()?;
            registry.fence().await?;
            registry.adopt(input).await
        }
        "term/inventory" => {
            let input: Listing = from_wire(body.as_bytes())?;
            let registry = own()?;
            registry.fence().await?;
            if !input.earlier_stopped {
                return Err(Fail::Http(409, "earlier_not_stopped"));
            }
            let uncompared = registry.compare().await?;
            registry.explain(input, uncompared)
        }
        "term/release" => {
            let registry = own()?;
            registry.fence().await?;
            registry.release().await
        }
        _ => Err(Fail::Http(404, "unknown_op")),
    }
}

/// Gives one store to the term. Stored rows need the admission of exactly the closure that the store
/// has. Without any rows there is nothing to compare, unless a record says otherwise. The store itself
/// compares its rows with the books that this gives back.
fn admit(sql: &SqlStorage, now: Standing, ask: &Ask) -> Result<Value, Fail> {
    now.ready()?;
    if now.phase != Phase::Open {
        return Err(NOT_MIGRATED);
    }
    let Some(closure) = ask.held.closure else {
        return Err(UNREGISTERED);
    };
    let books = match store(sql, &ask.binding, &ask.name)? {
        Some(known) if known.admitted == Some(closure) => known.books()?,
        None if !ask.held.stored && closure == 0 => Value::Null,
        _ => return Err(UNREGISTERED),
    };
    sql.exec(
        "INSERT INTO store (binding, name, term, admitted) VALUES (?1, ?2, ?3, 0)
         ON CONFLICT (binding, name) DO UPDATE SET term = excluded.term",
        vec![
            ask.binding.as_str().into(),
            ask.name.as_str().into(),
            int(now.term),
        ],
    )?;
    Ok(books)
}

/// Each closure gets its own number, also one that nobody is going to admit.
fn next_closure(sql: &SqlStorage) -> Result<i64, Fail> {
    #[derive(Deserialize)]
    struct Next {
        #[serde(deserialize_with = "exact::de")]
        closure: i64,
    }
    let next: Next = sql
        .exec(
            "UPDATE registry SET closures = closures + 1
             RETURNING CAST(closures AS TEXT) AS closure",
            None,
        )?
        .one()?;
    Ok(next.closure)
}

const STANDING: &str =
    "SELECT CAST(term AS TEXT) AS term, build, CAST(ready AS TEXT) AS ready, phase,
            (SELECT CAST(COUNT(*) AS TEXT) FROM store) AS stores,
            (SELECT CAST(COUNT(*) AS TEXT) FROM store s
             WHERE s.term BETWEEN 1 AND registry.term - 1) AS waiting,
            (SELECT CAST(COUNT(*) AS TEXT) FROM store WHERE admitted IS NULL) AS unreconciled
     FROM registry";

/// Starts `term` if it is higher than the stored one, and tells where it stands. It starts closed, and
/// each store needs books of its own again. Call this in a transaction.
fn enter(sql: &SqlStorage, term: i64, build: &str, first: &str) -> Result<Standing, Fail> {
    let higher = "WHERE EXISTS (SELECT 1 FROM registry WHERE term < ?1)";
    sql.exec(&format!("DELETE FROM compared {higher}"), vec![int(term)])?;
    sql.exec(
        &format!("UPDATE store SET admitted = NULL, books = NULL {higher}"),
        vec![int(term)],
    )?;
    sql.exec(
        "INSERT INTO registry (id, term, build, ready, phase, closures) VALUES (1, ?1, ?2, 0, ?3, 0)
         ON CONFLICT (id) DO UPDATE SET term = excluded.term, build = excluded.build, ready = 0,
           phase = 'closed'
         WHERE term < excluded.term",
        vec![int(term), build.into(), first.into()],
    )?;
    sql.exec(
        "UPDATE registry SET ready = 1 WHERE ready = 0 AND term = ?1
           AND NOT EXISTS (SELECT 1 FROM store WHERE term BETWEEN 1 AND ?1 - 1)",
        vec![int(term)],
    )?;
    let now: Standing = sql.exec(STANDING, None)?.one()?;
    if now.term > term {
        return Err(ENDED);
    }
    if now.build != build {
        return Err(TAKEN);
    }
    Ok(now)
}

impl Registry<'_> {
    /// One transaction in which this term is still the current one.
    fn turn<T: 'static>(
        &self,
        f: impl FnOnce(&SqlStorage, Standing) -> Result<T, Fail> + 'static,
    ) -> Result<T, Fail> {
        let sql = self.state.storage().sql();
        let (term, build) = (self.term, self.build.clone());
        let first = if stand(self.env) { "open" } else { "closed" };
        transaction(self.state, move || {
            let now = enter(&sql, term, &build, first)?;
            f(&sql, now)
        })
    }

    /// Sends the term to each store that `rows` selects, in the order of the key.
    async fn each(
        &self,
        rows: &str,
        op: &str,
        mut done: impl FnMut(Store, Result<(), CallError>) -> Result<(), Fail>,
    ) -> Result<(), Fail> {
        let sql = self.state.storage().sql();
        let (mut binding, mut name) = (String::new(), String::new());
        for _ in 0..BATCH {
            let next: Vec<Store> = sql
                .exec(
                    &format!(
                        "{STORE} WHERE {rows} AND (binding, name) > (?2, ?3)
                         ORDER BY binding, name LIMIT 1"
                    ),
                    vec![
                        int(self.term),
                        binding.as_str().into(),
                        name.as_str().into(),
                    ],
                )?
                .to_array()?;
            let Some(store) = next.into_iter().next() else {
                break;
            };
            binding.clone_from(&store.binding);
            name.clone_from(&store.name);
            let reply = gate(self.env, &binding, &name)?.call(op, &self.term).await;
            done(store, reply)?;
        }
        Ok(())
    }

    /// Ends the earlier terms in each of their stores. One that gives no answer keeps its term, so
    /// this one does not get ready.
    async fn fence(&self) -> Result<(), Fail> {
        if self.turn(|_, now| Ok(now))?.ready == 1 {
            return Ok(());
        }
        let sql = self.state.storage().sql();
        let earlier = "term BETWEEN 1 AND ?1 - 1";
        self.each(earlier, "term/fence", |store, fenced| {
            if fenced.is_ok() {
                sql.exec(
                    "UPDATE store SET term = 0
                     WHERE binding = ?2 AND name = ?3 AND term BETWEEN 1 AND ?1 - 1",
                    vec![int(self.term), store.binding.into(), store.name.into()],
                )?;
            }
            Ok(())
        })
        .await
    }

    /// Admits one store. The closure comes first, so nobody changes the books between the comparison
    /// and the admission. A stop in between leaves the store closed, and the next call closes it
    /// again under a new number.
    async fn adopt(&self, input: Adoption) -> Result<Response, Fail> {
        let Adoption {
            binding,
            name,
            books,
        } = input;
        let name = name.as_str().to_owned();
        let order = self.turn({
            let (binding, name) = (binding.clone(), name.clone());
            move |sql, now| {
                now.adopts()?;
                let closure = next_closure(sql)?;
                let admitted = store(sql, &binding, &name)?.and_then(|known| known.admitted);
                sql.exec(
                    "INSERT INTO store (binding, name, term) VALUES (?1, ?2, ?3)
                     ON CONFLICT (binding, name) DO UPDATE SET term = excluded.term",
                    vec![binding.into(), name.into(), int(now.term)],
                )?;
                Ok(Order {
                    term: now.term,
                    closure,
                    admitted,
                })
            }
        })?;
        let reply = gate(self.env, &binding, &name)?
            .call::<_, Closed>("term/close", &order)
            .await;
        let closed = reply.map_err(unanswered)?;
        if let Closed::InService = closed
            && let Some(known) = store(&self.state.storage().sql(), &binding, &name)?
            && let Verdict::Differs(found) = self.verify(&known).await?
        {
            return books_differ(&found);
        }
        self.turn(move |sql, now| {
            now.adopts()?;
            let found = match closed {
                Closed::Books(found) => found,
                // The same books again confirm the admission. Other ones do not change it.
                Closed::InService => {
                    let known = store(sql, &binding, &name)?.and_then(|known| known.books);
                    let same = known.is_some_and(|known| {
                        serde_json::from_str::<Value>(&known).is_ok_and(|known| known == books)
                    });
                    return if same {
                        Ok(json(200, &serde_json::json!({ "books": books }))?)
                    } else {
                        Err(Fail::Http(409, "store_in_service"))
                    };
                }
                Closed::Later(closure) => {
                    sql.exec(
                        "UPDATE registry SET closures = ?1 WHERE closures < ?1",
                        vec![int(closure)],
                    )?;
                    return Ok(json(
                        503,
                        &serde_json::json!({ "error": "closure_superseded" }),
                    )?);
                }
            };
            // A store whose entries and stored balance disagree fits no books, not even its own.
            if found != books || found.get("served").is_some() {
                return books_differ(&found);
            }
            sql.exec(
                "UPDATE store SET admitted = ?3, books = ?4
                 WHERE binding = ?1 AND name = ?2 AND (admitted IS NULL OR admitted < ?3)",
                vec![
                    binding.into(),
                    name.into(),
                    int(order.closure),
                    found.to_string().into(),
                ],
            )?;
            Ok(json(200, &serde_json::json!({ "books": found }))?)
        })
    }

    /// Asks an admitted store whether its rows still agree. If not, it has closed, and its admission
    /// ends here. An answer that is lost in between leaves it closed all the same.
    async fn verify(&self, known: &Store) -> Result<Verdict, Fail> {
        let Some(closure) = known.admitted else {
            return Ok(Verdict::Agrees);
        };
        let admission = Admission {
            term: self.term,
            closure,
            books: known.books()?,
        };
        let verdict = gate(self.env, &known.binding, &known.name)?
            .call("term/verify", &admission)
            .await
            .map_err(unanswered)?;
        if let Verdict::Differs(_) = verdict {
            self.state.storage().sql().exec(
                "UPDATE store SET admitted = NULL, books = NULL
                 WHERE binding = ?1 AND name = ?2 AND admitted = ?3",
                vec![
                    known.binding.as_str().into(),
                    known.name.as_str().into(),
                    int(closure),
                ],
            )?;
        }
        Ok(verdict)
    }

    /// Has each admitted store read its rows again, and tells how many are left for the next call.
    /// Once none is left, the next call starts over.
    async fn compare(&self) -> Result<i64, Fail> {
        #[derive(Default, Deserialize)]
        struct Last {
            binding: String,
            name: String,
        }
        #[derive(Deserialize)]
        struct Left {
            #[serde(deserialize_with = "exact::de")]
            left: i64,
        }
        self.turn(|_, now| now.adopts())?;
        let sql = self.state.storage().sql();
        let after = "admitted IS NOT NULL AND (binding, name) > (?1, ?2)";
        let last: Vec<Last> = sql
            .exec("SELECT binding, name FROM compared", None)?
            .to_array()?;
        let Last {
            mut binding,
            mut name,
        } = last.into_iter().next().unwrap_or_default();
        for _ in 0..BATCH {
            let next: Vec<Store> = sql
                .exec(
                    &format!("{STORE} WHERE {after} ORDER BY binding, name LIMIT 1"),
                    vec![binding.as_str().into(), name.as_str().into()],
                )?
                .to_array()?;
            let Some(known) = next.into_iter().next() else {
                break;
            };
            self.verify(&known).await?;
            Store { binding, name, .. } = known;
        }
        let at: Vec<worker::SqlStorageValue> = vec![binding.into(), name.into()];
        let Left { left } = sql
            .exec(
                &format!("SELECT CAST(COUNT(*) AS TEXT) AS left FROM store WHERE {after}"),
                at.clone(),
            )?
            .one()?;
        if left == 0 {
            sql.exec("DELETE FROM compared", None)?;
        } else {
            sql.exec(
                "INSERT OR REPLACE INTO compared (id, binding, name) VALUES (1, ?1, ?2)",
                at,
            )?;
        }
        Ok(left)
    }

    /// Compares the records with what the platform lists and with the operator's accounts. Only a
    /// complete match ends the migration. Later it only reports. A store whose rows no longer agree
    /// has lost its admission by now, so it is one that nobody has reconciled.
    fn explain(&self, listing: Listing, uncompared: i64) -> Result<Response, Fail> {
        let env = self.env.clone();
        self.turn(move |sql, now| {
            now.adopts()?;
            let known: Vec<Store> = sql.exec(STORE, None)?.to_array()?;
            let mut records: BTreeMap<(String, String), bool> = BTreeMap::new();
            for name in &listing.accounts {
                records.insert(("ACCOUNT".into(), name.as_str().into()), false);
            }
            for pool in POOLS {
                records.insert(("CAPACITY".into(), pool.into()), false);
            }
            let mut unnamed = Vec::new();
            for store in known {
                let named = serde_json::json!({ "binding": store.binding, "name": store.name });
                let admitted = store.admitted.is_some();
                if records
                    .insert((store.binding, store.name), admitted)
                    .is_none()
                {
                    unnamed.push(named);
                }
            }
            let mut listed = BTreeMap::from([
                ("ACCOUNT", listing.objects.accounts),
                ("CAPACITY", listing.objects.pools),
            ]);
            let id = |binding: &str, name: &str| -> Result<String, Fail> {
                let objects = env.durable_object(binding)?;
                Ok(objects.id_from_name(name)?.to_string())
            };
            let registry = id("CAPACITY", REGISTRY)?;
            let (mut unlisted, mut unreconciled) = (Vec::new(), Vec::new());
            for ((binding, name), admitted) in records {
                let id = id(&binding, &name)?;
                let objects = listed.get_mut(binding.as_str());
                let there = objects.is_some_and(|objects| objects.remove(&id));
                let store = serde_json::json!({ "binding": binding, "name": name });
                if !there {
                    unlisted.push(store.clone());
                }
                if !admitted {
                    unreconciled.push(store);
                }
            }
            if let Some(pools) = listed.get_mut("CAPACITY") {
                pools.remove(&registry);
            }
            // A list that misses a known store is not the operator's whole list. It could miss an
            // account that the platform lost, and then nothing would name that one.
            let complete = uncompared == 0
                && unnamed.is_empty()
                && unlisted.is_empty()
                && unreconciled.is_empty()
                && listed.values().all(BTreeSet::is_empty);
            if complete {
                sql.exec("UPDATE registry SET phase = 'open'", None)?;
            }
            let phase = if complete { Phase::Open } else { now.phase };
            let report = serde_json::json!({
                "phase": phase,
                "complete": complete,
                "unexplained": listed,
                "unnamed": unnamed,
                "unlisted": unlisted,
                "unreconciled": unreconciled,
                "uncompared": uncompared,
            });
            Ok(json(if complete { 200 } else { 409 }, &report)?)
        })
    }

    /// Gives every store back to the Worker from before billing. That one compares nothing and serves at
    /// once. So each store has to hold the books that were compared under this number, and nobody was
    /// served under it. None comes back without a new migration. A store that the other Worker cannot
    /// read refuses and stays closed to it.
    async fn release(&self) -> Result<Response, Fail> {
        let phase = self.turn(|_, now| {
            now.ready()?;
            Ok(now.phase)
        })?;
        let uncompared = match phase {
            Phase::Closed => self.compare().await?,
            _ => 0,
        };
        let refusal = self.turn(move |sql, now| match now.phase {
            Phase::Open => Err(Fail::Http(409, "still_open")),
            Phase::Closed if uncompared + now.unreconciled > 0 => {
                let report = serde_json::json!({
                    "error": "unreconciled",
                    "unreconciled": now.unreconciled,
                    "uncompared": uncompared,
                });
                Ok(Some(json(409, &report)?))
            }
            Phase::Closed => {
                sql.exec("UPDATE registry SET phase = 'released'", None)?;
                Ok(None)
            }
            Phase::Released => Ok(None),
        })?;
        if let Some(refusal) = refusal {
            return Ok(refusal);
        }
        let sql = self.state.storage().sql();
        let mut refused = Vec::new();
        self.each("term = ?1", "term/release", |store, released| {
            let Err(error) = released else {
                sql.exec(
                    "UPDATE store SET term = 0 WHERE binding = ?2 AND name = ?3 AND term = ?1",
                    vec![int(self.term), store.binding.into(), store.name.into()],
                )?;
                return Ok(());
            };
            refused.push(serde_json::json!({
                "binding": store.binding,
                "name": store.name,
                "error": code(&error).unwrap_or_else(|| "store_unreachable".into()),
            }));
            Ok(())
        })
        .await?;
        self.turn(move |sql, now| {
            #[derive(Deserialize)]
            struct Left {
                #[serde(deserialize_with = "exact::de")]
                left: i64,
            }
            let Left { left } = sql
                .exec(
                    "SELECT CAST(COUNT(*) AS TEXT) AS left FROM store WHERE term > 0",
                    None,
                )?
                .one()?;
            let report =
                serde_json::json!({ "phase": now.phase, "left": left, "refused": refused });
            Ok(json(if left == 0 { 200 } else { 409 }, &report)?)
        })
    }
}
