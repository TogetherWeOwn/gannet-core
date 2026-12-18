use std::borrow::Cow;
use std::fmt;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};

use crate::catalog::{Item, Line};
use crate::int::{SafeInt, SafeUint};
use crate::money::{Amount, Overflow};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid {kind} {value:?}")]
pub struct InvalidId {
    kind: &'static str,
    value: String,
}

macro_rules! branded_id {
    ($name:ident, $pattern:literal, $valid:expr) => {
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn parse(value: impl Into<String>) -> Result<$name, InvalidId> {
                let value = value.into();
                let valid: fn(&str) -> bool = $valid;
                if valid(&value) {
                    Ok($name(value))
                } else {
                    Err(InvalidId { kind: stringify!($name), value })
                }
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = InvalidId;
            fn try_from(value: String) -> Result<$name, InvalidId> {
                $name::parse(value)
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> String {
                id.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl JsonSchema for $name {
            fn schema_name() -> Cow<'static, str> {
                stringify!($name).into()
            }

            fn json_schema(_: &mut SchemaGenerator) -> Schema {
                json_schema!({ "type": "string", "pattern": $pattern })
            }
        }
    };
}

branded_id!(AccountId, "^[a-z0-9_-]{1,64}$", |s| {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
});
branded_id!(RequestKey, "^[!-~]{1,128}$", printable_key);
branded_id!(ErrorCode, "^[a-z][a-z0-9_]{0,63}$", |s| {
    s.len() <= 64
        && s.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
});
branded_id!(EventKey, "^[!-~]{1,128}$", printable_key);

impl From<&RequestKey> for EventKey {
    fn from(request: &RequestKey) -> EventKey {
        EventKey(request.0.clone())
    }
}

fn printable_key(s: &str) -> bool {
    (1..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum ReceiptContract {
    #[serde(rename = "gannet.receipt.v1")]
    V1,
}

/// One receipt per ledger event. Amounts are USD strings with 12 decimals, floored per line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Receipt {
    pub contract: ReceiptContract,
    pub account: AccountId,
    pub request: RequestKey,
    pub event: EventKey,
    pub sequence: SafeUint,
    pub recorded_at_ms: SafeInt,
    pub price_version: String,
    pub item: Item,
    #[serde(flatten)]
    pub status: Status,
    pub balance: Balance,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Status {
    Held {
        held: Split,
    },
    Pending {
        reason: PendingReason,
        disputed: Split,
    },
    Settled {
        lines: Vec<Line>,
        charged: Split,
        released: Split,
    },
    Released {
        reason: ReleaseReason,
        released: Split,
    },
    Denied {
        reason: DenyReason,
        required: Amount,
        spendable: Amount,
    },
    Corrected {
        reason: CorrectionReason,
        corrects: Corrects,
        refunded: Split,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PendingReason {
    UsageUnknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseReason {
    NotDispatched,
    ReconciledNoCharge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DenyReason {
    InsufficientFunds,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CorrectionReason {
    BillingError,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Corrects {
    pub event: EventKey,
    pub sequence: SafeUint,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Split {
    pub monthly: Amount,
    pub wallet: Amount,
    pub total: Amount,
}

impl Split {
    pub fn new(monthly: Amount, wallet: Amount) -> Result<Split, Overflow> {
        Ok(Split {
            monthly,
            wallet,
            total: monthly.checked_add(wallet)?,
        })
    }
}

/// Balance after the event. `held` is every outstanding hold; `spendable` = `monthly` + `wallet`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Balance {
    pub monthly: Amount,
    pub wallet: Amount,
    pub held: Amount,
    pub spendable: Amount,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_parsed_at_the_boundary() {
        assert!(AccountId::parse("acct_fixture-1").is_ok());
        for bad in ["", "Acct", "a/b", "../x", "a.b", &"a".repeat(65)] {
            assert!(AccountId::parse(bad).is_err(), "{bad}");
        }
        assert!(RequestKey::parse("req:01/ä").is_err());
        assert!(RequestKey::parse("req 1").is_err());
        assert!(EventKey::parse("evt:01/~").is_ok());
        assert!(EventKey::parse("x".repeat(129)).is_err());
        assert!(serde_json::from_str::<AccountId>("\"UPPER\"").is_err());
    }
}
