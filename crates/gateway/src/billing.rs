//! Durable billing state belongs to the same writer as holds and membership.
//! Unmanaged accounts stay on schema 2. At the first mutation the writer marks
//! the account so that an old Worker cannot spend past renewal or a refund.

use gannet_core::access::Role;
use gannet_core::billing::{Billing, Context, Error, TERM_MS, View};
use gannet_core::int::MAX_SAFE;
use gannet_core::money::{Amount, Total};
use gannet_core::plan::TierId;
use gannet_core::receipt::{AccountId, Balance};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use worker::{SqlStorage, SqlStorageValue};

use crate::access;
use crate::account::{self, Fail, Plan, SCHEMA_VERSION};
use crate::ledger::{Ledger, LedgerError};
use crate::writer::{Against, SUMS};

const VERSION: &str = "2+billing-v1";
/// A processor purchase is registered. An earlier Worker would take less for proof about a refund,
/// so it must not serve this account.
const LINKED: &str = "2+billing-v7";
/// Something that was said about a refund still has to be explained, and spending waits for it.
const OPEN_REFUNDS: &str = "2+billing-v8";
/// The rows of earlier builds. They can hold a failed or canceled refund that was recorded without
/// any proof, and the cutoff stored with them may then still allow spending.
const EARLIER_LINKED: [&str; 2] = ["2+billing-v2", "2+billing-v5"];
/// They stand for an open refund. The cutoff stored with the second one may allow spending too.
const EARLIER_OPEN: [&str; 3] = ["2+billing-v3", "2+billing-v4", "2+billing-v6"];

fn version_of(book: &Billing) -> &'static str {
    match (book.has_stripe_links(), book.has_open_refunds()) {
        (false, _) => VERSION,
        (true, false) => LINKED,
        (true, true) => OPEN_REFUNDS,
    }
}

pub fn clock(now: i64, controlled: bool, at: Option<i64>) -> Result<i64, Fail> {
    match at {
        None => Ok(now),
        Some(t) if controlled && (0..=MAX_SAFE as i64 - TERM_MS).contains(&t) => Ok(t),
        _ => Err(Fail::Http(400, "invalid_billing_clock")),
    }
}

pub fn load(sql: &SqlStorage) -> Result<Option<Billing>, Fail> {
    let mismatch = || Fail::Http(503, "schema_mismatch");
    #[derive(Deserialize)]
    struct Marker {
        v: String,
    }
    let marker: Vec<Marker> = sql
        .exec("SELECT v FROM gateway_meta WHERE k = 'schema'", None)?
        .to_array()?;
    // A later release can change any other table, so its marker is read alone.
    let version = marker.first().map_or("", |m| m.v.as_str());
    let earlier = EARLIER_LINKED.contains(&version) || EARLIER_OPEN.contains(&version);
    if !earlier && ![SCHEMA_VERSION, VERSION, LINKED, OPEN_REFUNDS].contains(&version) {
        return Err(mismatch());
    }
    #[derive(Deserialize)]
    struct Row {
        billing: Option<String>,
        posting: Option<String>,
        latest: Option<String>,
        revisions: String,
        stop_at: Option<String>,
        links: Option<String>,
    }
    let row: Row = sql
        .exec(
            "SELECT (SELECT v FROM gateway_meta WHERE k = 'billing') AS billing,
                    (SELECT v FROM gateway_meta WHERE k = 'billing_post') AS posting,
                    (SELECT v FROM gateway_meta WHERE k = 'billing_stop') AS stop_at,
                    (SELECT v FROM gateway_meta WHERE k = 'stripe_links') AS links,
                    (SELECT CAST(COUNT(*) AS TEXT) FROM gateway_meta WHERE k GLOB 'billing *') AS revisions,
                    (SELECT event_key FROM entry WHERE event_key GLOB 'billing *'
                     ORDER BY seq DESC LIMIT 1) AS latest",
            None,
        )?
        .one()?;
    if row.latest != row.posting {
        return Err(mismatch());
    }
    match (version, row.billing) {
        (SCHEMA_VERSION, None)
            if row.posting.is_none()
                && row.stop_at.is_none()
                && row.links.is_none()
                && row.revisions == "0" =>
        {
            Ok(None)
        }
        (version, Some(data)) if version != SCHEMA_VERSION => {
            let book: Billing = serde_json::from_str(&data).map_err(|_| mismatch())?;
            let linked = book.has_stripe_links();
            let open = book.has_open_refunds();
            let expected = match version_of(&book) {
                LINKED if EARLIER_LINKED.contains(&version) => version,
                // An earlier build could close an account that this one keeps open.
                OPEN_REFUNDS if earlier => version,
                now => now,
            };
            if book.revision() == 0
                || version != expected
                || row.links != linked.then(|| book.stripe_link_count().to_string())
                || row.revisions != book.revision().to_string()
                || (!(earlier && open) && row.stop_at != Some(book.stop_at().to_string()))
                || row.posting.is_some_and(|key| {
                    key.strip_prefix("billing ")
                        .and_then(|n| n.parse::<u64>().ok())
                        .is_none_or(|n| n > book.revision())
                })
            {
                return Err(mismatch());
            }
            Ok(Some(book))
        }
        _ => Err(mismatch()),
    }
}

