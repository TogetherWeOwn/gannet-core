use serde::{Deserialize, Serialize};

use super::{
    Amount, Billing, CENT, Context, Error, Failure, Next, Order, PRICE_VERSION, Payment, Purchase,
    Quote, State, Subscription, TERM_MS, View, cents, check_key, period,
};
use crate::money::Total;
use crate::receipt::AccountId;

/// A normalized fixture or a verified processor observation.
/// No payment details or external processor credentials cross this boundary.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Notification {
    pub account: AccountId,
    pub currency: String,
    pub price_version: String,
    pub delivery: String,
    pub event: Event,
    pub clock_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    Pending {
        key: String,
    },
    Failed {
        key: String,
    },
    Paid {
        key: String,
        payment: String,
        amount: Amount,
        fee: Amount,
        settled: bool,
    },
    Settled {
        key: String,
        payment: String,
        net: Amount,
    },
    Refund {
        key: String,
        payment: String,
        refund: String,
        amount: Amount,
    },
    RefundFailed {
        key: String,
        payment: String,
        refund: String,
        amount: Amount,
    },
    Trigger {
        key: String,
    },
    Boundary {
        key: String,
        end_ms: i64,
    },
}

impl Event {
    pub(super) fn invoice(&self) -> Option<(&str, Option<&str>)> {
        match self {
            Self::Pending { key } | Self::Failed { key } => Some((key, None)),
            Self::Paid { key, payment, .. }
            | Self::Settled { key, payment, .. }
            | Self::Refund { key, payment, .. }
            | Self::RefundFailed { key, payment, .. } => Some((key, Some(payment))),
            Self::Trigger { .. } | Self::Boundary { .. } => None,
        }
    }
}

/// Cash over the account's whole history. Payments and balances keep the `Amount` limit. A
/// sum of them does not, so it can never refuse the next payment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    pub gross: Total,
    pub fees: Total,
    pub refunds: Total,
    pub pending_net: Total,
    #[serde(serialize_with = "signed")]
    pub net_pico: i128,
    #[serde(serialize_with = "signed")]
    pub suspense_pico: i128,
    /// What the orders under review are about.
    pub disputed: Total,
}

// Signed totals stay decimal strings through the Worker binding.
fn signed<S: serde::Serializer>(value: &i128, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}

impl Billing {
    pub fn report(&self) -> Result<Report, Error> {
        let pico = |amount: Amount| i128::from(amount.pico());
        let mut totals = Report::default();
        for order in self.orders.values() {
            let i = &order.invoice;
            totals.refunds += i.refund;
            totals.net_pico -= pico(i.refund);
            if let Some(p) = &order.payment {
                let net = i.due.checked_sub(p.fee).ok_or(Error::Invalid)?;
                totals.gross += i.due;
                totals.fees += p.fee;
                totals.net_pico += pico(net);
                if !i.settled {
                    totals.pending_net += net;
                }
            }
            if i.state == State::Review || order.unmatched() {
                if order.payment.is_some() && i.grant == Amount::ZERO {
                    totals.suspense_pico += pico(i.due);
                }
                totals.suspense_pico -= pico(order.returned());
            }
            if let Some(amount) = self.disputed(order)? {
                totals.disputed += amount;
            }
        }
        Ok(totals)
    }

    pub fn notify(&mut self, ctx: &Context, input: Notification) -> Result<View, Error> {
        if let Some((key, _)) = input.event.invoice()
            && self.stripe_link(key).is_some()
        {
            return Err(Error::Conflict);
        }
        self.reconcile(ctx, input)
    }

