use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Deserializer, Serialize};

use super::{
    AccountId, Amount, Billing, Context, Error, Event, Failure, Notification, Order, Purchase,
    State, TierId, View, cents, check_key,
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

/// Balance transactions that were named for one movement of a refund.
pub type Names = BTreeSet<String>;

/// Everything the processor said about one refund. Two names for the same movement contradict each
/// other, and both stay until one is proven to belong to something else. An earlier build also
/// kept the word "canceled", which proves nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefundSeen {
    pub amount: Amount,
    /// The processor calls it failed or canceled.
    pub failed: bool,
    /// Named as the one that took the money out.
    #[serde(deserialize_with = "names")]
    pub out: Names,
    /// Named as the one that brought it back.
    #[serde(deserialize_with = "names")]
    pub back: Names,
}

/// An earlier build kept one name or null.
fn names<'de, D: Deserializer<'de>>(stored: D) -> Result<Names, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Stored {
        One(Option<String>),
        All(Names),
    }
    Ok(match Stored::deserialize(stored)? {
        Stored::One(name) => name.into_iter().collect(),
        Stored::All(names) => names,
    })
}

impl RefundSeen {
    /// Adds a later answer, and takes out the names that were proven to belong elsewhere.
    pub fn add(&mut self, later: &Self, proof: &Proof) {
        self.failed |= later.failed;
        // The transaction that took the money carries the amount.
        if !proof.out.is_empty() {
            self.amount = later.amount;
        }
        for (names, said, foreign) in [
            (&mut self.out, &later.out, &proof.not_out),
            (&mut self.back, &later.back, &proof.not_back),
        ] {
            names.extend(said.iter().cloned());
            names.retain(|name| !foreign.contains(name));
        }
    }

    /// The two transactions of a refund that failed or was canceled, once both are proven and
    /// nothing else is named. Without a name nobody knows where the money is. The records of a
    /// refund that never took any read the same while a debit is out and nothing shows it.
    fn ended(&self, proof: &Proof) -> Option<(String, String)> {
        let only = |names: &Names, proven: &Names| {
            let name = names.first().filter(|name| proven.contains(*name));
            name.filter(|_| names.len() == 1).cloned()
        };
        Some((only(&self.out, &proof.out)?, only(&self.back, &proof.back)?))
    }
}

/// What the transactions' own records proved about the names of one refund.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proof {
    /// These moved its money.
    pub out: Names,
    pub back: Names,
    /// These belong to something else, and the record of their owner says so too.
    pub not_out: Names,
    pub not_back: Names,
}

impl Failure {
    fn seen(&self) -> RefundSeen {
        RefundSeen {
            amount: self.amount,
            failed: true,
            out: self.out.iter().cloned().collect(),
            back: self.reversal.iter().cloned().collect(),
        }
    }

    /// False for a record of an earlier build that took nulls for proof.
    fn settled(&self) -> bool {
        self.reversal.is_some()
    }

    /// True if `seen` says nothing against this record. An earlier build proved both transactions
    /// and kept one of them. The other one is kept once it is named again.
    fn confirms(&mut self, seen: &RefundSeen) -> bool {
        let mut full = self.clone();
        if full.out.is_none() && seen.out.len() == 1 {
            full.out = seen.out.first().cloned();
        }
        let confirms = self.settled() && full.seen() == *seen;
        if confirms {
            *self = full;
        }
        confirms
    }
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
    /// What the read proved about the names, by refund.
    pub proven: BTreeMap<String, Proof>,
}

impl ChargeRead {
    fn proof(&self, refund: &str) -> Proof {
        self.proven.get(refund).cloned().unwrap_or_default()
    }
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

    /// Everything that is known about the refunds of this order.
    pub fn stripe_refunds(&self, key: &str) -> Option<BTreeMap<String, RefundSeen>> {
        let mut seen = self.orders.get(key)?.refunds_seen.clone();
        for (id, failure) in self.failures.iter().filter(|(_, f)| f.key == key) {
            seen.entry(id.clone()).or_insert_with(|| failure.seen());
        }
        Some(seen)
    }

    /// Refunds of this order whose failure is already recorded, mapped to their amount.
    pub fn stripe_failures(&self, key: &str) -> BTreeMap<String, Amount> {
        self.failures
            .iter()
            .filter(|(_, failure)| failure.key == key)
            .map(|(id, failure)| (id.clone(), failure.amount))
            .collect()
    }

    /// Whether something that was said about a refund is not explained yet. New spend waits for
    /// that. An earlier Worker would take less for an explanation.
    pub fn has_open_refunds(&self) -> bool {
        self.failures.values().any(|f| !f.settled())
            || self.orders.values().any(|order| self.is_open(order))
    }

    /// The same for one order. Every later notice of it has to read its refunds again.
    pub fn has_open_refund(&self, key: &str) -> bool {
        let unsettled = |f: &Failure| f.key == key && !f.settled();
        self.failures.values().any(unsettled)
            || self
                .orders
                .get(key)
                .is_some_and(|order| self.is_open(order))
    }

    fn is_open(&self, order: &Order) -> bool {
        order
            .refunds_seen
            .iter()
            .any(|(id, seen)| self.unexplained(id, seen))
    }

    /// A refund that failed has an entry only while something contradicts its record. One that
    /// stands keeps the name of the transaction that took the money.
    fn unexplained(&self, id: &str, seen: &RefundSeen) -> bool {
        seen.failed || !seen.back.is_empty() || seen.out.len() > 1 || !self.refunds.contains_key(id)
    }

