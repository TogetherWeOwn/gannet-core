//! The M1 ledger on Durable Object SQLite: the same `src/schema.sql`, entry rows,
//! fingerprints and receipt v1 JSON as `gannet_core::ledger`, with every integer
//! crossing the JS binding through `crate::exact`. Callers wrap each operation in one
//! `transactionSync`. Two deliberate differences from the native ledger:
//!
//! - A hold may reserve a burst surcharge that only the wallet pays (workbook
//!   "Overage": the base uses monthly credit then wallet, the surcharge uses the wallet).
//! - A new `mark_pending` on a settled or released hold is an error, not the resolution.

use gannet_core::catalog::{Catalog, Item, PriceError, Usage};
use gannet_core::money::{Amount, Overflow};
use gannet_core::receipt::{
    AccountId, Balance, DenyReason, EventKey, PendingReason, Receipt, ReceiptContract,
    ReleaseReason, RequestKey, Split, Status,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use worker::{SqlStorage, SqlStorageValue};

use crate::exact::{self, int};
use crate::limits::{self, Band};

/// The v1 meters only describe usage. Keep fixed wallet fees distinct from
/// the seconds line, including on an otherwise zero-duration settlement.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerFee {
    Start(Amount),
    SnapshotDay(Amount),
}

pub const M1_SCHEMA: &str = include_str!("../../../src/schema.sql");
/// Picks the entries `e` of the request that `h` opened. It names each `Kind` that has a hold,
/// so the partial unique indexes find them. Without the kinds SQLite scans the whole ledger.
pub(crate) const OF_REQUEST: &str = "(e.seq = h.seq
  OR (e.hold_seq = h.seq AND e.kind = 'pending')
  OR (e.hold_seq = h.seq AND e.kind IN ('settle', 'release')))";
/// The most credits that every balance adds up again.
const UNSAVED: i64 = 100;

#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    #[error("the key was already used with a different payload")]
    Conflict,
    #[error("billing requires reconciliation")]
    BillingReconciliation,
    #[error("the entries and the balance are not what their writers left")]
    BooksDiffer,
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
    #[error("the hold is already settled or released")]
    Resolved,
    #[error("invalid request")]
    InvalidRequest,
    #[error("amount overflow")]
    Overflow,
    #[error("a receipt integer would exceed what JavaScript reads exactly")]
    UnsafeInteger,
    #[error("ledger invariant broken")]
    Invariant,
    #[error("the account file belongs to another account")]
    WrongAccount,
    #[error("storage: {0}")]
    Storage(String),
}

impl From<worker::Error> for LedgerError {
    fn from(e: worker::Error) -> LedgerError {
        let text = e.to_string();
        if text.contains("integer overflow") {
            LedgerError::Overflow
        } else {
            LedgerError::Storage(text)
        }
    }
}

