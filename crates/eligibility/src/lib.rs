//! Decides whether a plan sale may proceed. Every gate fails closed.
#![forbid(unsafe_code)]

macro_rules! id {
    ($name:ident) => {
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub String);

        impl $name {
            pub fn new(id: impl Into<String>) -> Self {
                Self(id.into())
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
pub mod launch;
pub mod money;
pub mod projection;
pub mod quantity;
pub mod reason;
pub mod supply;
pub mod tier;

/// D5: 20% reserve on every base commitment.
pub const RESERVE_BP: u64 = 2_000;
/// Supply cost may be at most 60% of retail.
pub const MAX_COST_SHARE_BP: u64 = 6_000;
/// Stress: supply prices +10%, retail unchanged.
pub const PRICE_SHOCK_BP: u64 = 1_000;

const BP: u64 = 10_000;
