use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{
    AccountId, Amount, Billing, Context, Error, Event, Failure, Notification, Purchase, State,
    TierId, View, cents, check_key,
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

/// What an account knows about the returns of one order. A read of the processor that
/// started from an older state is stale once this has changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Returns {
    /// The largest standing return, recorded here or seen on the charge.
    pub total: Amount,
    /// The part of it that refunds recorded here explain.
    pub recorded: Amount,
    pub failed: u64,
}

/// What the processor said about one refund. The first word on each point stands until the
/// processor's own transaction proves another one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefundSeen {
    pub amount: Amount,
    pub failed: bool,
    /// The balance transaction that took the money out.
    pub out: Option<String>,
    /// The balance transaction that brought it back.
    pub back: Option<String>,
}

impl RefundSeen {
    /// Adds a later answer. `proven` are the transactions that were read for this refund.
    pub fn add(&mut self, later: &Self, proven: &[Movement]) {
        let proof = |name: &Option<String>| {
            proven
                .iter()
                .find(|movement| Some(&movement.transaction) == name.as_ref())
        };
        self.failed |= later.failed;
        // The transaction that took the money carries the amount.
        if proof(&later.out).is_some() {
            self.amount = later.amount;
        }
        for (known, named) in [(&mut self.out, &later.out), (&mut self.back, &later.back)] {
            if known.is_none() || proof(named).is_some_and(|movement| movement.instead_of == *known)
            {
                known.clone_from(named);
            }
        }
    }
}

/// A balance transaction whose own record shows that it moved the money of a refund.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Movement {
    pub transaction: String,
    /// The name that an earlier notice gave. Its own record shows that it is something else.
    pub instead_of: Option<String>,
}

