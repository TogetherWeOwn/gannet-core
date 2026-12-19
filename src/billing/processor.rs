use serde::{Deserialize, Serialize};

use super::{
    AccountId, Amount, Billing, Context, Error, Event, Notification, Purchase, State, TierId, View,
    check_key,
};

/// The trusted checkout record. Only the system can register it, before any
/// processor payment. A webhook must independently match the entire record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StripeLink {
    pub sandbox: String,
    pub account: AccountId,
    pub key: String,
    pub customer: String,
    pub checkout: String,
    pub invoice: String,
    pub line: String,
    pub intent: String,
    pub charge: String,
    pub subscription: Option<String>,
    pub price: Option<String>,
    pub tier: Option<TierId>,
    pub quantity: u64,
    pub amount: Amount,
}

fn object_id(id: &str, prefix: &str) -> Result<(), Error> {
    check_key(id)?;
    if id
        .strip_prefix(prefix)
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    {
        Ok(())
    } else {
        Err(Error::Invalid)
    }
}

impl StripeLink {
    fn validate(&self) -> Result<(), Error> {
        check_key(&self.key)?;
        object_id(&self.sandbox, "acct_")?;
        object_id(&self.customer, "cus_")?;
        object_id(&self.checkout, "cs_test_")?;
        object_id(&self.invoice, "in_")?;
        object_id(&self.line, "il_")?;
        object_id(&self.intent, "pi_")?;
        object_id(&self.charge, "ch_")?;
        match (&self.price, &self.subscription, self.tier) {
            (Some(price), Some(subscription), Some(_)) => {
                object_id(price, "price_")?;
                object_id(subscription, "sub_")
            }
            (None, None, None) => Ok(()),
            _ => Err(Error::Invalid),
        }
    }
}

impl Billing {
    pub fn stripe_link(&self, key: &str) -> Option<&StripeLink> {
        self.orders.get(key)?.stripe.as_ref()
    }

    /// An add-on line bills only the extra seats. Compare the subscription
    /// with the resulting total before granting. Once the order is closed, a
    /// later invoice can legitimately replace that total. A late payment for a
    /// failed order grants nothing and must still be recorded for review.
    pub fn stripe_purchase(&self, key: &str) -> Option<(StripeLink, Option<u64>)> {
        let order = self.orders.get(key)?;
        let link = order.stripe.as_ref()?;
        let expected = if order.invoice.state != State::Pending || link.subscription.is_none() {
            None
        } else if let Purchase::AddSeats { seats } = order.purchase {
            Some(self.subscription?.seats.checked_add(seats)?)
        } else {
            Some(link.quantity)
        };
        Some((link.clone(), expected))
    }

    /// The plan the processor must still bill if this pending purchase ends
    /// unpaid. Zero seats means that the subscription itself must have ended. That
    /// holds for a new plan and for a renewal. A wallet order has no seat to compare.
    pub fn stripe_unpaid(&self, key: &str) -> Option<(TierId, u64)> {
        let order = self.orders.get(key)?;
        match (order.invoice.state, order.purchase, self.subscription) {
            (State::Pending, Purchase::Subscribe { tier, .. } | Purchase::Renew { tier }, _) => {
                Some((tier, 0))
            }
            (
                State::Pending,
                Purchase::AddSeats { .. } | Purchase::Upgrade { .. },
                Some(current),
            ) => Some((current.tier, current.seats)),
            _ => None,
        }
    }

    pub fn has_stripe_links(&self) -> bool {
        self.orders.values().any(|o| o.stripe.is_some())
    }

    pub fn stripe_link_count(&self) -> usize {
        self.orders.values().filter(|o| o.stripe.is_some()).count()
    }