    /// The refunds of this order that are not explained yet, added up.
    pub(super) fn open_refunds(&self, order: &Order) -> Result<Amount, Error> {
        let mut total = Amount::ZERO;
        for (_, seen) in order
            .refunds_seen
            .iter()
            .filter(|(id, s)| self.unexplained(id, s))
        {
            total = total.checked_add(seen.amount)?;
        }
        for (id, failure) in &self.failures {
            let mine = failure.key == order.invoice.key && !failure.settled();
            if mine && !order.refunds_seen.contains_key(id) {
                total = total.checked_add(failure.amount)?;
            }
        }
        Ok(total)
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
        let rival_on_failure = read.refunds.keys().any(|id| {
            next.failures.contains_key(id)
                && next
                    .orders
                    .get(&link.key)
                    .is_some_and(|order| order.refunds_seen.contains_key(id))
        });
        let applied = match applied {
            Err(Error::Stale) if rival_on_failure => Err(Error::Conflict),
            other => other,
        };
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

    /// True if the read says anything new about a refund. That also counts for a refund whose
    /// failure is recorded, because another name contradicts the record.
    fn learn(&mut self, key: &str, read: &ChargeRead) -> Result<bool, Error> {
        let known = self.stripe_refunds(key).ok_or(Error::NotFound)?;
        let order = self.orders.get_mut(key).ok_or(Error::NotFound)?;
        let mut news = false;
        for (id, said) in &read.refunds {
            check_key(id)?;
            let mut seen = known.get(id).unwrap_or(said).clone();
            seen.add(said, &read.proof(id));
            if known.get(id) == Some(&seen) {
                continue;
            }
            news = true;
            let failure = self.failures.get_mut(id);
            if failure.is_some_and(|failure| failure.confirms(&seen)) {
                order.refunds_seen.remove(id);
            } else {
                order.refunds_seen.insert(id.clone(), seen);
            }
        }
        Ok(news)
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
            let order = self.orders.get(&link.key).ok_or(Error::NotFound)?;
            if read.refunds.get(refund) != order.refunds_seen.get(refund) {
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
        let mut stale = false;
        for (id, refund) in &read.refunds {
            if let Some(prior) = self.failures.get(id) {
                if (&prior.key, prior.amount) != (&link.key, refund.amount) {
                    return Err(Error::Conflict);
                }
                if !refund.failed {
                    stale = true;
                }
            }
        }
        if stale {
            return Err(Error::Stale);
        }
        if !read.complete {
            return if read.returned < known {
                Err(Error::Conflict)
            } else {
                Ok(Vec::new())
            };
        }
        let order = self.orders.get(&link.key).ok_or(Error::NotFound)?;
        let known_refunds = self.stripe_refunds(&link.key).ok_or(Error::NotFound)?;
        let mut failed = Vec::new();
        let mut standing = Amount::ZERO;
        let mut explained = read.returned;
        for (id, refund) in &read.refunds {
            let recorded = self.refunds.get(id);
            let prior = self.failures.get(id);
            // The list has to repeat all that was ever said about this refund.
            let seen = known_refunds.get(id).ok_or(Error::NotFound)?;
            if cents(refund.amount)? == 0
                || recorded.is_some_and(|(key, payment, amount)| {
                    (key, payment, amount) != (&link.key, &link.intent, &refund.amount)
                })
                || prior.is_some_and(|f| (&f.key, f.amount) != (&link.key, refund.amount))
                || seen != refund
            {
                return Err(Error::Conflict);
            }
            if !refund.failed {
                standing = standing.checked_add(refund.amount)?;
                continue;
            }
            if prior.is_some_and(Failure::settled) && !order.refunds_seen.contains_key(id) {
                continue;
            }
            let (out, reversal) = seen.ended(&read.proof(id)).ok_or(Error::Conflict)?;
            // An earlier record of this failure already explained its return, and no credit was
            // taken for it.
            if prior.is_none() {
                explained = explained.checked_add(refund.amount)?;
            }
            let failure = Failure {
                key: link.key.clone(),
                amount: refund.amount,
                out: Some(out),
                reversal: Some(reversal),
                revision: self.revision + 1,
            };
            failed.push((id.clone(), failure));
        }
        let recorded = self.refunds.iter().filter(|(_, r)| r.0 == link.key);
        let unsettled = |(_, f): &(&String, &Failure)| f.key == link.key && !f.settled();
        let mut named = order
            .refunds_seen
            .keys()
            .chain(recorded.map(|(id, _)| id))
            .chain(self.failures.iter().filter(unsettled).map(|(id, _)| id));
        let unlisted = named.any(|id| !read.refunds.contains_key(id));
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
        // A refund that was accepted before it failed is read back as failed on
        // retry. Replay the original event only when every field still matches
        // and that refund's failure is recorded.
        if let (
            Some(
                original @ Event::Refund {
                    key: old_key,
                    payment: old_payment,
                    refund: old_refund,
                    amount: old_amount,
                },
            ),
            Event::RefundFailed {
                key,
                payment,
                refund,
                amount,
            },
        ) = (self.deliveries.get(&input.delivery), &input.event)
            && (old_key, old_payment, old_refund, old_amount) == (key, payment, refund, amount)
            && self.failures.contains_key(refund)
        {
            input.event = original.clone();
        }
        self.reconcile(ctx, input)
    }
}
