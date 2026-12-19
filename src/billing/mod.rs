//! Synthetic commerce. Each command runs inside the existing account writer. The
//! ledger supplies balances on every call, including after an unrelated usage debit.
//! Only a previously quoted purchase can become paid. Delivery IDs never grant funds.
mod notifications;
mod pricing;
mod processor;
pub mod wallet;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::access::{UserId, period};
use crate::catalog::PRICE_VERSION;
use crate::money::{Amount, Overflow};
use crate::plan::TierId;
use crate::receipt::{AccountId, Balance};

pub use notifications::{Event, Notification, Report};
pub use pricing::{Purchase, Quote};
pub use processor::{ChargeRead, Names, Proof, RefundSeen, Returns, StripeLink};

const CENT: u64 = 10_000_000_000;
pub const TERM_MS: i64 = 30 * 86_400_000;
const CHECKOUT_MS: i64 = 30 * 60_000;

#[derive(Clone, Debug)]
pub struct Context {
    pub account: AccountId,
    pub now_ms: i64,
    pub members: u64,
    pub burst_enabled: bool,
    pub balance: Balance,
    pub wallet_debit: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Conflict,
    NotFound,
    ResolveHolds,
    Review,
    Membership,
    Cap,
    Pending,
    Disabled,
    Threshold,
    Overflow,
    Stale,
}

impl Error {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Invalid => "invalid_billing_request",
            Self::Conflict => "billing_conflict",
            Self::NotFound => "unknown_invoice",
            Self::ResolveHolds => "resolve_holds",
            Self::Review => "review_required",
            Self::Membership => "membership_floor",
            Self::Cap => "reload_cap",
            Self::Pending => "reconcile_first",
            Self::Disabled => "reload_disabled",
            Self::Threshold => "above_threshold",
            Self::Overflow => "amount_overflow",
            Self::Stale => "stale_read",
        }
    }
}

impl From<Overflow> for Error {
    fn from(_: Overflow) -> Self {
        Self::Overflow
    }
}

fn cents(amount: Amount) -> Result<u64, Error> {
    if !amount.pico().is_multiple_of(CENT) {
        return Err(Error::Invalid);
    }
    Ok(amount.pico() / CENT)
}

