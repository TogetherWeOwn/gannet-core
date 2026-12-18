//! Decides whether a plan sale may proceed. Every gate fails closed.
#![forbid(unsafe_code)]

pub mod evidence;
pub mod money;
pub mod quantity;
pub mod tier;

/// D5: 20% reserve on every base commitment.
pub const RESERVE_BP: u64 = 2_000;
/// Supply cost may be at most 60% of retail.
pub const MAX_COST_SHARE_BP: u64 = 6_000;
/// Stress: supply prices +10%, retail unchanged.
pub const PRICE_SHOCK_BP: u64 = 1_000;

const BP: u64 = 10_000;