    pub(super) fn reconcile(&mut self, ctx: &Context, input: Notification) -> Result<View, Error> {
        if input.account != ctx.account
            || input.currency != "USD"
            || input.price_version != PRICE_VERSION
        {
            return Err(Error::Invalid);
        }
        check_key(&input.delivery)?;
        if let Some(event) = self.deliveries.get(&input.delivery) {
            if event != &input.event {
                return Err(Error::Conflict);
            }
            return self.view(ctx, None);
        }
        let mut next = self.clone();
        let mut ctx = ctx.clone();
        match &input.event {
            Event::Trigger { key } => next.trigger(&ctx, key)?,
            Event::Boundary { key, end_ms } => next.boundary(&mut ctx, key, *end_ms)?,
            Event::Pending { key } => {
                if !self.orders.contains_key(key) {
                    return Err(Error::NotFound);
                }
            }
            Event::Failed { key } => {
                let order = next.orders.get_mut(key).ok_or(Error::NotFound)?;
                if order.invoice.state == State::Pending {
                    // Money already seen for this order contradicts an unpaid end.
                    if order.settlement.is_some() || order.invoice.refund != Amount::ZERO {
                        return Err(Error::Conflict);
                    }
                    order.invoice.state = State::Failed;
                    match order.purchase {
                        Purchase::Reload { .. } => {
                            next.reload.pending = false;
                            next.reload.declines += 1;
                            if next.reload.declines >= 3 {
                                next.reload.enabled = false;
                            }
                        }
                        // The paid term is already over and nothing follows it.
                        Purchase::Renew { .. } => next.end_plan(&mut ctx),
                        _ => {}
                    }
                }
            }
            Event::Paid {
                key,
                payment,
                amount,
                fee,
                settled,
            } => {
                next.check_link(key, payment)?;
                let mut order = next.orders.remove(key).ok_or(Error::NotFound)?;
                if *amount != order.quote.due
                    || cents(*fee)? > cents(*amount)?
                    || matches!(order.purchase, Purchase::RemoveSeats { .. })
                {
                    return Err(Error::Conflict);
                }
                if let Some(original) = &order.payment {
                    if original.id != *payment || original.fee != *fee {
                        return Err(Error::Conflict);
                    }
                } else {
                    let net = amount.checked_sub(*fee).ok_or(Error::Invalid)?;
                    if order
                        .settlement
                        .as_ref()
                        .is_some_and(|(_, value)| *value != net)
                    {
                        return Err(Error::Conflict);
                    }
                    order.payment = Some(Payment {
                        id: payment.clone(),
                        fee: *fee,
                        wallet_debit: ctx.wallet_debit,
                    });
                    if matches!(order.purchase, Purchase::Reload { .. })
                        && order.invoice.state != State::Failed
                    {
                        next.reload.pending = false;
                    }
                    next.fulfill(&mut ctx, &mut order)?;
                }
                order.invoice.settled |= *settled || order.settlement.is_some();
                next.orders.insert(key.clone(), order);
            }
            Event::Settled { key, payment, net } => {
                next.check_link(key, payment)?;
                let order = next.orders.get_mut(key).ok_or(Error::NotFound)?;
                if cents(*net)? > cents(order.quote.due)?
                    || order.settlement.as_ref().is_some_and(|(_, n)| n != net)
                {
                    return Err(Error::Conflict);
                }
                if let Some(p) = &order.payment {
                    if order.quote.due.checked_sub(p.fee) != Some(*net) {
                        return Err(Error::Conflict);
                    }
                    order.invoice.settled = true;
                }
                order.settlement = Some((payment.clone(), *net));
            }
            Event::Refund {
                key,
                payment,
                refund,
                amount,
            } => {
                next.check_link(key, payment)?;
                check_key(refund)?;
                let link = (key.clone(), payment.clone(), *amount);
                if next.failures.contains_key(refund) {
                    return Err(Error::Conflict);
                }
                if let Some(previous) = next.refunds.get(refund) {
                    if previous != &link {
                        return Err(Error::Conflict);
                    }
                } else {
                    let order = next.orders.get_mut(key).ok_or(Error::NotFound)?;
                    order.reverse(&mut ctx, *amount)?;
                    next.refunds.insert(refund.clone(), link);
                }
            }
            Event::RefundFailed {
                key,
                payment,
                refund,
                amount,
            } => {
                next.check_link(key, payment)?;
                check_key(refund)?;
                let failed = next.failures.get(refund).ok_or(Error::Conflict)?;
                if (failed.key.as_str(), failed.amount) != (key.as_str(), *amount) {
                    return Err(Error::Conflict);
                }
            }
        }
        // Store failed-refund deliveries under the existing Refund variant so both
        // documented rollback builds can decode the books while keeping 4-field identity.
        let stored = match input.event {
            Event::RefundFailed {
                key,
                payment,
                refund,
                amount,
            } => Event::Refund {
                key,
                payment,
                refund,
                amount,
            },
            event => event,
        };
        next.deliveries.insert(input.delivery, stored);
        self.commit(next, &ctx)
    }

    // Require a bijection even when settlement or a refund precedes confirmation.
    pub(super) fn check_link(&self, key: &str, payment: &str) -> Result<(), Error> {
        check_key(payment)?;
        let conflicts = |k: &str, p: &str| (k == key) != (p == payment);
        for (k, order) in &self.orders {
            if order
                .stripe
                .as_ref()
                .is_some_and(|s| conflicts(k, &s.intent))
                || order.payment.as_ref().is_some_and(|p| conflicts(k, &p.id))
                || order
                    .settlement
                    .as_ref()
                    .is_some_and(|(p, _)| conflicts(k, p))
            {
                return Err(Error::Conflict);
            }
        }
        if self.refunds.values().any(|(k, p, _)| conflicts(k, p)) {
            return Err(Error::Conflict);
        }
        Ok(())
    }