pub fn require_unmanaged(sql: &SqlStorage) -> Result<(), Fail> {
    if load(sql)?.is_some() {
        return Err(Fail::Http(409, "billing_managed"));
    }
    Ok(())
}

fn members(sql: &SqlStorage) -> Result<u64, Fail> {
    #[derive(Deserialize)]
    struct Row {
        n: String,
    }
    let row: Row = sql
        .exec(
            "SELECT CAST(COUNT(*) AS TEXT) AS n FROM member WHERE active = 1",
            None,
        )?
        .one()?;
    row.n
        .parse()
        .map_err(|_| Fail::Http(503, "invalid_members"))
}

pub fn check_new_member(sql: &SqlStorage, now: i64) -> Result<(), Fail> {
    if let Some(book) = load(sql)?
        && (book.blocks_spend(now) || members(sql)? >= book.seat_limit().unwrap_or(1))
    {
        return Err(Fail::Http(409, "no_free_seat"));
    }
    Ok(())
}

/// The ledger of the account. None if nobody owns it yet.
fn ledger(sql: &SqlStorage) -> Result<Option<Ledger>, Fail> {
    #[derive(Deserialize)]
    struct Owner {
        account: AccountId,
    }
    let owner: Vec<Owner> = sql
        .exec("SELECT account FROM access_account", None)?
        .to_array()?;
    let Some(Owner { account }) = owner.first() else {
        return Ok(None);
    };
    Ok(Some(Ledger::open(sql, account, 0)?))
}

