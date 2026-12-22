//! Private synthetic web calls. The signed identity selects one active member.
//! The account object checks that grant and performs the action in one transaction.

use gannet_core::access::{AccessError, AccountKind, KeyId, Role, Scope, UserId};
use gannet_core::catalog::{Item, Meter, Per};
use gannet_core::int::SafeUint;
use gannet_core::money::Amount;
use gannet_core::receipt::{AccountId, Receipt, RequestKey, Status};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::json;
use worker::{Response, SqlStorage};

use crate::access::{self, Member};
use crate::account::{Fail, event, json as reply};
use crate::exact;
use crate::ledger::{Ledger, LedgerError, OF_REQUEST};
use crate::limits;

pub const OPS: &[&str] = &[
    "/web/dashboard",
    "/web/receipts",
    "/web/keys/issue",
    "/web/keys/rotate",
    "/web/keys/revoke",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    by: UserId,
    generation: String,
    request: Option<RequestKey>,
    key: Option<String>,
}

pub fn handle(
    sql: &SqlStorage,
    ledger: &Ledger,
    now: i64,
    account: &AccountId,
    op: &str,
    input: Input,
) -> Result<Response, Fail> {
    let Input {
        by,
        generation,
        request,
        key,
    } = input;
    let member = access::web_member(sql, &by, &generation)?;
    let issued = match (op, request, key) {
        ("web/dashboard", request, None) => {
            return dashboard(
                sql,
                ledger,
                now,
                account,
                &member,
                &generation,
                request.as_ref(),
            );
        }
        ("web/receipts", Some(request), None) => {
            return receipts(sql, ledger, account, &member, &request);
        }
        ("web/keys/issue", None, None) => access::issue_key(sql, now, account, &by, Scope::Models)?,
        ("web/keys/rotate" | "web/keys/revoke", None, Some(id)) => {
            let key = KeyId::parse(&id).map_err(|_| AccessError::NotFound)?;
            if !model_keys(sql, &by, &generation)?.contains(&id) {
                return Err(AccessError::NotFound.into());
            }
            if op == "web/keys/revoke" {
                access::revoke_key(sql, now, &by, &key)?;
                return Ok(reply(200, &json!({}))?);
            }
            access::rotate_key(sql, now, account, &by, &key)?
        }
        _ => return Err(Fail::Http(400, "invalid_request")),
    };
    Ok(reply(
        200,
        &json!({
            "id": issued.id, "scope": issued.scope, "token": issued.token.expose()
        }),
    )?)
}

fn model_keys(sql: &SqlStorage, by: &UserId, generation: &str) -> Result<Vec<String>, Fail> {
    #[derive(Deserialize)]
    struct Key {
        id: String,
    }
    let keys: Vec<Key> = sql
        .exec(
            "SELECT id FROM key WHERE user = ?1 AND generation = ?2 AND scope = 'models'
          AND revoked_seq IS NULL ORDER BY issued_seq DESC",
            vec![by.as_str().into(), generation.into()],
        )?
        .to_array()?;
    Ok(keys.into_iter().map(|k| k.id).collect())
}

/// A denied request has a ledger entry and a spend row, but no supplier request.
pub fn receipts(
    sql: &SqlStorage,
    ledger: &Ledger,
    account: &AccountId,
    reader: &Member,
    request: &RequestKey,
) -> Result<Response, Fail> {
    if !access::may_read(sql, reader, request)? {
        return Err(LedgerError::UnknownRequest.into());
    }
    let history = ledger.receipts_with(request, decode_receipt)?;
    if history.is_empty() {
        return Err(LedgerError::UnknownRequest.into());
    }
    if history
        .iter()
        .any(|r| &r.receipt.account != account || &r.receipt.request != request)
    {
        return Err(LedgerError::Invariant.into());
    }
    Ok(reply(200, &history)?)
}

#[derive(Debug, Deserialize, Serialize)]
struct WebReceipt {
    #[serde(flatten)]
    receipt: Receipt,
    #[serde(
        default,
        deserialize_with = "present_fee",
        skip_serializing_if = "Option::is_none"
    )]
    computer_fee: Option<ComputerFee>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ComputerFee {
    Start(Amount),
    SnapshotDay(Amount),
}

// Only an absent key means no fee. A stored null is invalid.
fn present_fee<'de, D: Deserializer<'de>>(d: D) -> Result<Option<ComputerFee>, D::Error> {
    ComputerFee::deserialize(d).map(Some)
}