/// One verified read of a charge.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChargeRead {
    /// What the account knew before the read began.
    pub since: Returns,
    /// The cumulative return that the charge shows. It leaves out refunds that failed.
    pub returned: Amount,
    /// Everything that the notice and the records said about refunds of the charge, by ID.
    pub refunds: BTreeMap<String, RefundSeen>,
    /// These are all refunds of the charge, and the records prove how each one ended.
    pub complete: bool,
    /// The transactions that were read and proven, by refund.
    pub proven: BTreeMap<String, Vec<Movement>>,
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

    pub fn stripe_returns(&self, key: &str) -> Option<Returns> {
        let order = self.orders.get(key)?;
        let failed = self.failures.values().filter(|f| f.key == key).count();
        Some(Returns {
            total: order.returned(),
            recorded: order.invoice.refund,
            failed: failed as u64,
        })
    }

    /// What earlier notices said about the refunds of this order, unless a failure is recorded
    /// with the transaction that brought the money back.
    pub fn stripe_refunds(&self, key: &str) -> Option<BTreeMap<String, RefundSeen>> {
        let mut seen = self.orders.get(key)?.refunds_seen.clone();
        for (id, failure) in self.failures.iter().filter(|(_, f)| f.key == key) {
            if failure.reversal.is_none() {
                seen.entry(id.clone()).or_insert(RefundSeen {
                    amount: failure.amount,
                    failed: true,
                    out: None,
                    back: None,
                });
            }
        }
        Some(seen)
    }

    /// Whether something that was said about a refund still decides how it ends. New spend waits
    /// for that. A Worker that does not know this evidence would lose it.
    pub fn has_open_refunds(&self) -> bool {
        self.orders.keys().any(|key| self.has_open_refund(key))
    }

    fn has_open_refund(&self, key: &str) -> bool {
        self.orders.get(key).is_some_and(|order| {
            order.refunds_seen.iter().any(|(id, seen)| {
                seen.failed || seen.back.is_some() || !self.refunds.contains_key(id)
            })
        })
    }

    /// Applies a notice and keeps what it said about refunds, even if the notice is refused.
    /// The second value then says why the processor must repeat the delivery.
    pub fn notify_stripe(
        &mut self,
        ctx: &Context,
        link: &StripeLink,
        input: Option<Notification>,
        read: &ChargeRead,
    ) -> Result<(View, Option<Error>), Error> {
        let order = self.orders.get(&link.key).ok_or(Error::NotFound)?;
        if link.account != ctx.account
            || order.stripe.as_ref() != Some(link)
            || read.returned > link.amount
        {
            return Err(Error::Conflict);
        }
        let mut next = self.clone();
        let news = next.learn(&link.key, read)?;
        let applied = next.settle(ctx, link, input, read);
        if news && next.revision == self.revision {
            return Ok((
                self.commit(next, ctx)?,
                applied.map_or_else(Some, |(_, e)| e),
            ));
        }
        let applied = applied?;
        *self = next;
        Ok(applied)
    }

    /// True if the read says anything new about a refund. A failure that was recorded without a
    /// transaction is complete only as long as nobody names one.
    fn learn(&mut self, key: &str, read: &ChargeRead) -> Result<bool, Error> {
        let known = self.stripe_refunds(key).ok_or(Error::NotFound)?;
        let order = self.orders.get_mut(key).ok_or(Error::NotFound)?;
        let mut news = false;
        for (id, said) in &read.refunds {
            check_key(id)?;
            let known = known.get(id);
            if known.is_none() && self.failures.contains_key(id) {
                continue;
            }
            let mut seen = known.unwrap_or(said).clone();
            seen.add(said, read.proven.get(id).map_or(&[], Vec::as_slice));
            if known != Some(&seen) {
                order.refunds_seen.insert(id.clone(), seen);
                news = true;
            }
        }
        Ok(news)
    }

    /// Whether the read repeats everything that was ever said about this refund.
    fn repeats(&self, key: &str, refund: &str, read: &ChargeRead) -> bool {
        self.orders
            .get(key)
            .and_then(|order| order.refunds_seen.get(refund))
            .is_none_or(|seen| read.refunds.get(refund) == Some(seen))
    }

    /// A larger return counts by itself. It is kept and stops new spend even when the
    /// event that carried it has to wait, or could not be read. A smaller return counts only
    /// with the complete list of refunds, which has to name each refund that failed.
    /// A stale read changes nothing. It began before the last change here, or it still
    /// counts a refund that has failed since, which is final.
    fn settle(
        &mut self,
        ctx: &Context,
        link: &StripeLink,
        input: Option<Notification>,
        read: &ChargeRead,
    ) -> Result<(View, Option<Error>), Error> {
        if let Some(Event::Refund { refund, .. }) = input.as_ref().map(|input| &input.event) {
            if self.failures.contains_key(refund) {
                return Err(Error::Stale);
            }
            if !self.repeats(&link.key, refund, read) {
                return Err(Error::Conflict);
            }
        }
        let known = self.stripe_returns(&link.key).ok_or(Error::NotFound)?;
        let failed = self.newly_failed(link, read, known.total);
        if matches!(failed, Err(Error::Stale)) {
            return Err(Error::Stale);
        }
        let larger = read.returned > known.total;
        let changed = larger || failed.as_ref().is_ok_and(|list| !list.is_empty());
        if changed && read.since != known {
            return Err(Error::Stale);
        }
        let mut next = self.clone();
        let mut ctx = ctx.clone();
        if larger || failed.is_ok() {
            next.orders
                .get_mut(&link.key)
                .ok_or(Error::NotFound)?
                .processor_returned = read.returned;
        }
        let applied = match (failed, input) {
            (Ok(failed), input) => {
                for (refund, failure) in failed {
                    next.reinstate(&mut ctx, refund, failure)?;
                }
                match input {
                    Some(input) => next.apply_stripe(&ctx, link, input, read.returned),
                    None => Err(Error::Conflict),
                }
            }
            (Err(contradiction), _) => Err(contradiction),
        };
        // A refused event and a replay both leave the revision where it was.
        if changed && next.revision == self.revision {
            let view = self.commit(next, &ctx)?;
            return Ok((view, applied.err()));
        }
        let view = applied?;
        *self = next;
        Ok((view, None))
    }

    /// The refunds that failed and are not recorded as failed yet. The list has to agree
    /// with the charge and with every refund recorded here, and has to explain the whole
    /// difference from what is known.
    fn newly_failed(
        &self,
        link: &StripeLink,
        read: &ChargeRead,
        known: Amount,
    ) -> Result<Vec<(String, Failure)>, Error> {
        if !read.complete {
            return if read.returned < known {
                Err(Error::Conflict)
            } else {
                Ok(Vec::new())
            };
        }
        let mut failed = Vec::new();
        let mut standing = Amount::ZERO;
        let mut explained = read.returned;
        for (id, refund) in &read.refunds {
            let recorded = self.refunds.get(id);
            let prior = self.failures.get(id);
            if cents(refund.amount)? == 0
                || recorded.is_some_and(|(key, payment, amount)| {
                    (key, payment, amount) != (&link.key, &link.intent, &refund.amount)
                })
                || prior.is_some_and(|f| (&f.key, f.amount) != (&link.key, refund.amount))
                || !self.repeats(&link.key, id, read)
            {
                return Err(Error::Conflict);
            }
            let failure = Failure {
                key: link.key.clone(),
                amount: refund.amount,
                reversal: refund.back.clone(),
                revision: self.revision + 1,
            };
            match prior {
                Some(_) if !refund.failed => return Err(Error::Stale),
                Some(f) if f.reversal == refund.back => {}
                // It was recorded without a movement, and now the list proves both. That return
                // was explained then, and no credit was taken for it.
                Some(f) if f.reversal.is_none() => failed.push((id.clone(), failure)),
                Some(_) => return Err(Error::Conflict),
                None if !refund.failed => standing = standing.checked_add(refund.amount)?,
                // A refund recorded here did move money, so its failure has to show the way back.
                None if recorded.is_some() && refund.back.is_none() => {
                    return Err(Error::Conflict);
                }
                None => {
                    explained = explained.checked_add(refund.amount)?;
                    failed.push((id.clone(), failure));
                }
            }
        }
        let recorded = self
            .refunds
            .iter()
            .filter(|(_, (key, ..))| key == &link.key);
        let seen = self.stripe_refunds(&link.key).unwrap_or_default();
        let mut known_refunds = recorded.map(|(id, _)| id).chain(seen.keys());
        let unlisted = known_refunds.any(|id| !read.refunds.contains_key(id));
        if unlisted || standing != read.returned || explained < known {
            return Err(Error::Conflict);
        }
        Ok(failed)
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
        let explained = refunded == charge_returned && !self.has_open_refund(key);
        if refunded > charge_returned
            || (!explained && !matches!(input.event, Event::Refund { .. }))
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