    fn trigger(&mut self, ctx: &Context, key: &str) -> Result<(), Error> {
        check_key(key)?;
        if let Some(existing) = self.orders.get(key) {
            return if matches!(existing.purchase, Purchase::Reload { .. }) {
                Ok(())
            } else {
                Err(Error::Conflict)
            };
        }
        if !self.reload.enabled {
            return Err(Error::Disabled);
        }
        if self.reload.pending || self.blocks_spend(ctx.now_ms) || ctx.balance.held != Amount::ZERO
        {
            return Err(Error::Pending);
        }
        let amount = self.reload.amount;
        if ctx.balance.wallet.pico() >= (amount.pico() / 10).max(500 * CENT) {
            return Err(Error::Threshold);
        }
        self.roll_month(ctx.now_ms);
        if self.reload.spent.checked_add(amount)? > self.reload.cap {
            return Err(Error::Cap);
        }
        self.open(
            ctx,
            key,
            Purchase::Reload { amount },
            Quote::wallet(amount)?,
        )?;
        self.reload.pending = true;
        Ok(())
    }

    fn roll_month(&mut self, now: i64) {
        let month = period(now);
        if self.month != month {
            self.reload.spent = Amount::ZERO;
            self.month = month;
        }
    }

    fn boundary(&mut self, ctx: &mut Context, key: &str, end: i64) -> Result<(), Error> {
        check_key(key)?;
        if let Some(prior) = self.boundaries.get(key) {
            return if *prior == end {
                Ok(())
            } else {
                Err(Error::Conflict)
            };
        }
        let sub = self.subscription.ok_or(Error::Invalid)?;
        if sub.end != end || ctx.now_ms < end {
            return Err(Error::Conflict);
        }
        if self.plan_pending() || self.reload.pending || self.review() {
            return Err(Error::Pending);
        }
        if ctx.balance.held != Amount::ZERO {
            return Err(Error::ResolveHolds);
        }
        self.boundaries.insert(key.to_owned(), end);
        ctx.balance.monthly = Amount::ZERO;
        if matches!(sub.next, Next::Cancel) {
            self.end_plan(ctx);
        } else {
            let tier = match sub.next {
                Next::Downgrade(tier) => tier,
                _ => sub.tier,
            };
            let quote = Quote::plan(tier, sub.seats, self.invoice_credit, Amount::ZERO)?;
            self.open(ctx, key, Purchase::Renew { tier }, quote)?;
        }
        Ok(())
    }

    fn end_plan(&mut self, ctx: &mut Context) {
        self.subscription = None;
        self.generation += 1;
        self.reload.enabled = false;
        ctx.burst_enabled = false;
    }

    fn fulfill(&mut self, ctx: &mut Context, order: &mut Order) -> Result<(), Error> {
        let invoice = &mut order.invoice;
        let quote = order.quote;
        let reload = matches!(order.purchase, Purchase::Reload { .. });
        let failed = invoice.state == State::Failed;
        order.undecided =
            invoice.refund != Amount::ZERO && order.purchase.wallet() && !(reload && failed);
        if invoice.refund != Amount::ZERO {
            invoice.state = if invoice.refund == invoice.due {
                State::Refunded
            } else {
                State::Review
            };
            return Ok(());
        }
        // A failed checkout already surrendered its seat. A decline cannot be
        // revived to circumvent a reload cap. Manual wallet payments can recover.
        // A return that still waits for its refund clears by itself, and spending
        // is stopped until then. It must not send this payment to review for good.
        let in_review = |o: &Order| o.invoice.state == State::Review;
        if self.orders.values().any(in_review)
            || (failed && !matches!(order.purchase, Purchase::Topup { .. }))
        {
            invoice.state = State::Review;
            return Ok(());
        }
        if order.purchase.wallet() {
            if reload {
                self.roll_month(ctx.now_ms);
                self.reload.spent = self.reload.spent.checked_add(invoice.due)?;
                self.reload.declines = 0;
            }
            ctx.balance.wallet = ctx.balance.wallet.checked_add(quote.grant)?;
        } else {
            // A renewal has no checkout to expire. The processor retries it after the term.
            let renewal = matches!(order.purchase, Purchase::Renew { .. });
            // Seats add to the credit, so a hold that is still out settles as before.
            let adds = matches!(order.purchase, Purchase::AddSeats { .. });
            if order.generation != self.generation
                || (!renewal && ctx.now_ms >= order.expires)
                || (!adds && ctx.balance.held != Amount::ZERO)
                || (!renewal && self.subscription.is_some_and(|s| ctx.now_ms >= s.end))
                || (matches!(order.purchase, Purchase::Upgrade { .. })
                    && ctx.balance.monthly != quote.reclaim)
                || matches!(order.purchase, Purchase::Subscribe { seats, .. } if ctx.members > seats)
            {
                invoice.state = State::Review;
                return Ok(());
            }
            let end = ctx.now_ms.checked_add(TERM_MS).ok_or(Error::Overflow)?;
            let fresh = |tier, seats| Subscription {
                tier,
                seats,
                end,
                next: Next::Renew,
            };
            let current = || self.subscription.ok_or(Error::Invalid);
            let plan = match order.purchase {
                Purchase::Subscribe { tier, seats } => {
                    ctx.burst_enabled = false;
                    fresh(tier, seats)
                }
                Purchase::AddSeats { seats } => {
                    let mut sub = current()?;
                    sub.seats = sub.seats.checked_add(seats).ok_or(Error::Overflow)?;
                    sub
                }
                Purchase::Renew { tier } | Purchase::Upgrade { tier } => {
                    fresh(tier, current()?.seats)
                }
                _ => return Err(Error::Invalid),
            };
            if matches!(
                order.purchase,
                Purchase::Subscribe { .. } | Purchase::Renew { .. }
            ) {
                self.invoice_credit = self
                    .invoice_credit
                    .checked_sub(quote.offset)
                    .ok_or(Error::Invalid)?;
            }
            ctx.balance.monthly = if matches!(order.purchase, Purchase::AddSeats { .. }) {
                ctx.balance.monthly.checked_add(quote.grant)?
            } else {
                quote.grant
            };
            self.subscription = Some(plan);
            self.generation += 1;
        }
        invoice.state = State::Paid;
        invoice.grant = quote.grant;
        Ok(())
    }