    pub fn register_stripe(&mut self, ctx: &Context, link: StripeLink) -> Result<View, Error> {
        link.validate()?;
        if link.account != ctx.account {
            return Err(Error::Conflict);
        }
        let order = self.orders.get(&link.key).ok_or(Error::NotFound)?;
        if let Some(previous) = &order.stripe {
            return if *previous == link {
                self.view(ctx, None)
            } else {
                Err(Error::Conflict)
            };
        }
        if order.invoice.state != State::Pending
            || order.invoice.refund != Amount::ZERO
            || order.settlement.is_some()
            || order.payment.is_some()
            || order.quote.due != link.amount
        {
            return Err(Error::Conflict);
        }
        let (tier, quantity) = match order.purchase {
            Purchase::Topup { .. } | Purchase::Reload { .. } => (None, 1),
            Purchase::Subscribe { tier, seats } => (Some(tier), seats),
            Purchase::AddSeats { seats } => {
                (Some(self.subscription.ok_or(Error::Invalid)?.tier), seats)
            }
            Purchase::Upgrade { tier } | Purchase::Renew { tier } => {
                (Some(tier), self.subscription.ok_or(Error::Invalid)?.seats)
            }
            Purchase::RemoveSeats { .. } => return Err(Error::Invalid),
        };
        if (link.tier, link.quantity) != (tier, quantity) {
            return Err(Error::Conflict);
        }
        self.check_link(&link.key, &link.intent)?;
        let initial = matches!(order.purchase, Purchase::Subscribe { .. });
        for existing in self.orders.values().filter_map(|o| o.stripe.as_ref()) {
            if existing.customer != link.customer
                || existing.sandbox != link.sandbox
                || existing.checkout == link.checkout
                || existing.invoice == link.invoice
                || existing.line == link.line
                || existing.charge == link.charge
                || (initial && existing.subscription == link.subscription)
            {
                return Err(Error::Conflict);
            }
        }
        if tier.is_some() && !initial {
            // Generation advances after each successful plan change. A later
            // cancellation and resubscription cannot revive an earlier ID.
            let current = self
                .orders
                .values()
                .filter(|o| {
                    o.invoice.state == State::Paid
                        && matches!(o.purchase, Purchase::Subscribe { .. })
                })
                .max_by_key(|o| o.generation)
                .and_then(|o| o.stripe.as_ref())
                .ok_or(Error::Conflict)?;
            if current.subscription != link.subscription {
                return Err(Error::Conflict);
            }
        }
        let mut next = self.clone();
        let target = next.orders.get_mut(&link.key).ok_or(Error::NotFound)?;
        target.stripe = Some(link);
        self.commit(next, ctx)
    }

    /// `charge_returned` is the cumulative return on the charge, from a verified read.
    /// It counts by itself. A new total is kept and stops new spend even when the
    /// event that carried it has to wait, or could not be read. The second value then
    /// says why the processor must repeat the delivery.
    pub fn notify_stripe(
        &mut self,
        ctx: &Context,
        link: &StripeLink,
        input: Option<Notification>,
        charge_returned: Amount,
    ) -> Result<(View, Option<Error>), Error> {
        let order = self.orders.get(&link.key).ok_or(Error::NotFound)?;
        let known = order.returned();
        // A lower total is an older read. It never proves that money came back.
        if link.account != ctx.account
            || order.stripe.as_ref() != Some(link)
            || charge_returned > link.amount
            || charge_returned < known
        {
            return Err(Error::Conflict);
        }
        let mut next = self.clone();
        next.orders
            .get_mut(&link.key)
            .ok_or(Error::NotFound)?
            .processor_returned = charge_returned;
        let applied = match input {
            Some(input) => next.apply_stripe(ctx, link, input, charge_returned),
            None => Err(Error::Conflict),
        };
        // A refused event and a replay both leave the revision where it was.
        if charge_returned > known && next.revision == self.revision {
            let view = self.commit(next, ctx)?;
            return Ok((view, applied.err()));
        }
        let view = applied?;
        *self = next;
        Ok((view, None))
    }

    fn apply_stripe(
        &mut self,
        ctx: &Context,
        link: &StripeLink,
        mut input: Notification,
        charge_returned: Amount,
    ) -> Result<View, Error> {
        let (key, payment) = input.event.invoice().ok_or(Error::Invalid)?;
        if link.key != key || payment.is_some_and(|id| id != link.intent) {
            return Err(Error::Conflict);
        }
        // Two individually plausible refunds must not debit more than the charge
        // has returned. Any other event waits until refunds explain all of it.
        let prior = self.orders.get(key).ok_or(Error::NotFound)?.invoice.refund;
        let refunded = match &input.event {
            Event::Refund { refund, amount, .. } if !self.refunds.contains_key(refund) => {
                prior.checked_add(*amount)?
            }
            _ => prior,
        };
        if refunded > charge_returned
            || (refunded != charge_returned && !matches!(input.event, Event::Refund { .. }))
        {
            return Err(Error::Conflict);
        }
        // The API balance may have settled since the first delivery. Replay
        // the original flag only. All other fields must still match exactly.
        if let (
            Some(Event::Paid {
                settled: original, ..
            }),
            Event::Paid { settled, .. },
        ) = (self.deliveries.get(&input.delivery), &mut input.event)
        {
            *settled = *original;
        }
        self.reconcile(ctx, input)
    }
}
