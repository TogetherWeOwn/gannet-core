//! Stress margin (M13): negative results block a launch.
use std::collections::BTreeMap;

use crate::cash::honor_cost;
use crate::evidence::Basis;
use crate::money::{Overflow, Usd};
use crate::tier::{Contract, Tier};
use crate::{BP, PRICE_SHOCK_BP};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Projection {
    pub basis: Basis,
    pub mix: Vec<Contract>,
    pub other_variable_cost: Usd,
    pub fixed_cost: Usd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Margin {
    pub revenue: Usd,
    pub supply: Usd,
    pub stressed_supply: Usd,
    /// Signed picodollars.
    pub stressed_net: i128,
}

impl Margin {
    /// `None` only when the stressed net is strictly positive.
    pub fn deficit(&self) -> Result<Option<Usd>, Overflow> {
        if self.stressed_net > 0 {
            return Ok(None);
        }
        let deficit = u64::try_from(-self.stressed_net).map_err(|_| Overflow)?;
        Ok(Some(Usd::from_pico(deficit)?))
    }
}

impl Projection {
    /// Tiers where `book` holds more seats than this projection, as `(tier, booked, projected)`.
    /// The margin speaks only for a book the projection covers.
    pub fn uncovered<'a>(
        &self,
        book: impl IntoIterator<Item = &'a Contract>,
    ) -> Vec<(Tier, u64, u64)> {
        let projected = seats_by_tier(&self.mix);
        seats_by_tier(book)
            .into_iter()
            .filter_map(|(tier, booked)| {
                let projected = projected.get(&tier).copied().unwrap_or(0);
                (booked > projected).then_some((tier, booked, projected))
            })
            .collect()
    }

    pub fn margin(&self) -> Result<Margin, Overflow> {
        let mut revenue = Usd::ZERO;
        let mut credit = Usd::ZERO;
        for contract in &self.mix {
            revenue = revenue.checked_add(contract.price()?).ok_or(Overflow)?;
            credit = credit.checked_add(contract.credit()?).ok_or(Overflow)?;
        }
        let supply = honor_cost(credit)?;
        let stressed_supply = supply.scale_bp_ceil(BP + PRICE_SHOCK_BP)?;
        let stressed_net = i128::from(revenue.pico())
            - i128::from(stressed_supply.pico())
            - i128::from(self.other_variable_cost.pico())
            - i128::from(self.fixed_cost.pico());
        Ok(Margin {
            revenue,
            supply,
            stressed_supply,
            stressed_net,
        })
    }
}

fn seats_by_tier<'a>(contracts: impl IntoIterator<Item = &'a Contract>) -> BTreeMap<Tier, u64> {
    let mut seats = BTreeMap::new();
    for contract in contracts {
        *seats.entry(contract.tier).or_default() += u64::from(contract.seats.get());
    }
    seats
}
