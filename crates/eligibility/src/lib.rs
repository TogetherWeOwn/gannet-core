//! Decides whether a plan sale may proceed. Every gate fails closed.
#![forbid(unsafe_code)]

macro_rules! id {
    ($name:ident) => {
        /// A canonical identifier. See [`crate::InvalidId`].
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            pub fn parse(text: impl AsRef<str>) -> Result<Self, $crate::InvalidId> {
                let text = text.as_ref();
                $crate::canonical(text).map(|()| Self(text.to_owned()))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

#[cfg(test)]
extern crate self as gannet_eligibility;
#[cfg(test)]
mod tests;

pub mod book;
pub mod cash;
pub mod evidence;
mod failover;
pub mod launch;
pub mod money;
pub mod projection;
pub mod quantity;
pub mod reason;
pub mod record;
pub mod supply;
pub mod tier;

/// D5: 20% reserve on every base commitment.
pub const RESERVE_BP: u64 = 2_000;
/// Supply cost may be at most 60% of retail.
pub const MAX_COST_SHARE_BP: u64 = 6_000;
/// Stress: supply prices +10%, retail unchanged.
pub const PRICE_SHOCK_BP: u64 = 1_000;

const BP: u64 = 10_000;

/// Text that cannot name a supplier, failure group, record or decision. Callers map it to
/// unknown, which holds the sale, so a variant of one name never counts as a second identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidId {
    pub text: String,
}

impl std::fmt::Display for InvalidId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "not a canonical id: {:?}", self.text)
    }
}

impl std::error::Error for InvalidId {}

const PLACEHOLDER_WORDS: [&str; 14] = [
    "tbd",
    "tba",
    "tbc",
    "todo",
    "fixme",
    "changeme",
    "placeholder",
    "unknown",
    "unverified",
    "pending",
    "none",
    "null",
    "nil",
    "xxx",
];
const PLACEHOLDER_IDS: [&str; 4] = ["na", "n-a", "not-verified", "to-be-determined"];

/// Lowercase ASCII letters and digits in words joined by single hyphens, with no placeholder.
fn canonical(text: &str) -> Result<(), InvalidId> {
    let word = |w: &str| {
        !w.is_empty()
            && w.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            && !PLACEHOLDER_WORDS.contains(&w)
    };
    if text.split('-').all(word) && !PLACEHOLDER_IDS.contains(&text) {
        Ok(())
    } else {
        Err(InvalidId {
            text: text.to_owned(),
        })
    }
}
