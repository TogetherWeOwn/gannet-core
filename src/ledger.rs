use std::path::PathBuf;
use std::time::Duration;

use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior, ffi, params,
};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::catalog::{Catalog, Item, PriceError, Usage};
use crate::int::{SafeInt, SafeUint, UnsafeInteger};
use crate::money::{Amount, Overflow};
use crate::receipt::{
    AccountId, Balance, CorrectionReason, Corrects, DenyReason, EventKey, PendingReason, Receipt,
    ReceiptContract, ReleaseReason, RequestKey, Split, Status,
};

const SCHEMA: &str = include_str!("schema.sql");
const SCHEMA_VERSION: i64 = 1;

pub struct Store {
    pub dir: PathBuf,
    pub wait: Duration,
    pub clock: fn() -> i64,
}

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("another writer holds this account")]
    WriterBusy,
    #[error("the file belongs to another account")]
    WrongAccount,
    #[error("the file was written by a newer schema")]
    SchemaTooNew,
    #[error(transparent)]
    Storage(#[from] rusqlite::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    #[error("the key was already used with a different payload")]
    Conflict,
    #[error("unknown request")]
    UnknownRequest,
    #[error("unknown price version")]
    UnknownPriceVersion,
    #[error("unknown item")]
    UnknownItem,
    #[error("usage does not match the held item")]
    UsageMismatch,
    #[error("usage exceeds the hold")]
    UsageExceedsHold,
    #[error("the request is not settled")]
    NotSettled,
    #[error("the refund exceeds the remaining charge")]
    CorrectionExceedsCharge,
    #[error("invalid request")]
    InvalidRequest,
    #[error("amount overflow")]
    Overflow,
    #[error("a receipt integer would exceed what JavaScript reads exactly")]
    UnsafeInteger,
    #[error("ledger invariant broken")]
    Invariant,
    #[error(transparent)]
    Storage(#[from] rusqlite::Error),
}

impl From<Overflow> for LedgerError {
    fn from(_: Overflow) -> LedgerError {
        LedgerError::Overflow
    }
}

impl From<UnsafeInteger> for LedgerError {
    fn from(_: UnsafeInteger) -> LedgerError {
        LedgerError::UnsafeInteger
    }
}

impl From<PriceError> for LedgerError {
    fn from(e: PriceError) -> LedgerError {
        match e {
            PriceError::UnknownItem => LedgerError::UnknownItem,
            PriceError::UsageMismatch => LedgerError::UsageMismatch,
            PriceError::UnsafeInteger(_) => LedgerError::UnsafeInteger,
            PriceError::Overflow(_) => LedgerError::Overflow,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Monthly,
    Wallet,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Credit {
    pub source: Source,
    pub amount: Amount,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hold {
    pub price_version: String,
    pub item: Item,
    pub max: Amount,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Correction {
    pub refund: Amount,
    pub reason: CorrectionReason,
}

impl Store {
    pub fn open(&self, account: &AccountId) -> Result<Ledger, OpenError> {
        let mut conn = Connection::open(self.dir.join(format!("{account}.sqlite")))?;
        conn.busy_timeout(self.wait)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let tx = match conn.transaction_with_behavior(TransactionBehavior::Exclusive) {
            Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == ErrorCode::DatabaseBusy => {
                return Err(OpenError::WriterBusy);
            }
            tx => tx?,
        };
        tx.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
        match tx.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? {
            0 => {
                tx.execute_batch(SCHEMA)?;
                tx.execute(
                    "INSERT INTO account (id, account) VALUES (1, ?1)",
                    [account.as_str()],
                )?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            SCHEMA_VERSION => {
                let stored: String =
                    tx.query_row("SELECT account FROM account", [], |r| r.get(0))?;
                if stored != account.as_str() {
                    return Err(OpenError::WrongAccount);
                }
            }
            _ => return Err(OpenError::SchemaTooNew),
        }
        tx.commit()?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        Ok(self.writer(conn, account))
    }

    pub(crate) fn writer(&self, conn: Connection, account: &AccountId) -> Ledger {
        Ledger {
            conn,
            issuer: Issuer {
                account: account.clone(),
                clock: self.clock,
            },
        }
    }
}

pub struct Ledger {
    pub(crate) conn: Connection,
    issuer: Issuer,
}

struct Issuer {
    account: AccountId,
    clock: fn() -> i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Credit,
    Hold,
    Deny,
    Pending,
    Settle,
    Release,
    Correct,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Credit => "credit",
            Kind::Hold => "hold",
            Kind::Deny => "deny",
            Kind::Pending => "pending",
            Kind::Settle => "settle",
            Kind::Release => "release",
            Kind::Correct => "correct",
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Deltas {
    monthly_available: i64,
    monthly_held: i64,
    wallet_available: i64,
    wallet_held: i64,
}

struct Entry<'a> {
    event_key: &'a str,
    fingerprint: String,
    kind: Kind,
    hold_seq: Option<i64>,
    deltas: Deltas,
}

struct Head {
    request: RequestKey,
    event: EventKey,
    price_version: String,
    item: Item,
}

enum Inserted {
    New(i64),
    Existing(Option<String>),
}

enum Found {
    Held {
        seq: i64,
        split: Split,
        receipt: Receipt,
    },
    Denied(Receipt),
}

impl Ledger {
    pub fn credit(&mut self, event: &EventKey, credit: &Credit) -> Result<Balance, LedgerError> {
        if credit.amount == Amount::ZERO {
            return Err(LedgerError::InvalidRequest);
        }
        let amount = signed(credit.amount);
        let deltas = match credit.source {
            Source::Monthly => Deltas {
                monthly_available: amount,
                ..Deltas::default()
            },
            Source::Wallet => Deltas {
                wallet_available: amount,
                ..Deltas::default()
            },
        };
        let entry = Entry {
            event_key: event.as_str(),
            fingerprint: fingerprint(
                json!({ "op": "credit", "source": credit.source, "amount": credit.amount }),
            ),
            kind: Kind::Credit,
            hold_seq: None,
            deltas,
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Inserted::New(_) = insert(&tx, &entry, (self.issuer.clock)())? {
            let balance = balance(&tx)?;
            tx.commit()?;
            return Ok(balance);
        }
        drop(tx);
        self.balance()
    }

    pub fn hold(&mut self, request: &RequestKey, hold: &Hold) -> Result<Receipt, LedgerError> {
        if hold.max == Amount::ZERO {
            return Err(LedgerError::InvalidRequest);
        }
        let catalog =
            Catalog::for_version(&hold.price_version).ok_or(LedgerError::UnknownPriceVersion)?;
        if !catalog.has_item(&hold.item) {
            return Err(LedgerError::UnknownItem);
        }
        let fingerprint = fingerprint(json!({
            "op": "hold",
            "price_version": hold.price_version,
            "item": hold.item,
            "max": hold.max,
        }));
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let before = balance(&tx)?;
        let (kind, deltas, status) = if hold.max > before.spendable {
            let status = Status::Denied {
                reason: DenyReason::InsufficientFunds,
                required: hold.max,
                spendable: before.spendable,
            };
            (Kind::Deny, Deltas::default(), status)
        } else {
            let monthly = hold.max.min(before.monthly);
            let wallet = hold
                .max
                .checked_sub(monthly)
                .ok_or(LedgerError::Invariant)?;
            let deltas = Deltas {
                monthly_available: -signed(monthly),
                monthly_held: signed(monthly),
                wallet_available: -signed(wallet),
                wallet_held: signed(wallet),
            };
            (
                Kind::Hold,
                deltas,
                Status::Held {
                    held: Split::new(monthly, wallet)?,
                },
            )
        };
        let entry = Entry {
            event_key: request.as_str(),
            fingerprint,
            kind,
            hold_seq: None,
            deltas,
        };
        let head = Head {
            request: request.clone(),
            event: request.into(),
            price_version: hold.price_version.clone(),
            item: hold.item.clone(),
        };
        record(tx, &self.issuer, &entry, head, Ok(status))
    }

    pub fn settle(
        &mut self,
        request: &RequestKey,
        event: &EventKey,
        usage: &Usage,
    ) -> Result<Receipt, LedgerError> {
        let fingerprint =
            fingerprint(json!({ "op": "settle", "request": request, "usage": usage }));
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(receipt) = replay(&tx, event, &fingerprint)? {
            return Ok(receipt);
        }
        let (hold_seq, split, hold) = match find_hold(&tx, request)? {
            Found::Denied(receipt) => return Ok(receipt),
            Found::Held {
                seq,
                split,
                receipt,
            } => (seq, split, receipt),
        };
        let catalog = Catalog::for_version(&hold.price_version).ok_or(LedgerError::Invariant)?;
        let lines = catalog.price(&hold.item, usage)?;
        let total = lines
            .iter()
            .try_fold(Amount::ZERO, |sum, line| sum.checked_add(line.amount))?;
        if total > split.total {
            return Err(LedgerError::UsageExceedsHold);
        }
        let monthly = total.min(split.monthly);
        let wallet = total.checked_sub(monthly).ok_or(LedgerError::Invariant)?;
        let charged = Split::new(monthly, wallet)?;
        let released = Split::new(
            split
                .monthly
                .checked_sub(monthly)
                .ok_or(LedgerError::Invariant)?,
            split
                .wallet
                .checked_sub(wallet)
                .ok_or(LedgerError::Invariant)?,
        )?;
        let deltas = Deltas {
            monthly_available: signed(released.monthly),
            monthly_held: -signed(split.monthly),
            wallet_available: signed(released.wallet),
            wallet_held: -signed(split.wallet),
        };
        let entry = Entry {
            event_key: event.as_str(),
            fingerprint,
            kind: Kind::Settle,
            hold_seq: Some(hold_seq),
            deltas,
        };
        let status = Status::Settled {
            lines,
            charged,
            released,
        };
        record(tx, &self.issuer, &entry, head(hold, event), Ok(status))
    }

    pub fn release(
        &mut self,
        request: &RequestKey,
        event: &EventKey,
        reason: ReleaseReason,
    ) -> Result<Receipt, LedgerError> {
        let fingerprint =
            fingerprint(json!({ "op": "release", "request": request, "reason": reason }));
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(receipt) = replay(&tx, event, &fingerprint)? {
            return Ok(receipt);
        }
        let (hold_seq, split, hold) = match find_hold(&tx, request)? {
            Found::Denied(receipt) => return Ok(receipt),
            Found::Held {
                seq,
                split,
                receipt,
            } => (seq, split, receipt),
        };
        let deltas = Deltas {
            monthly_available: signed(split.monthly),
            monthly_held: -signed(split.monthly),
            wallet_available: signed(split.wallet),
            wallet_held: -signed(split.wallet),
        };
        let entry = Entry {
            event_key: event.as_str(),
            fingerprint,
            kind: Kind::Release,
            hold_seq: Some(hold_seq),
            deltas,
        };
        let status = Status::Released {
            reason,
            released: split,
        };
        record(tx, &self.issuer, &entry, head(hold, event), Ok(status))
    }

    pub fn mark_pending(
        &mut self,
        request: &RequestKey,
        event: &EventKey,
        reason: PendingReason,
    ) -> Result<Receipt, LedgerError> {
        let fingerprint =
            fingerprint(json!({ "op": "pending", "request": request, "reason": reason }));
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(receipt) = replay(&tx, event, &fingerprint)? {
            return Ok(receipt);
        }
        let (hold_seq, split, hold) = match find_hold(&tx, request)? {
            Found::Denied(receipt) => return Ok(receipt),
            Found::Held {
                seq,
                split,
                receipt,
            } => (seq, split, receipt),
        };
        if let Some(resolution) = resolution_of(&tx, hold_seq, Kind::Settle)? {
            return parse(&resolution);
        }
        let entry = Entry {
            event_key: event.as_str(),
            fingerprint,
            kind: Kind::Pending,
            hold_seq: Some(hold_seq),
            deltas: Deltas::default(),
        };
        let status = Status::Pending {
            reason,
            disputed: split,
        };
        record(tx, &self.issuer, &entry, head(hold, event), Ok(status))
    }

    pub fn correct(
        &mut self,
        request: &RequestKey,
        event: &EventKey,
        correction: &Correction,
    ) -> Result<Receipt, LedgerError> {
        if correction.refund == Amount::ZERO {
            return Err(LedgerError::InvalidRequest);
        }
        let fingerprint = fingerprint(json!({
            "op": "correct",
            "request": request,
            "refund": correction.refund,
            "reason": correction.reason,
        }));
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(receipt) = replay(&tx, event, &fingerprint)? {
            return Ok(receipt);
        }
        let (hold_seq, hold) = match find_hold(&tx, request)? {
            Found::Denied(_) => return Err(LedgerError::NotSettled),
            Found::Held { seq, receipt, .. } => (seq, receipt),
        };
        let settlement: Option<String> = tx
            .query_row(
                "SELECT receipt FROM entry WHERE hold_seq = ?1 AND kind = 'settle' ORDER BY seq LIMIT 1",
                [hold_seq],
                |r| r.get(0),
            )
            .optional()?;
        let Receipt {
            event: settle_event,
            sequence: settle_seq,
            status,
            ..
        } = parse(&settlement.ok_or(LedgerError::NotSettled)?)?;
        let Status::Settled { charged, .. } = status else {
            return Err(LedgerError::Invariant);
        };
        let (refunded_monthly, refunded_wallet): (i64, i64) = tx.query_row(
            "SELECT COALESCE(SUM(monthly_available), 0), COALESCE(SUM(wallet_available), 0) FROM entry WHERE hold_seq = ?1 AND kind = 'correct'",
            [hold_seq],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let open_monthly = charged
            .monthly
            .checked_sub(unsigned(refunded_monthly)?)
            .ok_or(LedgerError::Invariant)?;
        let open_wallet = charged
            .wallet
            .checked_sub(unsigned(refunded_wallet)?)
            .ok_or(LedgerError::Invariant)?;
        let wallet = correction.refund.min(open_wallet);
        let monthly = correction
            .refund
            .checked_sub(wallet)
            .ok_or(LedgerError::Invariant)?;
        let outcome = if monthly > open_monthly {
            Err(LedgerError::CorrectionExceedsCharge)
        } else {
            Ok(Status::Corrected {
                reason: correction.reason,
                corrects: Corrects {
                    event: settle_event,
                    sequence: settle_seq,
                },
                refunded: Split::new(monthly, wallet)?,
            })
        };
        let deltas = Deltas {
            monthly_available: signed(monthly),
            wallet_available: signed(wallet),
            ..Deltas::default()
        };
        let entry = Entry {
            event_key: event.as_str(),
            fingerprint,
            kind: Kind::Correct,
            hold_seq: Some(hold_seq),
            deltas,
        };
        record(tx, &self.issuer, &entry, head(hold, event), outcome)
    }

    pub fn balance(&self) -> Result<Balance, LedgerError> {
        balance(&self.conn)
    }

    pub fn receipts(&self, request: &RequestKey) -> Result<Vec<Receipt>, LedgerError> {
        let mut stmt = self.conn.prepare(
            "WITH h AS (SELECT seq FROM entry WHERE event_key = ?1 AND kind IN ('hold', 'deny') ORDER BY seq LIMIT 1)
             SELECT receipt FROM entry, h
             WHERE receipt IS NOT NULL AND (entry.seq = h.seq OR entry.hold_seq = h.seq)
             ORDER BY entry.seq",
        )?;
        let rows = stmt.query_map([request.as_str()], |r| r.get::<_, String>(0))?;
        rows.map(|json| parse(&json?)).collect()
    }
}

fn head(hold: Receipt, event: &EventKey) -> Head {
    Head {
        request: hold.request,
        event: event.clone(),
        price_version: hold.price_version,
        item: hold.item,
    }
}

fn record(
    tx: Transaction<'_>,
    issuer: &Issuer,
    entry: &Entry<'_>,
    head: Head,
    outcome: Result<Status, LedgerError>,
) -> Result<Receipt, LedgerError> {
    let recorded_at_ms = (issuer.clock)();
    let seq = match insert(&tx, entry, recorded_at_ms)? {
        Inserted::New(seq) => seq,
        Inserted::Existing(receipt) => return parse(&receipt.ok_or(LedgerError::Invariant)?),
    };
    let status = outcome?;
    let receipt = Receipt {
        contract: ReceiptContract::V1,
        account: issuer.account.clone(),
        request: head.request,
        event: head.event,
        sequence: SafeUint::try_from(seq)?,
        recorded_at_ms: SafeInt::new(recorded_at_ms)?,
        price_version: head.price_version,
        item: head.item,
        status,
        balance: balance(&tx)?,
    };
    let json = serde_json::to_string(&receipt).map_err(|_| LedgerError::Invariant)?;
    tx.execute(
        "UPDATE entry SET receipt = ?1 WHERE seq = ?2",
        params![json, seq],
    )?;
    tx.commit()?;
    Ok(receipt)
}

fn insert(
    tx: &Transaction<'_>,
    entry: &Entry<'_>,
    recorded_at_ms: i64,
) -> Result<Inserted, LedgerError> {
    let d = entry.deltas;
    let inserted = tx.execute(
        "INSERT INTO entry (event_key, fingerprint, kind, hold_seq, monthly_available, monthly_held, wallet_available, wallet_held, recorded_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            entry.event_key,
            entry.fingerprint,
            entry.kind.as_str(),
            entry.hold_seq,
            d.monthly_available,
            d.monthly_held,
            d.wallet_available,
            d.wallet_held,
            recorded_at_ms,
        ],
    );
    match inserted {
        Ok(_) => Ok(Inserted::New(tx.last_insert_rowid())),
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.extended_code.get() == ffi::SQLITE_CONSTRAINT_UNIQUE =>
        {
            match (
                prior(tx, entry.event_key, &entry.fingerprint)?,
                entry.hold_seq,
            ) {
                (Some(receipt), _) => Ok(Inserted::Existing(receipt)),
                (None, Some(hold_seq)) => {
                    let receipt =
                        resolution_of(tx, hold_seq, entry.kind)?.ok_or(LedgerError::Invariant)?;
                    Ok(Inserted::Existing(Some(receipt)))
                }
                (None, None) => Err(LedgerError::Invariant),
            }
        }
        Err(e) => Err(e.into()),
    }
}

/// `None` when the event key is unused. The stored receipt column when this exact event was
/// recorded before (a credit stores none). A conflict when the key names a different event.
fn prior(
    conn: &Connection,
    event_key: &str,
    fingerprint: &str,
) -> Result<Option<Option<String>>, LedgerError> {
    let existing: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT fingerprint, receipt FROM entry WHERE event_key = ?1 ORDER BY seq LIMIT 1",
            [event_key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match existing {
        None => Ok(None),
        Some((stored, receipt)) if stored == fingerprint => Ok(Some(receipt)),
        Some(_) => Err(LedgerError::Conflict),
    }
}

/// The receipt an operation on a hold already returned for this exact event, so a replay
/// answers the same however the hold has moved on since.
fn replay(
    conn: &Connection,
    event: &EventKey,
    fingerprint: &str,
) -> Result<Option<Receipt>, LedgerError> {
    prior(conn, event.as_str(), fingerprint)?
        .map(|receipt| parse(&receipt.ok_or(LedgerError::Invariant)?))
        .transpose()
}

fn resolution_of(
    conn: &Connection,
    hold_seq: i64,
    kind: Kind,
) -> Result<Option<String>, LedgerError> {
    let kinds = match kind {
        Kind::Pending => "kind = 'pending'",
        _ => "kind IN ('settle', 'release')",
    };
    let sql =
        format!("SELECT receipt FROM entry WHERE hold_seq = ?1 AND {kinds} ORDER BY seq LIMIT 1");
    Ok(conn.query_row(&sql, [hold_seq], |r| r.get(0)).optional()?)
}

fn find_hold(conn: &Connection, request: &RequestKey) -> Result<Found, LedgerError> {
    let row: Option<(i64, String)> = conn
        .query_row(
            "SELECT seq, receipt FROM entry WHERE event_key = ?1 AND kind IN ('hold', 'deny') ORDER BY seq LIMIT 1",
            [request.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (seq, json) = row.ok_or(LedgerError::UnknownRequest)?;
    let receipt = parse(&json)?;
    match receipt.status {
        Status::Held { held } => Ok(Found::Held {
            seq,
            split: held,
            receipt,
        }),
        Status::Denied { .. } => Ok(Found::Denied(receipt)),
        _ => Err(LedgerError::Invariant),
    }
}

fn balance(conn: &Connection) -> Result<Balance, LedgerError> {
    let sums = conn.query_row(
        "SELECT COALESCE(SUM(monthly_available), 0), COALESCE(SUM(monthly_held), 0),
                COALESCE(SUM(wallet_available), 0), COALESCE(SUM(wallet_held), 0) FROM entry",
        [],
        |r| Ok([r.get::<_, i64>(0)?, r.get(1)?, r.get(2)?, r.get(3)?]),
    );
    let [monthly, monthly_held, wallet, wallet_held] = match sums {
        Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == ErrorCode::Unknown => {
            return Err(LedgerError::Overflow);
        }
        sums => sums?.map(unsigned),
    };
    let (monthly, wallet) = (monthly?, wallet?);
    Ok(Balance {
        monthly,
        wallet,
        held: monthly_held?.checked_add(wallet_held?)?,
        spendable: monthly.checked_add(wallet)?,
    })
}

fn parse(json: &str) -> Result<Receipt, LedgerError> {
    serde_json::from_str(json).map_err(|_| LedgerError::Invariant)
}

fn fingerprint(payload: serde_json::Value) -> String {
    let digest =
        Sha256::digest(serde_json::to_vec(&payload).expect("a JSON value always serializes"));
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn signed(amount: Amount) -> i64 {
    amount.pico() as i64
}

fn unsigned(sum: i64) -> Result<Amount, LedgerError> {
    u64::try_from(sum)
        .map(|pico| Amount::from_pico(pico).expect("an i64 fits an Amount"))
        .map_err(|_| LedgerError::Invariant)
}
