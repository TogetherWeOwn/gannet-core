use serde::{Deserialize, Serialize};

use super::{Amount, Billing, CENT, Context, Error, Next, TERM_MS, TierId, wallet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Purchase {
    Subscribe { tier: TierId, seats: u64 },
    AddSeats { seats: u64 },
    RemoveSeats { seats: u64 },
    Upgrade { tier: TierId },
    Topup { amount: Amount },
    // Only the signed boundary and reload handlers can create these.
    Renew { tier: TierId },
    Reload { amount: Amount },
}

impl Purchase {
    pub(super) fn wallet(self) -> bool {
        matches!(self, Self::Topup { .. } | Self::Reload { .. })
    }

    pub(super) fn kind(self) -> &'static str {
        match self {
            Self::Subscribe { .. } => "subscribe",
            Self::AddSeats { .. } => "add_seats",
            Self::RemoveSeats { .. } => "remove_seats",
            Self::Upgrade { .. } => "upgrade",
            Self::Topup { .. } => "topup",
            Self::Renew { .. } => "renew",
            Self::Reload { .. } => "reload",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quote {
    pub bill: Amount,
    pub offset: Amount,
    pub due: Amount,
    pub grant: Amount,
    pub reclaim: Amount,
}

// Round seat charges up and credits down to cents. Reclaim at least as
// much service as the corresponding invoice offset. Products fit in u128.
fn portion(amount: Amount, n: u64, d: u64, up: bool) -> Result<Amount, Error> {
    if n > d || d == 0 {
        return Err(Error::Invalid);
    }
    let numerator = u128::from(amount.pico()) * u128::from(n);
    let denominator = u128::from(d) * u128::from(CENT);
    let value = if up {
        numerator.div_ceil(denominator)
    } else {
        numerator / denominator
    };
    Ok(Amount::from_pico(
        u64::try_from(value * u128::from(CENT)).map_err(|_| Error::Overflow)?,
    )?)
}

impl Quote {
    pub(super) fn plan(
        tier: TierId,
        seats: u64,
        offset: Amount,
        reclaim: Amount,
    ) -> Result<Self, Error> {
        if seats == 0 {
            return Err(Error::Invalid);
        }
        let bill = tier.seat_price().checked_mul(seats)?;
        let offset = offset.min(bill);
        Ok(Self {
            bill,
            offset,
            due: bill.checked_sub(offset).ok_or(Error::Overflow)?,
            grant: tier.monthly_credit().checked_mul(seats)?,
            reclaim,
        })
    }

    pub(super) fn wallet(amount: Amount) -> Result<Self, Error> {
        Ok(Self {
            bill: amount,
            due: amount,
            grant: wallet::grant(amount)?,
            ..Self::default()
        })
    }
}

impl Billing {
    pub(super) fn quote(&self, ctx: &Context, purchase: Purchase) -> Result<Quote, Error> {
        if self.review() {
            return Err(Error::Review);
        }
        if let Purchase::Topup { amount } = purchase {
            return Quote::wallet(amount);
        }
        if self.plan_pending() {
            return Err(Error::Pending);
        }
        if ctx.balance.held != Amount::ZERO {
            return Err(Error::ResolveHolds);
        }
        if let Purchase::Subscribe { tier, seats } = purchase {
            if self.subscription.is_some() || seats == 0 || ctx.balance.monthly != Amount::ZERO {
                return Err(Error::Invalid);
            }
            return Quote::plan(
                tier,
                seats.max(ctx.members),
                self.invoice_credit,
                Amount::ZERO,
            );
        }
        let sub = self.subscription.ok_or(Error::Invalid)?;
        if !matches!(sub.next, Next::Renew) || ctx.now_ms >= sub.end {
            return Err(Error::Invalid);
        }
        let remaining = sub.end.checked_sub(ctx.now_ms).ok_or(Error::Invalid)? as u64;
        let time = |amount, up| portion(amount, remaining, TERM_MS as u64, up);
        let monthly = ctx.balance.monthly;
        match purchase {
            Purchase::AddSeats { seats } if seats > 0 => {
                let total = sub.seats.checked_add(seats).ok_or(Error::Overflow)?;
                sub.tier.monthly_credit().checked_mul(total)?;
                let due = time(sub.tier.seat_price().checked_mul(seats)?, true)?;
                let grant = time(sub.tier.monthly_credit().checked_mul(seats)?, false)?;
                if grant == Amount::ZERO {
                    return Err(Error::Invalid);
                }
                Ok(Quote {
                    bill: due,
                    due,
                    grant,
                    ..Quote::default()
                })
            }
            Purchase::RemoveSeats { seats } if seats > 0 => {
                if sub.seats.saturating_sub(seats) < ctx.members.max(1) {
                    return Err(Error::Membership);
                }
                let reclaim = time(sub.tier.monthly_credit().checked_mul(seats)?, true)?;
                if reclaim > monthly {
                    return Err(Error::Review);
                }
                let offset = time(sub.tier.seat_price().checked_mul(seats)?, false)?;
                Ok(Quote {
                    offset,
                    reclaim,
                    ..Quote::default()
                })
            }
            Purchase::Upgrade { tier } if tier > sub.tier => {
                let price = sub.tier.seat_price().checked_mul(sub.seats)?;
                let full = sub.tier.monthly_credit().checked_mul(sub.seats)?;
                let unused = portion(price, monthly.min(full).pico(), full.pico(), false)?;
                Quote::plan(tier, sub.seats, time(price, false)?.min(unused), monthly)
            }
            _ => Err(Error::Invalid),
        }
    }
}