impl From<Overflow> for LedgerError {
    fn from(_: Overflow) -> LedgerError {
        LedgerError::Overflow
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Monthly,
    Wallet,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credit {
    pub source: Source,
    pub amount: Amount,
}

/// `max` is the whole reservation. `surcharge` is the part of it only the wallet may pay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hold {
    pub price_version: String,
    pub item: Item,
    pub max: Amount,
    pub surcharge: Amount,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Credit,
    Hold,
    Deny,
    Pending,
    Settle,
    Release,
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

enum Found {
    Held {
        seq: i64,
        split: Split,
        receipt: Receipt,
    },
    Answered(Receipt),
}

#[derive(Deserialize)]
struct SeqRow {
    #[serde(deserialize_with = "exact::de")]
    seq: i64,
}

#[derive(Deserialize)]
struct ExistingRow {
    fingerprint: String,
    receipt: Option<String>,
}

#[derive(Deserialize)]
struct HoldRow {
    #[serde(deserialize_with = "exact::de")]
    seq: i64,
    receipt: String,
}

#[derive(Deserialize)]
struct ReceiptRow {
    receipt: String,
}

#[derive(Deserialize)]
pub struct Later {
    #[serde(deserialize_with = "exact::de")]
    monthly: i64,
    #[serde(deserialize_with = "exact::de")]
    wallet: i64,
    #[serde(deserialize_with = "exact::de")]
    held: i64,
    #[serde(deserialize_with = "exact::de")]
    entries: i64,
    #[serde(deserialize_with = "exact::de")]
    seq: i64,
}

#[derive(Deserialize)]
struct AccountRow {
    account: String,
}

#[derive(Clone)]
pub struct Ledger {
    sql: SqlStorage,
    account: AccountId,
    now_ms: i64,
}

impl Ledger {
    /// Creates the M1 tables on first use and binds the file to one account.
    pub fn open(sql: &SqlStorage, account: &AccountId, now_ms: i64) -> Result<Ledger, LedgerError> {
        let rows: Vec<AccountRow> = sql
            .exec("SELECT account FROM account WHERE id = 1", None)?
            .to_array()?;
        match rows.first() {
            None => {
                sql.exec(
                    "INSERT INTO account (id, account) VALUES (1, ?1)",
                    vec![account.as_str().into()],
                )?;
            }
            Some(row) if row.account != account.as_str() => return Err(LedgerError::WrongAccount),
            Some(_) => {}
        }
        Ok(Ledger {
            sql: sql.clone(),
            account: account.clone(),
            now_ms,
        })
    }

    pub fn credit(&self, event: &EventKey, credit: &Credit) -> Result<Balance, LedgerError> {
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
        self.insert(&entry)?;
        self.balance()
    }

    /// One posting can replace an allowance or reclaim an unused grant. Holds
    /// belong to their original requests and cannot move here. The space in
    /// the key puts these entries outside both public key alphabets.
    pub fn post_billing(
        &self,
        event: &str,
        before: Balance,
        monthly: Amount,
        wallet: Amount,
    ) -> Result<(), LedgerError> {
        let entry = Entry {
            event_key: event,
            fingerprint: fingerprint(json!({
                "op": "billing", "event": event, "before": before,
                "monthly": monthly, "wallet": wallet,
            })),
            kind: Kind::Credit,
            hold_seq: None,
            deltas: Deltas {
                monthly_available: signed(monthly) - signed(before.monthly),
                wallet_available: signed(wallet) - signed(before.wallet),
                ..Deltas::default()
            },
        };
        // A replay never gets this far. A previously posted revision here
        // means the billing state and the ledger no longer agree.
        if matches!(self.insert(&entry)?, Inserted::Existing(_)) {
            return Err(LedgerError::Invariant);
        }
        let after = self.balance()?;
        if (after.monthly, after.wallet, after.held) != (monthly, wallet, before.held) {
            return Err(LedgerError::Invariant);
        }
        Ok(())
    }

    pub fn hold(&self, request: &RequestKey, hold: &Hold) -> Result<Receipt, LedgerError> {
        // An arbitrary model key must never take a future machine resolution ID.
        if ["vm-pending:", "vm-settle:", "vm-release:", "vm-day:"]
            .iter()
            .any(|prefix| request.as_str().starts_with(prefix))
            || names_resolution(request)
        {
            return Err(LedgerError::InvalidRequest);
        }
        if hold.max == Amount::ZERO || hold.surcharge > hold.max {
            return Err(LedgerError::InvalidRequest);
        }
        let catalog =
            Catalog::for_version(&hold.price_version).ok_or(LedgerError::UnknownPriceVersion)?;
        if !catalog.has_item(&hold.item) {
            return Err(LedgerError::UnknownItem);
        }
        let mut payload = json!({
            "op": "hold",
            "price_version": hold.price_version,
            "item": hold.item,
            "max": hold.max,
        });
        if hold.surcharge != Amount::ZERO {
            payload["surcharge"] = json!(hold.surcharge);
        }
        let before = self.balance()?;
        let base = hold
            .max
            .checked_sub(hold.surcharge)
            .ok_or(LedgerError::Invariant)?;
        let monthly = base.min(before.monthly);
        let wallet = hold
            .max
            .checked_sub(monthly)
            .ok_or(LedgerError::Invariant)?;
        let (kind, deltas, status) = if hold.max > before.spendable || wallet > before.wallet {
            let status = Status::Denied {
                reason: DenyReason::InsufficientFunds,
                required: hold.max,
                spendable: before.spendable,
            };
            (Kind::Deny, Deltas::default(), status)
        } else {
            let deltas = Deltas {
                monthly_available: -signed(monthly),
                monthly_held: signed(monthly),
                wallet_available: -signed(wallet),
                wallet_held: signed(wallet),
            };
            let held = Split::new(monthly, wallet)?;
            (Kind::Hold, deltas, Status::Held { held })
        };
        let entry = Entry {
            event_key: request.as_str(),
            fingerprint: fingerprint(payload),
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
        self.record(&entry, head, status)
    }

    /// Charges the banded lines. The surcharge comes from the wallet hold, the base from
    /// the monthly hold first.
    pub fn settle(
        &self,
        request: &RequestKey,
        event: &EventKey,
        usage: &Usage,
        band: Band,
    ) -> Result<Receipt, LedgerError> {
        self.settle_with_fee(request, event, usage, band, None)
    }

    pub fn settle_with_fee(
        &self,
        request: &RequestKey,
        event: &EventKey,
        usage: &Usage,
        band: Band,
        fee: Option<ComputerFee>,
    ) -> Result<Receipt, LedgerError> {
        let mut payload = json!({ "op": "settle", "request": request, "usage": usage });
        if band != Band::Base {
            payload["band"] = json!(band);
        }
        if fee.is_some() {
            payload["computer_fee"] = json!(fee);
        }
        let fingerprint = fingerprint(payload);
        let (hold_seq, held, hold) = match self.find_hold(request, event, &fingerprint)? {
            Found::Answered(receipt) => return Ok(receipt),
            Found::Held {
                seq,
                split,
                receipt,
            } => (seq, split, receipt),
        };
        let catalog = Catalog::for_version(&hold.price_version).ok_or(LedgerError::Invariant)?;
        let (lines, base_total) = limits::price(catalog, &hold.item, usage, band)?;
        let mut total = limits::total(&lines)?;
        if let Some(extra) = fee {
            let (ComputerFee::Start(amount) | ComputerFee::SnapshotDay(amount)) = extra;
            if !matches!(hold.item, Item::Machine { .. }) || band != Band::Base {
                return Err(LedgerError::UsageMismatch);
            }
            total = total.checked_add(amount)?;
        }
        if total > held.total {
            return Err(LedgerError::UsageExceedsHold);
        }
        let surcharge = total
            .checked_sub(base_total)
            .ok_or(LedgerError::Invariant)?;
        let monthly = base_total.min(held.monthly);
        let wallet = total.checked_sub(monthly).ok_or(LedgerError::Invariant)?;
        if wallet > held.wallet || surcharge > wallet {
            return Err(LedgerError::UsageExceedsHold);
        }
        let charged = Split::new(monthly, wallet)?;
        let released = Split::new(
            held.monthly
                .checked_sub(monthly)
                .ok_or(LedgerError::Invariant)?,
            held.wallet
                .checked_sub(wallet)
                .ok_or(LedgerError::Invariant)?,
        )?;
        let entry = Entry {
            event_key: event.as_str(),
            fingerprint,
            kind: Kind::Settle,
            hold_seq: Some(hold_seq),
            deltas: Deltas {
                monthly_available: signed(released.monthly),
                monthly_held: -signed(held.monthly),
                wallet_available: signed(released.wallet),
                wallet_held: -signed(held.wallet),
            },
        };
        let status = Status::Settled {
            lines,
            charged,
            released,
        };
        self.record_fee(&entry, head(hold, event), status, fee)
    }

    pub fn release(
        &self,
        request: &RequestKey,
        event: &EventKey,
        reason: ReleaseReason,
    ) -> Result<Receipt, LedgerError> {
        let payload = json!({ "op": "release", "request": request, "reason": reason });
        let fingerprint = fingerprint(payload);
        let (hold_seq, held, hold) = match self.find_hold(request, event, &fingerprint)? {
            Found::Answered(receipt) => return Ok(receipt),
            Found::Held {
                seq,
                split,
                receipt,
            } => (seq, split, receipt),
        };
        let entry = Entry {
            event_key: event.as_str(),
            fingerprint,
            kind: Kind::Release,
            hold_seq: Some(hold_seq),
            deltas: Deltas {
                monthly_available: signed(held.monthly),
                monthly_held: -signed(held.monthly),
                wallet_available: signed(held.wallet),
                wallet_held: -signed(held.wallet),
            },
        };
        let status = Status::Released {
            reason,
            released: held,
        };
        self.record(&entry, head(hold, event), status)
    }

    pub fn mark_pending(
        &self,
        request: &RequestKey,
        event: &EventKey,
        reason: PendingReason,
    ) -> Result<Receipt, LedgerError> {
        let payload = json!({ "op": "pending", "request": request, "reason": reason });
        let fingerprint = fingerprint(payload);
        let (hold_seq, held, hold) = match self.find_hold(request, event, &fingerprint)? {
            Found::Answered(receipt) => return Ok(receipt),
            Found::Held {
                seq,
                split,
                receipt,
            } => (seq, split, receipt),
        };
        if self.resolution(hold_seq, Kind::Settle)?.is_some() {
            return Err(LedgerError::Resolved);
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
            disputed: held,
        };
        self.record(&entry, head(hold, event), status)
    }

    /// Starts at the newest balance on record, so only the entries after it are left to add,
    /// however long the ledger is. Every receipt holds the balance after its own entry. Credits
    /// have no receipt, so a balance after many of them is saved here. Nothing is served, spent or
    /// saved that the writers did not leave.
    pub fn balance(&self) -> Result<Balance, LedgerError> {
        let (balance, later) = self.recorded()?;
        if !self.left(&balance)? {
            return Err(LedgerError::BooksDiffer);
        }
        if later.entries > UNSAVED {
            let saved = json!({ "sequence": later.seq, "balance": balance });
            // The triggers refuse a row from outside a change, so a plain read saves nothing.
            self.sql.exec(
                "INSERT INTO gateway_meta (k, v) SELECT 'ledger/balance', ?1 FROM tenure WHERE open = 1
                 ON CONFLICT (k) DO UPDATE SET v = excluded.v",
                vec![saved.to_string().into()],
            )?;
        }
        Ok(balance)
    }

    /// Whether the writers of this account left exactly this balance.
    fn left(&self, balance: &Balance) -> Result<bool, LedgerError> {
        let row: SeqRow = self
            .sql
            .exec(
                "SELECT CAST(COUNT(*) AS TEXT) AS seq FROM tenure
                 WHERE monthly = CAST(?1 AS INTEGER) AND wallet = CAST(?2 AS INTEGER)
                   AND monthly_held + wallet_held = CAST(?3 AS INTEGER)",
                [balance.monthly, balance.wallet, balance.held]
                    .map(|sum| int(signed(sum)))
                    .to_vec(),
            )?
            .one()?;
        Ok(row.seq == 1)
    }

    /// The balance that the rows give, whoever wrote them, and the entries after the one on record.
    pub fn recorded(&self) -> Result<(Balance, Later), LedgerError> {
        #[derive(Default, Deserialize)]
        struct Known {
            balance: Balance,
        }
        let last: Vec<HoldRow> = self
            .sql
            .exec(
                "WITH saved AS (SELECT json_extract(v, '$.sequence') AS seq, v FROM gateway_meta WHERE k = 'ledger/balance')
                 SELECT CAST(seq AS TEXT) AS seq, receipt FROM (
                   SELECT * FROM (SELECT seq, receipt FROM entry WHERE receipt IS NOT NULL
                     AND seq > COALESCE((SELECT seq FROM saved), 0) ORDER BY seq DESC LIMIT 1)
                   UNION ALL SELECT seq, v FROM saved
                 ) known ORDER BY known.seq DESC LIMIT 1",
                None,
            )?
            .to_array()?;
        let (seq, Known { balance }) = match last.first() {
            Some(row) => (
                row.seq,
                serde_json::from_str(&row.receipt).map_err(|_| LedgerError::Invariant)?,
            ),
            None => (0, Known::default()),
        };
        let later: Later = self
            .sql
            .exec(
                "SELECT CAST(COALESCE(SUM(monthly_available), 0) AS TEXT) AS monthly,
                        CAST(COALESCE(SUM(wallet_available), 0) AS TEXT) AS wallet,
                        CAST(COALESCE(SUM(monthly_held + wallet_held), 0) AS TEXT) AS held,
                        CAST(COUNT(*) AS TEXT) AS entries,
                        CAST(COALESCE(MAX(seq), 0) AS TEXT) AS seq
                 FROM entry WHERE seq > CAST(?1 AS INTEGER)",
                vec![int(seq)],
            )?
            .one()?;
        let add = |known: Amount, later: i64| {
            let sum = signed(known)
                .checked_add(later)
                .ok_or(LedgerError::Overflow)?;
            unsigned(sum)
        };
        let monthly = add(balance.monthly, later.monthly)?;
        let wallet = add(balance.wallet, later.wallet)?;
        let balance = Balance {
            monthly,
            wallet,
            held: add(balance.held, later.held)?,
            spendable: monthly.checked_add(wallet)?,
        };
        Ok((balance, later))
    }

    /// A balance alone cannot prove that a wallet grant is still unused. A
    /// later top-up may have replaced money consumed by an earlier settlement.
    pub fn last_wallet_debit(&self) -> Result<i64, LedgerError> {
        let row: SeqRow = self
            .sql
            .exec(
                "SELECT CAST(COALESCE(MAX(seq), 0) AS TEXT) AS seq FROM entry
                 WHERE kind = 'settle' AND wallet_held + wallet_available < 0",
                None,
            )?
            .one()?;
        Ok(row.seq)
    }

    pub fn receipts(&self, request: &RequestKey) -> Result<Vec<Receipt>, LedgerError> {
        self.receipts_with(request, parse)
    }

    pub(crate) fn receipts_with<T>(
        &self,
        request: &RequestKey,
        decode: fn(&str) -> Result<T, LedgerError>,
    ) -> Result<Vec<T>, LedgerError> {
        let rows: Vec<ReceiptRow> = self
            .sql
            .exec(
                &format!(
                    "WITH h AS (SELECT seq FROM entry WHERE event_key = ?1 AND kind IN ('hold', 'deny') ORDER BY seq LIMIT 1)
                     SELECT e.receipt FROM entry e, h WHERE e.receipt IS NOT NULL AND {OF_REQUEST} ORDER BY e.seq"
                ),
                vec![request.as_str().into()],
            )?
            .to_array()?;
        rows.iter().map(|r| decode(&r.receipt)).collect()
    }

    /// Raw receipt JSON exactly as stored, for byte comparisons.
    pub fn receipt_json(&self, event: &EventKey) -> Result<Option<String>, LedgerError> {
        let rows: Vec<ExistingRow> = self
            .sql
            .exec(
                "SELECT fingerprint, receipt FROM entry WHERE event_key = ?1",
                vec![event.as_str().into()],
            )?
            .to_array()?;
        Ok(rows.into_iter().next().and_then(|r| r.receipt))
    }

    fn record(
        &self,
        entry: &Entry<'_>,
        head: Head,
        status: Status,
    ) -> Result<Receipt, LedgerError> {
        self.record_fee(entry, head, status, None)
    }

    fn record_fee(
        &self,
        entry: &Entry<'_>,
        head: Head,
        status: Status,
        fee: Option<ComputerFee>,
    ) -> Result<Receipt, LedgerError> {
        let seq = match self.insert(entry)? {
            Inserted::New(seq) => seq,
            Inserted::Existing(receipt) => return parse(&receipt.ok_or(LedgerError::Invariant)?),
        };
        let receipt = Receipt {
            contract: ReceiptContract::V1,
            account: self.account.clone(),
            request: head.request,
            event: head.event,
            sequence: gannet_core::int::SafeUint::try_from(seq)
                .map_err(|_| LedgerError::UnsafeInteger)?,
            recorded_at_ms: gannet_core::int::SafeInt::new(self.now_ms)
                .map_err(|_| LedgerError::UnsafeInteger)?,
            price_version: head.price_version,
            item: head.item,
            status,
            balance: self.balance()?,
        };
        let json = if let Some(fee) = fee {
            let mut value = json!(receipt);
            value["computer_fee"] = json!(fee);
            value.to_string()
        } else {
            serde_json::to_string(&receipt).map_err(|_| LedgerError::Invariant)?
        };
        self.sql.exec(
            "UPDATE entry SET receipt = ?1 WHERE seq = ?2",
            vec![json.into(), int(seq)],
        )?;
        Ok(receipt)
    }

    /// The unique indexes in schema.sql still guard every insert; these reads give the
    /// replay answer without parsing SQLite error text.
    fn insert(&self, entry: &Entry<'_>) -> Result<Inserted, LedgerError> {
        if let Some(receipt) = self.prior(entry.event_key, &entry.fingerprint)? {
            return Ok(Inserted::Existing(receipt));
        }
        if let Some(hold_seq) = entry.hold_seq
            && let Some(receipt) = self.resolution(hold_seq, entry.kind)?
        {
            return Ok(Inserted::Existing(Some(receipt)));
        }
        // Every new reservation, including runtime, respects the same renewal
        // and refund cutoff. Existing holds must still replay or resolve.
        if matches!(entry.kind, Kind::Hold | Kind::Deny) {
            crate::billing::check_spend(&self.sql, self.now_ms)?;
        }
        let d = entry.deltas;
        let row: SeqRow = self
            .sql
            .exec(
                "INSERT INTO entry (event_key, fingerprint, kind, hold_seq, monthly_available, monthly_held, wallet_available, wallet_held, recorded_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 RETURNING CAST(seq AS TEXT) AS seq",
                vec![
                    entry.event_key.into(),
                    entry.fingerprint.as_str().into(),
                    entry.kind.as_str().into(),
                    entry.hold_seq.map_or(SqlStorageValue::Null, int),
                    int(d.monthly_available),
                    int(d.monthly_held),
                    int(d.wallet_available),
                    int(d.wallet_held),
                    int(self.now_ms),
                ],
            )?
            .one()?;
        Ok(Inserted::New(row.seq))
    }

    /// What an event key already recorded. The same key with another payload is a conflict.
    fn prior(
        &self,
        event_key: &str,
        fingerprint: &str,
    ) -> Result<Option<Option<String>>, LedgerError> {
        let existing: Vec<ExistingRow> = self
            .sql
            .exec(
                "SELECT fingerprint, receipt FROM entry WHERE event_key = ?1 ORDER BY seq LIMIT 1",
                vec![event_key.into()],
            )?
            .to_array()?;
        match existing.into_iter().next() {
            None => Ok(None),
            Some(row) if row.fingerprint == fingerprint => Ok(Some(row.receipt)),
            Some(_) => Err(LedgerError::Conflict),
        }
    }

    fn resolution(&self, hold_seq: i64, kind: Kind) -> Result<Option<String>, LedgerError> {
        let kinds = match kind {
            Kind::Pending => "kind = 'pending'",
            _ => "kind IN ('settle', 'release')",
        };
        let rows: Vec<ReceiptRow> = self
            .sql
            .exec(
                &format!(
                    "SELECT receipt FROM entry WHERE hold_seq = ?1 AND {kinds} ORDER BY seq LIMIT 1"
                ),
                vec![int(hold_seq)],
            )?
            .to_array()?;
        Ok(rows.into_iter().next().map(|r| r.receipt))
    }

    /// The hold that a new `event` acts on. This is the only way to read a hold, and it answers a
    /// used event key first, so no operation can judge a repeat by what the hold has become since.
    fn find_hold(
        &self,
        request: &RequestKey,
        event: &EventKey,
        fingerprint: &str,
    ) -> Result<Found, LedgerError> {
        if let Some(receipt) = self.prior(event.as_str(), fingerprint)? {
            return Ok(Found::Answered(parse(
                &receipt.ok_or(LedgerError::Invariant)?,
            )?));
        }
        let rows: Vec<HoldRow> = self
            .sql
            .exec(
                "SELECT CAST(seq AS TEXT) AS seq, receipt FROM entry WHERE event_key = ?1 AND kind IN ('hold', 'deny') ORDER BY seq LIMIT 1",
                vec![request.as_str().into()],
            )?
            .to_array()?;
        let row = rows.into_iter().next().ok_or(LedgerError::UnknownRequest)?;
        let receipt = parse(&row.receipt)?;
        match receipt.status {
            Status::Held { held } => Ok(Found::Held {
                seq: row.seq,
                split: held,
                receipt,
            }),
            Status::Denied { .. } => Ok(Found::Answered(receipt)),
            _ => Err(LedgerError::Invariant),
        }
    }
}

enum Inserted {
    New(i64),
    Existing(Option<String>),
}

/// Whether `request` is a key that `account::event` makes for an entry of another request. Then
/// that request could never go pending, settle or be released.
fn names_resolution(request: &RequestKey) -> bool {
    ["pending:", "settle:", "release:", "reconcile:"]
        .iter()
        .filter_map(|kind| request.as_str().strip_prefix(kind))
        .any(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn head(hold: Receipt, event: &EventKey) -> Head {
    Head {
        request: hold.request,
        event: event.clone(),
        price_version: hold.price_version,
        item: hold.item,
    }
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