/// What the account holds, as an operator can derive it from the books alone. It covers the balance
/// and every total of `billing/report`. Amounts are whole picodollars in decimal text, so a comparison
/// is exact.
pub fn books(sql: &SqlStorage) -> Result<Value, Fail> {
    #[derive(Deserialize)]
    struct Row {
        books: String,
        held: String,
    }
    let row: Row = sql
        .exec(
            "SELECT json_object(
               'account', (SELECT account FROM access_account),
               'members', (SELECT CAST(COUNT(*) AS TEXT) FROM member WHERE active = 1),
               'seats', (SELECT CAST(purchased AS TEXT) FROM plan),
               'burst', (SELECT CAST(cap AS TEXT) FROM burst_allowance WHERE enabled = 1),
               'requests', (SELECT CAST(COUNT(*) AS TEXT) FROM request),
               'entries', CAST(COUNT(*) AS TEXT),
               'monthly', CAST(COALESCE(SUM(monthly_available), 0) AS TEXT),
               'monthly_held', CAST(COALESCE(SUM(monthly_held), 0) AS TEXT),
               'wallet', CAST(COALESCE(SUM(wallet_available), 0) AS TEXT),
               'wallet_held', CAST(COALESCE(SUM(wallet_held), 0) AS TEXT)
             ) AS books, CAST(COALESCE(SUM(monthly_held + wallet_held), 0) AS TEXT) AS held
             FROM entry",
            None,
        )?
        .one()?;
    let mut books: Value = serde_json::from_str(&row.books)?;
    // The balance that is served starts at a stored sum. Where the entries add up to another one, the
    // books name it, and no backup agrees with them.
    if let Some(ledger) = ledger(sql)? {
        let served = ledger.recorded().ok().map(|(balance, _)| balance);
        let entries = [
            books["monthly"].clone(),
            books["wallet"].clone(),
            row.held.into(),
        ];
        let sums =
            |b: Balance| [b.monthly, b.wallet, b.held].map(|sum| sum.pico().to_string().into());
        if served.map(sums) != Some(entries) {
            books["served"] = serde_json::to_value(served)?;
        }
    }
    books["billing"] = match load(sql)? {
        None => Value::Null,
        Some(book) => {
            let report = book.report().map_err(|e| Fail::Http(409, e.code()))?;
            serde_json::json!({
                "revision": book.revision().to_string(),
                "gross": report.gross.pico().to_string(),
                "fees": report.fees.pico().to_string(),
                "refunds": report.refunds.pico().to_string(),
                "pending_net": report.pending_net.pico().to_string(),
                "suspense": report.suspense_pico.to_string(),
                "disputed": report.disputed.pico().to_string(),
            })
        }
    };
    Ok(books)
}

/// Starts the sums that the writers leave in `tenure`. Call this only for an account that begins here,
/// or in the closure whose books the registry then compares. From then on a trigger adds each entry in
/// the transaction that stores it. So a row that changed in any other way no longer agrees with them.
pub fn count(sql: &SqlStorage) -> Result<(), Fail> {
    sql.exec(
        "UPDATE tenure SET (entries, monthly, monthly_held, wallet, wallet_held) =
           (SELECT COUNT(*), COALESCE(SUM(monthly_available), 0), COALESCE(SUM(monthly_held), 0),
                   COALESCE(SUM(wallet_available), 0), COALESCE(SUM(wallet_held), 0) FROM entry)",
        None,
    )?;
    sql.exec(
        "CREATE TRIGGER IF NOT EXISTS tenure_sums AFTER INSERT ON entry BEGIN
           UPDATE tenure SET entries = entries + 1, monthly = monthly + NEW.monthly_available,
             monthly_held = monthly_held + NEW.monthly_held, wallet = wallet + NEW.wallet_available,
             wallet_held = wallet_held + NEW.wallet_held;
         END",
        None,
    )?;
    Ok(())
}

/// One row of sums, `columns` of `rows`, under the names that the books use.
fn sums(sql: &SqlStorage, columns: [&str; 5], rows: &str) -> Result<Value, Fail> {
    #[derive(Deserialize)]
    struct Row {
        sums: String,
    }
    let [entries, monthly, monthly_held, wallet, wallet_held] = columns;
    let row: Row = sql
        .exec(
            &format!(
                "SELECT json_object(
                   'entries', CAST({entries} AS TEXT), 'monthly', CAST({monthly} AS TEXT),
                   'monthly_held', CAST({monthly_held} AS TEXT), 'wallet', CAST({wallet} AS TEXT),
                   'wallet_held', CAST({wallet_held} AS TEXT)
                 ) AS sums FROM {rows}"
            ),
            None,
        )?
        .one()?;
    Ok(serde_json::from_str(&row.sums)?)
}

/// What the writers left. All of it is null if nobody has counted yet, and then nothing agrees.
fn left(sql: &SqlStorage) -> Result<Value, Fail> {
    sums(sql, SUMS, "tenure")
}