    /// Takes a refund that failed out of the order, with whatever its removal did. The
    /// order then stands as if that refund had never been made.
    pub(super) fn reinstate(
        &mut self,
        ctx: &mut Context,
        refund: String,
        failure: Failure,
    ) -> Result<(), Error> {
        if let Some((key, _, amount)) = self.refunds.remove(&refund) {
            let mut order = self.orders.remove(&key).ok_or(Error::NotFound)?;
            let invoice = &mut order.invoice;
            invoice.refund = invoice.refund.checked_sub(amount).ok_or(Error::Invalid)?;
            if order.undecided {
                self.fulfill(ctx, &mut order)?;
                // Its credit arrives only now, so nothing has spent it yet.
                let credited = order.invoice.grant != Amount::ZERO;
                if let Some(payment) = order.payment.as_mut().filter(|_| credited) {
                    payment.wallet_debit = ctx.wallet_debit;
                }
            } else if let Some(payment) = &mut order.payment {
                let credited = invoice.grant != Amount::ZERO;
                if credited && invoice.state == State::Refunded {
                    ctx.balance.wallet = ctx.balance.wallet.checked_add(invoice.grant)?;
                    payment.wallet_debit = ctx.wallet_debit;
                }
                invoice.state = if credited && invoice.refund == Amount::ZERO {
                    State::Paid
                } else {
                    State::Review
                };
            }
            self.orders.insert(key, order);
        }
        if let Some(order) = self.orders.get_mut(&failure.key) {
            order.refunds_seen.remove(&refund);
        }
        self.failures.insert(refund, failure);
        Ok(())
    }
}

impl Order {
    /// The most that is known to have gone back, recorded here or at the processor.
    pub(super) fn returned(&self) -> Amount {
        self.processor_returned.max(self.invoice.refund)
    }

    /// Money went back and the records do not explain it yet.
    pub(super) fn unmatched(&self) -> bool {
        let refund = self.invoice.refund;
        self.returned() > refund || (refund != Amount::ZERO && self.payment.is_none())
    }

    fn reverse(&mut self, ctx: &mut Context, amount: Amount) -> Result<(), Error> {
        let invoice = &mut self.invoice;
        if cents(amount)? == 0 || invoice.refund.checked_add(amount)? > invoice.due {
            return Err(Error::Conflict);
        }
        invoice.refund = invoice.refund.checked_add(amount)?;
        let Some(payment) = &self.payment else {
            return Ok(());
        };
        if invoice.refund == invoice.due
            && (invoice.grant == Amount::ZERO
                || (self.purchase.wallet()
                    && ctx.balance.held == Amount::ZERO
                    && ctx.wallet_debit == payment.wallet_debit
                    && ctx.balance.wallet >= invoice.grant))
        {
            ctx.balance.wallet = ctx
                .balance
                .wallet
                .checked_sub(invoice.grant)
                .ok_or(Error::Invalid)?;
            invoice.state = State::Refunded;
        } else {
            invoice.state = State::Review;
        }
        Ok(())
    }
}