fn decode_receipt(json: &str) -> Result<WebReceipt, LedgerError> {
    let row: WebReceipt = serde_json::from_str(json).map_err(|_| LedgerError::Invariant)?;
    let receipt = &row.receipt;
    let Status::Settled {
        lines,
        charged,
        released,
    } = &receipt.status
    else {
        return row
            .computer_fee
            .is_none()
            .then_some(row)
            .ok_or(LedgerError::Invariant);
    };

    let fee = match row.computer_fee {
        None => Amount::ZERO,
        Some(fee) => {
            let (kind, amount) = match fee {
                ComputerFee::Start(amount) => ("vm-settle", amount),
                ComputerFee::SnapshotDay(amount) if lines.is_empty() => ("vm-day", amount),
                _ => return Err(LedgerError::Invariant),
            };
            if !matches!(receipt.item, Item::Machine { .. })
                || receipt.event != event(kind, &receipt.request)
                || lines
                    .iter()
                    .any(|line| line.meter != Meter::MachineSeconds || line.per != Per::Hour)
                || amount == Amount::ZERO
                || amount > charged.wallet
            {
                return Err(LedgerError::Invariant);
            }
            amount
        }
    };
    if charged.monthly.checked_add(charged.wallet) != Ok(charged.total)
        || released.monthly.checked_add(released.wallet) != Ok(released.total)
        || limits::total(lines).and_then(|sum| sum.checked_add(fee)) != Ok(charged.total)
    {
        return Err(LedgerError::Invariant);
    }
    Ok(row)
}

#[derive(Serialize)]
struct Event {
    sequence: SafeUint,
    event: String,
}

#[derive(Serialize)]
struct History {
    request: String,
    events: Vec<Event>,
}

/// Idempotent. The first dashboard of an existing account reads its history once.
fn prepare(sql: &SqlStorage) -> Result<(), Fail> {
    let ready: Vec<serde_json::Value> = sql
        .exec(
            "SELECT 1 AS one FROM pragma_table_info('web_history') LIMIT 1",
            None,
        )?
        .to_array()?;
    if ready.is_empty() {
        sql.exec(include_str!("web.sql"), None)?;
    }
    Ok(())
}

// Build the manifest from entry identities independently of the stored receipt
// JSON. Apply M4 visibility before the limit, and include the whole history.
fn manifest(
    sql: &SqlStorage,
    reader: &Member,
    request: Option<&RequestKey>,
) -> Result<Vec<History>, Fail> {
    #[derive(Deserialize)]
    struct Row {
        request: String,
        #[serde(deserialize_with = "exact::de")]
        sequence: i64,
        event: String,
    }
    let (mut only, mut values) = (String::new(), vec![]);
    if reader.role != Role::Owner {
        only += " AND user = ?";
        values.push(reader.user.as_str().into());
    }
    if let Some(request) = request {
        only += " AND opening = (SELECT seq FROM entry WHERE event_key = ? AND kind IN ('hold', 'deny'))";
        values.push(request.as_str().into());
    }
    let rows: Vec<Row> = sql
        .exec(
            &format!(
                "WITH visible AS (
                   SELECT opening, latest FROM web_history WHERE TRUE{only} ORDER BY latest DESC LIMIT 20
                 )
                 SELECT h.event_key AS request, CAST(e.seq AS TEXT) AS sequence, e.event_key AS event
                 FROM visible JOIN entry h ON h.seq = opening JOIN entry e ON {OF_REQUEST}
                 ORDER BY latest DESC, e.seq"
            ),
            values,
        )?
        .to_array()?;
    let mut histories: Vec<History> = vec![];
    for row in rows {
        let event = Event {
            sequence: SafeUint::try_from(row.sequence).map_err(|_| LedgerError::UnsafeInteger)?,
            event: row.event,
        };
        match histories.last_mut() {
            Some(h) if h.request == row.request => h.events.push(event),
            _ => histories.push(History {
                request: row.request,
                events: vec![event],
            }),
        }
    }
    Ok(histories)
}

fn dashboard(
    sql: &SqlStorage,
    ledger: &Ledger,
    now: i64,
    account: &AccountId,
    reader: &Member,
    generation: &str,
    request: Option<&RequestKey>,
) -> Result<Response, Fail> {
    #[derive(Deserialize)]
    struct Profile {
        name: String,
        kind: AccountKind,
    }
    prepare(sql)?;
    let profile: Profile = sql
        .exec("SELECT name, kind FROM access_account", None)?
        .one()?;
    Ok(reply(
        200,
        &json!({
            "account": account, "name": profile.name, "kind": profile.kind,
            "user": reader.user, "role": reader.role,
            "balance": crate::billing::shown(sql, ledger, now, reader.role)?,
            "keys": model_keys(sql, &reader.user, generation)?,
            "requests": manifest(sql, reader, request)?,
        }),
    )?)
}

#[cfg(test)]
mod tests;