/// The sums of the first entries.
fn first(sql: &SqlStorage, count: u64) -> Result<Value, Fail> {
    let columns = [
        "COUNT(*)",
        "COALESCE(SUM(monthly_available), 0)",
        "COALESCE(SUM(monthly_held), 0)",
        "COALESCE(SUM(wallet_available), 0)",
        "COALESCE(SUM(wallet_held), 0)",
    ];
    let rows = format!("(SELECT * FROM entry ORDER BY seq LIMIT {count})");
    sums(sql, columns, &rows)
}

/// The books of the account if its rows disagree with `against`.
pub fn differs(sql: &SqlStorage, against: &Against) -> Result<Option<Value>, Fail> {
    let same = |a: &Value, b: &Value| SUMS.iter().all(|sum| a[sum] == b[sum]);
    let agrees = match against {
        Against::Books(admitted) => books(sql)? == **admitted,
        Against::Since(admitted) => {
            // The admitted entries still come first, whatever was added since.
            let begins = match admitted["entries"].as_str().map(str::parse) {
                None => true,
                Some(Err(_)) => false,
                Some(Ok(count)) => same(&first(sql, count)?, admitted),
            };
            let now = books(sql)?;
            begins && now.get("served").is_none() && same(&now, &left(sql)?)
        }
        Against::Left => match ledger(sql)?.map(|ledger| ledger.balance()) {
            None | Some(Ok(_)) => true,
            Some(Err(LedgerError::BooksDiffer)) => false,
            Some(Err(unreadable)) => return Err(unreadable.into()),
        },
    };
    if agrees {
        return Ok(None);
    }
    books(sql).map(Some)
}

/// Whether an earlier Worker may serve this account. The one from before billing cannot read a
/// managed account. A later one can, but nothing could end its writes once this build is back.
pub fn check_downgrade(sql: &SqlStorage) -> Result<(), Fail> {
    if load(sql)?.is_some() {
        return Err(Fail::Http(409, "unsafe_downgrade"));
    }
    Ok(())
}

pub fn check_spend(sql: &SqlStorage, now: i64) -> Result<(), LedgerError> {
    #[derive(Deserialize)]
    struct Gate {
        #[serde(deserialize_with = "crate::exact::de_opt")]
        stop: Option<i64>,
    }
    // The next change rewrites a row of an earlier build. Until then its cutoff can be wrong. Such
    // a build wrote null for a refund that no transaction explains.
    let earlier = EARLIER_OPEN.iter().chain(&EARLIER_LINKED);
    let earlier: Vec<SqlStorageValue> = earlier.map(|version| (*version).into()).collect();
    let gate: Gate = sql
        .exec(
            "SELECT (SELECT CASE
                       WHEN (SELECT v FROM gateway_meta WHERE k = 'schema') IN (?1, ?2, ?3) THEN '0'
                       WHEN (SELECT v FROM gateway_meta WHERE k = 'schema') IN (?4, ?5)
                        AND (SELECT instr(v, '\"reversal\":null') FROM gateway_meta
                             WHERE k = 'billing') THEN '0'
                       ELSE v END
                     FROM gateway_meta WHERE k = 'billing_stop') AS stop",
            earlier,
        )?
        .one()?;
    if gate.stop.is_some_and(|stop| now >= stop) {
        return Err(LedgerError::BillingReconciliation);
    }
    Ok(())
}

fn stopped(sql: &SqlStorage, now: i64) -> Result<bool, LedgerError> {
    match check_spend(sql, now) {
        Err(LedgerError::BillingReconciliation) => Ok(true),
        other => other.map(|()| false),
    }
}

/// The balance that a member can use. While billing stops new spend, nothing is spendable. Every
/// reply with a current balance takes it from here. A receipt keeps the one of the ledger.
pub fn usable(sql: &SqlStorage, ledger: &Ledger, now: i64) -> Result<Balance, Fail> {
    let mut balance = ledger.balance()?;
    if stopped(sql, now)? {
        balance.spendable = Amount::ZERO;
    }
    Ok(balance)
}

