//! Member, key and spend policy. The rusqlite store (`Account`) needs the `native`
//! feature; the types, key parsing and spend reduction also build for Workers.

#[cfg(feature = "native")]
mod account;
mod key;
pub mod policy;
mod spend;

use std::fmt;

#[cfg(feature = "native")]
use rusqlite::types::{Assign, FromSql, FromSqlError, FromSqlResult, ToSql, ValueRef};
use serde::{Deserialize, Serialize};

#[cfg(feature = "native")]
pub use account::{Account, Accounts};
pub use key::{ApiKey, IssuedKey, KeyId, Token, issue};
pub use policy::Refusal;
pub use spend::{Exposure, Unreducible, exposure, period};

use crate::catalog::Item;
#[cfg(feature = "native")]
use crate::ledger::{LedgerError, OpenError};
use crate::money::Amount;
#[cfg(feature = "native")]
use crate::money::Overflow;
use crate::receipt::AccountId;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid {0}")]
pub struct Invalid(&'static str);

/// A user asserted by the trusted web server. Same rule as `AccountId`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct UserId(String);

impl UserId {
    pub fn parse(value: impl Into<String>) -> Result<UserId, Invalid> {
        let value = value.into();
        match AccountId::parse(value.as_str()) {
            Ok(_) => Ok(UserId(value)),
            Err(_) => Err(Invalid("user id")),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for UserId {
    type Error = Invalid;
    fn try_from(value: String) -> Result<UserId, Invalid> {
        UserId::parse(value)
    }
}

impl From<UserId> for String {
    fn from(user: UserId) -> String {
        user.0
    }
}

impl fmt::Display for UserId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(feature = "native")]
impl FromSql for UserId {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<UserId> {
        UserId::parse(value.as_str()?).map_err(FromSqlError::other)
    }
}

/// 1 to 100 characters, not blank, no control characters. Never unique, never used for lookup.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DisplayName(String);

impl DisplayName {
    pub fn parse(value: impl Into<String>) -> Result<DisplayName, Invalid> {
        let value = value.into();
        let valid = (1..=100).contains(&value.chars().count())
            && !value.trim().is_empty()
            && !value.chars().any(char::is_control);
        if valid {
            Ok(DisplayName(value))
        } else {
            Err(Invalid("display name"))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

macro_rules! text_enum {
    ($(#[$meta:meta])* $vis:vis enum $name:ident { $($variant:ident = $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        $vis enum $name {
            $($variant),+
        }

        #[cfg(feature = "native")]
        impl ToSql for $name {
            fn to_sql(&self, a: Assign) -> rusqlite::Result<()> {
                let text = match self {
                    $($name::$variant => $text),+
                };
                text.to_sql(a)
            }
        }

        #[cfg(feature = "native")]
        impl FromSql for $name {
            fn column_result(value: ValueRef<'_>) -> FromSqlResult<$name> {
                match value.as_str()? {
                    $($text => Ok($name::$variant),)+
                    _ => Err(FromSqlError::InvalidType),
                }
            }
        }
    };
}

text_enum! {
    /// A personal account has exactly one member, its owner.
    pub enum AccountKind { Personal = "personal", Team = "team" }
}

text_enum! {
    pub enum Role { Owner = "owner", Member = "member" }
}

text_enum! {
    /// Which item kinds a key may hold for.
    pub enum Scope { All = "all", Models = "models", Machines = "machines" }
}

#[cfg(feature = "native")]
text_enum! {
    enum SpendState { Reserved = "reserved", Open = "open", Closed = "closed" }
}

impl Scope {
    pub fn allows(self, item: &Item) -> bool {
        matches!(
            (self, item),
            (Scope::All, _)
                | (Scope::Models, Item::Model { .. })
                | (Scope::Machines, Item::Machine { .. })
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Actor<'a> {
    User(&'a UserId),
    Key(&'a ApiKey),
}

#[derive(Debug, thiserror::Error)]
pub enum AccessError {
    /// Every key failure, alike, so the answer discloses nothing.
    #[error("unauthenticated")]
    Unauthenticated,
    /// No such account, or the user is not an active member of it.
    #[error("not found")]
    NotFound,
    #[error("forbidden")]
    Forbidden,
    #[error("the member's monthly cap is reached")]
    MemberCapReached {
        cap: Amount,
        spent: Amount,
        required: Amount,
    },
    /// Carries no amounts: a member must not learn the team's spend.
    #[error("the account's monthly cap is reached")]
    AccountCapReached,
    #[error("the account must keep an active owner")]
    LastOwner,
    #[error("the key was already used with different parameters")]
    Conflict,
    #[error("another writer holds this account")]
    Busy,
    #[error("the file belongs to another account")]
    WrongAccount,
    #[error("the file was written by a newer schema")]
    SchemaTooNew,
    #[cfg(feature = "native")]
    #[error("the paired v2 writer cannot preserve these owner controls or confirmed ends")]
    UnsafeDowngrade,
    /// The ledger lacks requests the access file recorded, or holds more than it accounts for: one file was
    /// restored without the other. Nothing was admitted or changed; restore both from one restore point.
    #[error("the ledger and the access file disagree")]
    Unreconciled,
    #[error(transparent)]
    Refused(#[from] Refusal),
    #[cfg(feature = "native")]
    #[error(transparent)]
    Ledger(#[from] LedgerError),
    #[cfg(feature = "native")]
    #[error(transparent)]
    Storage(#[from] rusqlite::Error),
}

#[cfg(feature = "native")]
impl From<OpenError> for AccessError {
    fn from(e: OpenError) -> AccessError {
        match e {
            OpenError::WriterBusy => AccessError::Busy,
            OpenError::WrongAccount => AccessError::WrongAccount,
            OpenError::SchemaTooNew => AccessError::SchemaTooNew,
            OpenError::Storage(e) => AccessError::Storage(e),
        }
    }
}

#[cfg(feature = "native")]
impl From<Overflow> for AccessError {
    fn from(e: Overflow) -> AccessError {
        AccessError::Ledger(e.into())
    }
}

/// The owner's billing view of the current UTC month ("YYYY-MM").
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SpendReport {
    pub period: String,
    pub account_cap: Option<Amount>,
    /// Every request in the period, including system-owned ones the ledger held without the access file.
    pub account_spent: Amount,
    /// Every active member, and every removed member who spent in the period.
    pub members: Vec<MemberSpend>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MemberSpend {
    pub user: UserId,
    pub role: Role,
    pub active: bool,
    pub cap: Option<Amount>,
    pub spent: Amount,
    /// Concurrent job limit; `None`: only plan limits apply.
    pub jobs: Option<u32>,
    /// Requests not yet settled, released or confirmed ended. Billing pending does not end a job.
    pub running: u32,
    pub may_burst: bool,
}