fn check_key(key: &str) -> Result<(), Error> {
    if !(1..=96).contains(&key.len())
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(Error::Invalid);
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Owner {
    pub by: UserId,
    /// Opaque membership generation from the server-side session grant.
    pub generation: String,
    pub action: Action,
    pub clock_ms: Option<i64>,
    pub expected_revision: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    View,
    Quote {
        purchase: Purchase,
    },
    Checkout {
        key: String,
        purchase: Purchase,
        expected_due: Amount,
        /// Absent only from an older client or a checkout it recorded. A new
        /// checkout without it is refused.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_offset: Option<Amount>,
        expected_grant: Amount,
        expected_reclaim: Amount,
    },
    Cancel {
        key: String,
    },
    Downgrade {
        key: String,
        tier: TierId,
    },
    Configure {
        key: String,
        amount: Amount,
        cap: Amount,
    },
    Disable {
        key: String,
    },
}

impl Action {
    pub fn key(&self) -> Option<&str> {
        match self {
            Self::View | Self::Quote { .. } => None,
            Self::Checkout { key, .. }
            | Self::Configure { key, .. }
            | Self::Disable { key }
            | Self::Cancel { key }
            | Self::Downgrade { key, .. } => Some(key),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Pending,
    Paid,
    Failed,
    Refunded,
    Review,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Invoice {
    pub key: String,
    pub kind: String,
    pub state: State,
    pub due: Amount,
    pub grant: Amount,
    pub refund: Amount,
    pub settled: bool,
    /// How much of it is under review. Only a view tells this. It is never stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disputed: Option<Amount>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Payment {
    id: String,
    fee: Amount,
    wallet_debit: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Order {
    invoice: Invoice,
    purchase: Purchase,
    quote: Quote,
    expires: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stripe: Option<StripeLink>,
    payment: Option<Payment>,
    settlement: Option<(String, Amount)>,
    generation: u64,
    /// The highest cumulative return that a verified read of the charge showed, less any
    /// refund that failed since. The refunds that explain it can arrive later.
    #[serde(default, skip_serializing_if = "none_returned")]
    processor_returned: Amount,
    /// What verified notices said about each refund, also when they were refused. It is kept
    /// until the refund is recorded as failed, because a later notice can say less. It comes back
    /// if a notice contradicts that record.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    refunds_seen: BTreeMap<String, RefundSeen>,
    /// The payment of this wallet order arrived after its refund, so its credit was never
    /// decided. If the refund fails, it is decided then.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    undecided: bool,
}

fn none_returned(amount: &Amount) -> bool {
    *amount == Amount::ZERO
}

/// A refund that failed at the processor. It never counts again.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Failure {
    key: String,
    amount: Amount,
    /// The balance transaction that took the money out. An earlier build did not keep it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    out: Option<String>,
    /// The balance transaction that took the money back. None only if an earlier build took nulls
    /// for proof that no money had moved.
    reversal: Option<String>,
    /// The billing revision that recorded it, which names the delivery.
    revision: u64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
enum Next {
    Renew,
    Downgrade(TierId),
    Cancel,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Subscription {
    tier: TierId,
    seats: u64,
    end: i64,
    next: Next,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stock {
    pub revision: u64,
    pub units: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Reload {
    pub amount: Amount,
    pub cap: Amount,
    pub spent: Amount,
    pub declines: u8,
    pub enabled: bool,
    pub pending: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct View {
    pub contract: String,
    pub account: AccountId,
    pub price_version: String,
    pub as_of_ms: i64,
    pub monthly: Amount,
    pub wallet: Amount,
    pub held: Amount,
    pub tier: Option<TierId>,
    pub seats: u64,
    pub members: u64,
    pub renew_at_ms: Option<i64>,
    pub cancel_at_end: bool,
    pub downgrade: Option<TierId>,
    pub burst_enabled: bool,
    pub review: bool,
    pub invoice_credit: Amount,
    pub liability: Amount,
    pub reload: Reload,
    pub quote: Option<Quote>,
    pub invoices: Vec<Invoice>,
    pub stock: Stock,
}

/// Stored in the same commit as the exact M1 adjustment and M5 plan.
/// Known keys and processor links survive cancellation and application restarts.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Billing {
    revision: u64,
    generation: u64,
    subscription: Option<Subscription>,
    invoice_credit: Amount,
    reload: Reload,
    month: String,
    orders: BTreeMap<String, Order>,
    commands: BTreeMap<String, (UserId, Action)>,
    deliveries: BTreeMap<String, Event>,
    refunds: BTreeMap<String, (String, String, Amount)>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    failures: BTreeMap<String, Failure>,
    boundaries: BTreeMap<String, i64>,
}

impl Billing {
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn stock(&self) -> Stock {
        let active = self.subscription.map_or(0, |s| s.seats);
        let mut units = active;
        for order in self
            .orders
            .values()
            .filter(|o| o.invoice.state == State::Pending)
        {
            match order.purchase {
                Purchase::Subscribe { seats, .. } => units = units.max(seats),
                Purchase::AddSeats { seats } => units = units.max(active + seats),
                _ => {}
            }
        }
        Stock {
            revision: self.revision,
            units,
        }
    }

    pub fn seat_limit(&self) -> Option<u64> {
        self.subscription
            .map(|s| s.seats)
            .or_else(|| (self.generation != 0).then_some(1))
    }

    fn review(&self) -> bool {
        self.orders
            .values()
            .any(|o| o.invoice.state == State::Review || o.unmatched())
            || self.has_open_refunds()
    }

    /// The part of an order that its review is about. None unless the order is one of the reasons.
    fn disputed(&self, order: &Order) -> Result<Option<Amount>, Error> {
        let Invoice {
            state, due, refund, ..
        } = order.invoice;
        let reviewed = state == State::Review;
        // A payment that bought nothing is in question as a whole.
        if reviewed && order.invoice.grant == Amount::ZERO {
            return Ok(Some(due));
        }
        // A return that was seen on the charge and the refunds named for it are the same money.
        let returned = order.returned().checked_sub(refund).ok_or(Error::Invalid)?;
        let mut amount = self.open_refunds(order)?.max(returned);
        if reviewed || order.payment.is_none() {
            amount = amount.checked_add(refund)?;
        }
        Ok((amount != Amount::ZERO).then_some(amount.min(due)))
    }

    /// Zero freezes spending immediately. The gateway materializes this field
    /// in the same commit, so admission never has to decode the invoice history.
    pub fn stop_at(&self) -> i64 {
        if self.review() {
            0
        } else {
            self.subscription.map_or(i64::MAX, |s| s.end)
        }
    }

    pub fn blocks_spend(&self, now_ms: i64) -> bool {
        now_ms >= self.stop_at()
    }

    fn plan_pending(&self) -> bool {
        self.orders
            .values()
            .any(|o| o.invoice.state == State::Pending && !o.purchase.wallet())
    }

    fn view(&self, ctx: &Context, quote: Option<Quote>) -> Result<View, Error> {
        let sub = self.subscription;
        let Balance {
            monthly,
            wallet,
            held,
            ..
        } = ctx.balance;
        let mut reload = self.reload.clone();
        if self.month != period(ctx.now_ms) {
            reload.spent = Amount::ZERO;
        }
        Ok(View {
            contract: "gannet.billing.v1".into(),
            account: ctx.account.clone(),
            price_version: PRICE_VERSION.into(),
            as_of_ms: ctx.now_ms,
            monthly,
            wallet,
            held,
            tier: sub.map(|s| s.tier),
            seats: self.seat_limit().unwrap_or(0),
            members: ctx.members,
            renew_at_ms: sub.map(|s| s.end),
            cancel_at_end: matches!(sub.map(|s| s.next), Some(Next::Cancel)),
            downgrade: sub.and_then(|s| match s.next {
                Next::Downgrade(tier) => Some(tier),
                _ => None,
            }),
            burst_enabled: ctx.burst_enabled,
            review: self.review(),
            invoice_credit: self.invoice_credit,
            liability: monthly
                .checked_add(wallet)?
                .checked_add(held)?
                .checked_add(self.invoice_credit)?,
            reload,
            quote,
            invoices: self
                .orders
                .values()
                .map(|order| {
                    Ok(Invoice {
                        disputed: self.disputed(order)?,
                        ..order.invoice.clone()
                    })
                })
                .collect::<Result<_, Error>>()?,
            stock: self.stock(),
        })
    }

    fn commit(&mut self, mut next: Self, ctx: &Context) -> Result<View, Error> {
        next.revision = self.revision.checked_add(1).ok_or(Error::Overflow)?;
        let view = next.view(ctx, None)?;
        *self = next;
        Ok(view)
    }

    pub fn owner(&mut self, ctx: &Context, input: Owner) -> Result<View, Error> {
        let Some(key) = input.action.key().map(str::to_owned) else {
            let quote = match input.action {
                Action::Quote { purchase } => Some(self.quote(ctx, purchase)?),
                _ => None,
            };
            return self.view(ctx, quote);
        };
        check_key(&key)?;
        if let Some((by, original)) = self.commands.get(&key) {
            if *by != input.by || *original != input.action {
                return Err(Error::Conflict);
            }
            return self.view(ctx, None);
        }
        if input.expected_revision.is_some_and(|r| r != self.revision)
            || self.orders.contains_key(&key)
        {
            return Err(Error::Conflict);
        }
        let mut next = self.clone();
        let mut ctx = ctx.clone();
        match &input.action {
            Action::Checkout {
                purchase,
                expected_due,
                expected_offset,
                expected_grant,
                expected_reclaim,
                ..
            } => {
                let quote = self.quote(&ctx, *purchase)?;
                // The bill follows from these four, so the owner confirms every
                // amount on the quote.
                if (quote.due, Some(quote.offset), quote.grant, quote.reclaim)
                    != (
                        *expected_due,
                        *expected_offset,
                        *expected_grant,
                        *expected_reclaim,
                    )
                {
                    return Err(Error::Conflict);
                }
                let normalized = match *purchase {
                    Purchase::Subscribe { tier, seats } => Purchase::Subscribe {
                        tier,
                        seats: seats.max(ctx.members),
                    },
                    other => other,
                };
                next.open(&ctx, &key, normalized, quote)?;
                if let Purchase::RemoveSeats { seats } = purchase {
                    ctx.balance.monthly = ctx
                        .balance
                        .monthly
                        .checked_sub(quote.reclaim)
                        .ok_or(Error::Review)?;
                    next.invoice_credit = self.invoice_credit.checked_add(quote.offset)?;
                    next.subscription.as_mut().ok_or(Error::Invalid)?.seats -= *seats;
                    next.generation += 1;
                    let invoice = &mut next.orders.get_mut(&key).ok_or(Error::Invalid)?.invoice;
                    invoice.state = State::Paid;
                    invoice.settled = true;
                }
            }
            Action::Cancel { .. } | Action::Downgrade { .. } => {
                if self.plan_pending() || ctx.balance.held != Amount::ZERO {
                    return Err(Error::ResolveHolds);
                }
                let sub = next
                    .subscription
                    .as_mut()
                    .filter(|s| s.end > ctx.now_ms)
                    .ok_or(Error::Invalid)?;
                sub.next = match &input.action {
                    Action::Downgrade { tier, .. } if *tier < sub.tier => Next::Downgrade(*tier),
                    Action::Cancel { .. } => Next::Cancel,
                    _ => return Err(Error::Invalid),
                };
            }
            Action::Configure { amount, cap, .. } => {
                wallet::grant(*amount)?;
                if cents(*cap)? < cents(*amount)? {
                    return Err(Error::Cap);
                }
                if self.reload.pending {
                    return Err(Error::Pending);
                }
                if self.review() || (self.generation != 0 && self.subscription.is_none()) {
                    return Err(Error::Review);
                }
                next.reload.amount = *amount;
                next.reload.cap = *cap;
                next.reload.enabled = true;
                next.reload.declines = 0;
            }
            Action::Disable { .. } => next.reload.enabled = false,
            Action::View | Action::Quote { .. } => unreachable!(),
        }
        next.commands.insert(key, (input.by, input.action));
        self.commit(next, &ctx)
    }

    /// Ends a checkout that reserved seats for `revision` and gave no answer. If it was not
    /// committed by now, moving past that revision refuses it for good, so its seats can go
    /// to someone else.
    pub fn close_checkout(&mut self, ctx: &Context, revision: u64) -> Result<View, Error> {
        if self.revision >= revision {
            return self.view(ctx, None);
        }
        // This account is older than the pool. Only a paired restore can explain that.
        if self.revision.checked_add(1) != Some(revision) {
            return Err(Error::Conflict);
        }
        self.commit(self.clone(), ctx)
    }

    fn open(
        &mut self,
        ctx: &Context,
        key: &str,
        purchase: Purchase,
        quote: Quote,
    ) -> Result<(), Error> {
        if self.orders.contains_key(key) || self.commands.contains_key(key) {
            return Err(Error::Conflict);
        }
        let invoice = Invoice {
            key: key.to_owned(),
            kind: purchase.kind().into(),
            state: State::Pending,
            due: quote.due,
            grant: Amount::ZERO,
            refund: Amount::ZERO,
            settled: false,
            disputed: None,
        };
        self.orders.insert(
            key.to_owned(),
            Order {
                invoice,
                purchase,
                quote,
                expires: ctx.now_ms.checked_add(CHECKOUT_MS).ok_or(Error::Overflow)?,
                stripe: None,
                payment: None,
                settlement: None,
                generation: self.generation,
                processor_returned: Amount::ZERO,
                refunds_seen: BTreeMap::new(),
                undecided: false,
            },
        );
        Ok(())
    }
}
