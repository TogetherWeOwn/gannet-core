//! Cash rules (T11, D7). Recommendations are advisory. Nothing here moves money.
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use crate::MAX_COST_SHARE_BP;
use crate::evidence::Basis;
use crate::money::{Overflow, Usd};

id!(CloseId);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CashPosition {
    pub close: CloseId,
    pub basis: Basis,
    pub available: Usd,
    /// A delayed payout. Never counted as cash.
    pub pending_settlement: Usd,
    pub eligible_supplier_balances: Usd,
    pub open_credit_face: Usd,
    pub near_term_bills: Usd,
    pub refunds_due: Usd,
}

/// Supply cost of honoring `face` of credit at the cost screen, rounded up.
pub fn honor_cost(face: Usd) -> Result<Usd, Overflow> {
    face.scale_bp_ceil(MAX_COST_SHARE_BP)
}

/// How far cash falls short of honoring open credit plus `added_credit`, bills and refunds.
/// Supplier balances can only be spent at suppliers, so they offset the cost of honoring
/// credit once and never pay bills or refunds.
pub fn shortfall(position: &CashPosition, added_credit: Usd) -> Result<Option<Usd>, Overflow> {
    let face = position
        .open_credit_face
        .checked_add(added_credit)
        .ok_or(Overflow)?;
    let honor_from_cash = honor_cost(face)?
        .checked_sub(position.eligible_supplier_balances)
        .unwrap_or(Usd::ZERO);
    let need = honor_from_cash
        .checked_add(position.near_term_bills)
        .and_then(|n| n.checked_add(position.refunds_due))
        .ok_or(Overflow)?;
    Ok(need
        .checked_sub(position.available)
        .filter(|gap| *gap > Usd::ZERO))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FundingRecommendation {
    pub close: CloseId,
    pub amount: Usd,
}

/// The cash rule with no new credit.
pub fn review(position: &CashPosition) -> Result<Option<FundingRecommendation>, Overflow> {
    Ok(
        shortfall(position, Usd::ZERO)?.map(|amount| FundingRecommendation {
            close: position.close.clone(),
            amount,
        }),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recorded {
    New,
    Duplicate,
    /// A different amount for a close already recorded. The first amount stays.
    Conflict,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recommendations {
    by_close: BTreeMap<CloseId, Usd>,
}

impl Recommendations {
    pub fn record(&mut self, recommendation: FundingRecommendation) -> Recorded {
        match self.by_close.entry(recommendation.close) {
            Entry::Vacant(slot) => {
                slot.insert(recommendation.amount);
                Recorded::New
            }
            Entry::Occupied(slot) if *slot.get() == recommendation.amount => Recorded::Duplicate,
            Entry::Occupied(_) => Recorded::Conflict,
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = FundingRecommendation> + '_ {
        self.by_close
            .iter()
            .map(|(close, &amount)| FundingRecommendation {
                close: close.clone(),
                amount,
            })
    }
}