#[derive(Serialize)]
pub struct Shown {
    #[serde(flatten)]
    balance: Balance,
    #[serde(skip_serializing_if = "Option::is_none")]
    disputed: Option<Total>,
}

/// The usable balance, and for an owner also how much is under review.
pub fn shown(sql: &SqlStorage, ledger: &Ledger, now: i64, role: Role) -> Result<Shown, Fail> {
    let balance = usable(sql, ledger, now)?;
    let mut disputed = None;
    if role == Role::Owner
        && stopped(sql, now)?
        && let Some(book) = load(sql)?
    {
        let report = book.report().map_err(|e| Fail::Http(409, e.code()))?;
        disputed = Some(report.disputed).filter(|total| *total != Total::default());
    }
    Ok(Shown { balance, disputed })
}

/// Called only inside Account::tx. A preflight observes a proposed change
/// before requesting inventory. The real checkout rechecks the owner, ledger,
/// member count and billing revision after the inventory round trip.
pub fn apply(
    sql: &SqlStorage,
    ledger: &Ledger,
    account: AccountId,
    now_ms: i64,
    preflight: bool,
    reference: Option<String>,
    step: impl FnOnce(&mut Billing, &Context) -> Result<View, Error>,
) -> Result<View, Fail> {
    let mut book = load(sql)?.unwrap_or_default();
    let revision = book.revision();
    let prior_seats = book.seat_limit();
    let plan = account::plan(sql)?;
    let ctx = Context {
        account,
        now_ms,
        members: members(sql)?,
        burst_enabled: plan.burst_enabled,
        balance: ledger.balance()?,
        wallet_debit: ledger.last_wallet_debit()?,
    };
    let view = step(&mut book, &ctx).map_err(|e| Fail::Http(409, e.code()))?;
    if preflight || book.revision() == revision {
        return Ok(view);
    }
    // The same key joins an M1 posting to its originating command or delivery.
    // A replay, a quote and a preflight never append to this history.
    let event = format!("billing {}", book.revision());
    let reference = reference.ok_or(Fail::Http(500, "missing_billing_reference"))?;
    sql.exec(
        "INSERT INTO gateway_meta (k, v) VALUES (?1, ?2)",
        vec![event.as_str().into(), reference.into()],
    )?;
    if (view.monthly, view.wallet) != (ctx.balance.monthly, ctx.balance.wallet) {
        ledger.post_billing(&event, ctx.balance, view.monthly, view.wallet)?;
        sql.exec(
            "INSERT OR REPLACE INTO gateway_meta (k, v) VALUES ('billing_post', ?1)",
            vec![event.into()],
        )?;
    }
    if let Some(seats) = book.seat_limit() {
        let price = view.tier.unwrap_or(TierId::Usd20).seat_price();
        if prior_seats != Some(seats)
            || (price, seats) != (plan.seat_price, plan.purchased)
            || plan.members > seats
        {
            account::set_plan(
                sql,
                &Plan {
                    seat_price: price,
                    members: ctx.members.min(seats),
                    purchased: seats,
                    burst_enabled: view.burst_enabled,
                    burst_cap: if view.burst_enabled {
                        plan.burst_cap
                    } else {
                        Amount::ZERO
                    },
                },
            )?;
        } else if plan.burst_enabled && !view.burst_enabled {
            access::set_allowance(sql, false, Amount::ZERO)?;
        }
    }
    if book.has_stripe_links() {
        sql.exec(
            "INSERT OR REPLACE INTO gateway_meta (k, v) VALUES ('stripe_links', ?1)",
            vec![book.stripe_link_count().to_string().into()],
        )?;
    }
    sql.exec(
        "INSERT OR REPLACE INTO gateway_meta (k, v) VALUES ('schema', ?1), ('billing', ?2), ('billing_stop', ?3)",
        vec![version_of(&book).into(), serde_json::to_string(&book)?.into(), book.stop_at().to_string().into()],
    )?;
    Ok(view)
}
