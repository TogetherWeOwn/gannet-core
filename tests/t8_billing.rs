#![allow(clippy::unwrap_used)]

use gannet_core::access::UserId;
use gannet_core::billing::{
    Action, Billing, ChargeRead, Context, Error, Event, Names, Notification, Owner, Proof,
    Purchase, Quote, RefundSeen, Returns, State, StripeLink, TERM_MS, View, wallet,
};
use gannet_core::catalog::PRICE_VERSION;
use gannet_core::money::{Amount, Total};
use gannet_core::plan::TierId::{self, *};
use gannet_core::receipt::{AccountId, Balance};
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn money(cents: u64) -> Amount {
    Amount::from_pico(cents * 10_000_000_000).unwrap()
}

fn total(cents: u64) -> Total {
    money(cents).into()
}

const NOTHING: Returns = Returns {
    total: Amount::ZERO,
    recorded: Amount::ZERO,
    failed: 0,
};

#[derive(Clone)]
struct Account {
    book: Billing,
    ctx: Context,
}

impl Account {
    fn new() -> Self {
        Self {
            book: Billing::default(),
            ctx: Context {
                account: AccountId::parse("acct_fixture").unwrap(),
                members: 1,
                now_ms: 1_797_552_000_000 - TERM_MS / 2,
                burst_enabled: false,
                balance: Balance::default(),
                wallet_debit: 0,
            },
        }
    }

    fn save(&mut self, view: &View) {
        self.ctx.balance = Balance {
            monthly: view.monthly,
            wallet: view.wallet,
            held: view.held,
            spendable: view.monthly.checked_add(view.wallet).unwrap(),
        };
        self.ctx.burst_enabled = view.burst_enabled;
        // Every operation must work as the first one after a restart.
        self.book = serde_json::from_slice(&serde_json::to_vec(&self.book).unwrap()).unwrap();
    }

    fn owner(&mut self, action: Action) -> Result<View, Error> {
        let v = self.book.owner(
            &self.ctx,
            Owner {
                action,
                by: UserId::parse("owner").unwrap(),
                generation: "0".into(),
                expected_revision: None,
                clock_ms: None,
            },
        )?;
        self.save(&v);
        Ok(v)
    }

    fn event(&mut self, delivery: &str, event: Event) -> Result<View, Error> {
        self.deliver(None, delivery, event)
    }

    fn deliver(
        &mut self,
        link: Option<&StripeLink>,
        delivery: &str,
        event: Event,
    ) -> Result<View, Error> {
        let returned = match &event {
            Event::Refund { amount, .. } => *amount,
            _ if link.is_none() => Amount::ZERO,
            _ => {
                let refunds = self.book.report().unwrap().refunds;
                refunds.to_string().parse().unwrap()
            }
        };
        self.observe(link, delivery, event, returned)
    }

    fn observe(
        &mut self,
        link: Option<&StripeLink>,
        delivery: &str,
        event: Event,
        returned: Amount,
    ) -> Result<View, Error> {
        let read = link.map(|link| self.read(link, returned, None));
        self.apply(link, delivery, event, read)
    }

    /// A read of the charge that starts now, with the complete list of its refunds or none.
    fn read(
        &self,
        link: &StripeLink,
        returned: Amount,
        refunds: Option<&[(&str, RefundSeen)]>,
    ) -> ChargeRead {
        let list = refunds.unwrap_or_default();
        let proof = |seen: &RefundSeen| Proof {
            out: seen.out.clone(),
            back: seen.back.clone(),
            ..Proof::default()
        };
        ChargeRead {
            since: self.book.stripe_returns(&link.key).unwrap_or(NOTHING),
            returned,
            refunds: list
                .iter()
                .map(|(id, seen)| (id.to_string(), seen.clone()))
                .collect(),
            complete: refunds.is_some(),
            // Each listed name is proven unless a test says otherwise.
            proven: list
                .iter()
                .map(|(id, seen)| (id.to_string(), proof(seen)))
                .collect(),
        }
    }

    /// Everything stored except what notices said about refunds that nothing has explained yet,
    /// and the revisions that stored it.
    fn books(&self) -> Value {
        let mut book = serde_json::to_value(&self.book).unwrap();
        book["revision"] = Value::Null;
        for order in book["orders"].as_object_mut().unwrap().values_mut() {
            order.as_object_mut().unwrap().remove("refunds_seen");
        }
        book
    }

    fn apply(
        &mut self,
        link: Option<&StripeLink>,
        delivery: &str,
        event: Event,
        read: Option<ChargeRead>,
    ) -> Result<View, Error> {
        let before = serde_json::to_vec(&self.book).unwrap();
        let input = Notification {
            delivery: delivery.into(),
            event,
            clock_ms: None,
            account: self.ctx.account.clone(),
            currency: "USD".into(),
            price_version: PRICE_VERSION.into(),
        };
        let result = match link.zip(read) {
            Some((link, read)) => self.book.notify_stripe(&self.ctx, link, Some(input), &read),
            None => self.book.notify(&self.ctx, input).map(|view| (view, None)),
        };
        let (view, refused) = result.inspect_err(|_| {
            assert_eq!(before, serde_json::to_vec(&self.book).unwrap());
        })?;
        self.save(&view);
        refused.map_or(Ok(view), Err)
    }

    fn register(&mut self, link: &StripeLink) -> Result<View, Error> {
        let before = serde_json::to_vec(&self.book).unwrap();
        let result = self.book.register_stripe(&self.ctx, link.clone());
        match &result {
            Ok(view) => self.save(view),
            Err(_) => assert_eq!(before, serde_json::to_vec(&self.book).unwrap()),
        }
        result
    }

    fn checkout(
        &mut self,
        key: &str,
        purchase: Purchase,
        due: u64,
        grant: u64,
        reclaim: u64,
    ) -> View {
        let quote = Quote {
            due: money(due),
            grant: money(grant),
            reclaim: money(reclaim),
            ..Quote::default()
        };
        self.confirm(key, purchase, quote).unwrap()
    }

    fn confirm(&mut self, key: &str, purchase: Purchase, quote: Quote) -> Result<View, Error> {
        self.owner(Action::Checkout {
            key: key.into(),
            purchase,
            expected_due: quote.due,
            expected_offset: Some(quote.offset),
            expected_grant: quote.grant,
            expected_reclaim: quote.reclaim,
        })
    }

    fn quote(&mut self, purchase: Purchase) -> Quote {
        self.owner(Action::Quote { purchase })
            .unwrap()
            .quote
            .unwrap()
    }

    fn pay(&mut self, key: &str, amount: u64, fee: u64) -> View {
        self.event(key, paid(key, amount, fee)).unwrap()
    }

    fn start(&mut self, tier: TierId, seats: u64, due: u64, grant: u64) -> View {
        self.checkout("inv1", Purchase::Subscribe { tier, seats }, due, grant, 0);
        self.pay("inv1", due, 88)
    }
}

fn paid(key: &str, amount: u64, fee: u64) -> Event {
    Event::Paid {
        key: key.into(),
        payment: format!("pay_{key}"),
        amount: money(amount),
        fee: money(fee),
        settled: true,
    }
}

fn refund(key: &str, amount: u64) -> Event {
    Event::Refund {
        key: key.into(),
        payment: format!("pay_{key}"),
        refund: "reversal".into(),
        amount: money(amount),
    }
}

#[test]
fn web_quote_is_the_ledger_quote_and_only_success_replaces_the_cycle() {
    let mut a = Account::new();
    a.ctx.balance.wallet = money(1500);
    a.start(Usd20, 1, 2000, 2000);
    a.ctx.now_ms += TERM_MS / 2;
    a.ctx.balance.monthly = money(500);
    let purchase = Purchase::Upgrade { tier: Usd100 };
    a.ctx.balance.held = money(100);
    assert_eq!(
        a.owner(Action::Quote { purchase }).unwrap_err(),
        Error::ResolveHolds
    );
    a.ctx.balance.held = Amount::ZERO;
    let shown = a.owner(Action::Quote { purchase }).unwrap();
    let example: serde_json::Value =
        serde_json::from_str(include_str!("billing/owner.json")).unwrap();
    assert_eq!(serde_json::to_value(&shown).unwrap(), example);
    let quote = shown.quote.unwrap();
    a.confirm("failed", purchase, quote).unwrap();
    let failed = a
        .event(
            "decline",
            Event::Failed {
                key: "failed".into(),
            },
        )
        .unwrap();
    assert_eq!((failed.monthly, failed.tier), (money(500), Some(Usd20)));
    a.confirm("upgrade", purchase, quote).unwrap();
    let upgraded = a.pay("upgrade", 9500, 306);
    assert_eq!(
        (upgraded.monthly, upgraded.wallet),
        (money(10500), money(1500))
    );
    let scheduled = a
        .owner(Action::Downgrade {
            key: "lower".into(),
            tier: Usd20,
        })
        .unwrap();
    assert_eq!(scheduled.tier, Some(Usd100));
    a.ctx.now_ms += TERM_MS;
    let boundary = Event::Boundary {
        key: "renew".into(),
        end_ms: a.ctx.now_ms,
    };
    assert_eq!(
        a.event("renewal", boundary.clone()).unwrap().monthly,
        Amount::ZERO
    );
    let renewed = a.pay("renew", 2000, 88);
    assert_eq!((renewed.tier, renewed.monthly), (Some(Usd20), money(2000)));
    assert_eq!(
        a.event("redelivery", boundary).unwrap().monthly,
        money(2000)
    );
    a.ctx.now_ms += TERM_MS * 4 / 5;
    a.ctx.balance.monthly = money(1800);
    assert_eq!(
        a.owner(Action::Quote { purchase })
            .unwrap()
            .quote
            .unwrap()
            .due,
        money(9600)
    );
}

#[test]
fn pooled_seats_and_future_credit_reclaim_entitlement_once() {
    let mut a = Account::new();
    a.ctx.members = 5;
    assert_eq!(a.start(Usd20, 1, 10000, 10000).seats, 5);
    let purchase = Purchase::RemoveSeats { seats: 1 };
    assert_eq!(
        a.owner(Action::Quote { purchase }).unwrap_err(),
        Error::Membership
    );
    let mut b = Account::new();
    b.start(Usd100, 2, 20000, 21000);
    b.ctx.now_ms += TERM_MS / 2;
    let quote = b.quote(purchase);
    assert_eq!((quote.offset, quote.reclaim), (money(5000), money(5250)));
    for _ in 0..2 {
        let v = b.confirm("remove", purchase, quote).unwrap();
        assert_eq!(
            (v.monthly, v.invoice_credit, v.seats),
            (money(15750), money(5000), 1)
        );
    }
    b.ctx.now_ms += TERM_MS / 2;
    b.event(
        "boundary",
        Event::Boundary {
            key: "next".into(),
            end_ms: b.ctx.now_ms,
        },
    )
    .unwrap();
    let v = b.pay("next", 5000, 175);
    assert_eq!((v.monthly, v.invoice_credit), (money(10500), Amount::ZERO));
}

#[test]
fn schedule_is_per_purchase_and_fractional_cents_survive() {
    for (cash, grant) in [
        (15, 15),
        (200, 204),
        (500, 537),
        (1000, 1115),
        (2000, 2310),
        (5000, 6045),
        (10000, 12500),
    ] {
        assert_eq!(wallet::grant(money(cash * 100)), Ok(money(grant * 100)));
    }
    assert_eq!(wallet::grant(money(19999)), Ok(money(19999)));
    assert_eq!(
        wallet::grant(money(20001)).unwrap().to_string(),
        "204.010200000000"
    );
    assert_eq!(wallet::grant(money(1000001)), Err(Error::Invalid));
    assert_eq!(
        wallet::grant(Amount::from_pico(1).unwrap()),
        Err(Error::Invalid)
    );
    let mut a = Account::new();
    let purchase = Purchase::Subscribe {
        tier: Usd2000,
        seats: u64::MAX,
    };
    assert_eq!(
        a.owner(Action::Quote { purchase }).unwrap_err(),
        Error::Overflow
    );
}

#[test]
fn payment_and_refund_links_are_unique_in_either_order() {
    for early in [false, true] {
        let mut a = Account::new();
        let purchase = Purchase::Topup {
            amount: money(20000),
        };
        a.checkout("a", purchase, 20000, 20400, 0);
        if early {
            let v = a.event("first", refund("a", 20000)).unwrap();
            assert!(v.review);
            assert_eq!(a.book.report().unwrap().suspense_pico, -200_000_000_000_000);
        }
        let v = a.pay("a", 20000, 610);
        assert_eq!(v.wallet, money(if early { 0 } else { 20400 }));
        let reversed = a.event("second", refund("a", 20000)).unwrap();
        assert_eq!(reversed.wallet, Amount::ZERO);
        assert_eq!(reversed.invoices[0].state, State::Refunded);
        assert_eq!(
            a.event("again", paid("a", 20000, 610)).unwrap().wallet,
            Amount::ZERO
        );
        let totals = a.book.report().unwrap();
        assert_eq!(
            (totals.gross, totals.fees, totals.refunds),
            (total(20000), total(610), total(20000))
        );
        assert_eq!(totals.net_pico, -6_100_000_000_000);
        a.checkout("b", purchase, 20000, 20400, 0);
        let mut wrong = paid("b", 20000, 610);
        if let Event::Paid { payment, .. } = &mut wrong {
            *payment = "pay_a".into();
        }
        assert_eq!(a.event("mismatch", wrong).unwrap_err(), Error::Conflict);
        assert_eq!(
            a.event("second", refund("a", 100)).unwrap_err(),
            Error::Conflict
        );
    }
}

#[test]
fn expired_and_consumed_payments_are_held_for_review() {
    let mut a = Account::new();
    a.checkout(
        "late",
        Purchase::Subscribe {
            tier: Usd100,
            seats: 1,
        },
        10000,
        10500,
        0,
    );
    a.ctx.now_ms += 1_800_000;
    let late = a.pay("late", 10000, 320);
    assert!(late.review && late.tier.is_none() && late.stock.units == 0);
    assert_eq!(a.book.report().unwrap().suspense_pico, 100_000_000_000_000);
    let mut b = Account::new();
    b.checkout(
        "a",
        Purchase::Topup {
            amount: money(20000),
        },
        20000,
        20400,
        0,
    );
    b.pay("a", 20000, 610);
    b.ctx.balance.wallet = money(400);
    b.ctx.wallet_debit = 9;
    let v = b.event("partial", refund("a", 5000)).unwrap();
    assert!(v.review && b.book.blocks_spend(b.ctx.now_ms));
    assert_eq!(v.wallet, money(400));
    assert_eq!(b.book.report().unwrap().suspense_pico, -50_000_000_000_000);
}

#[test]
fn reload_uses_strict_threshold_serial_attempts_and_a_calendar_month_cap() {
    for (amount, threshold) in [(1500, 500), (20000, 2000)] {
        let mut a = Account::new();
        let trigger = |s: &str| Event::Trigger { key: s.to_owned() };
        assert_eq!(a.event("off", trigger("a")).unwrap_err(), Error::Disabled);
        a.owner(Action::Configure {
            key: "on".into(),
            amount: money(amount),
            cap: money(2 * amount),
        })
        .unwrap();
        a.ctx.balance.wallet = money(threshold);
        assert_eq!(
            a.event("equal", trigger("a")).unwrap_err(),
            Error::Threshold
        );
        for key in ["a", "b"] {
            a.ctx.balance.wallet = money(threshold - 1);
            a.event(&format!("start_{key}"), trigger(key)).unwrap();
            assert_eq!(
                a.event("busy", trigger("other")).unwrap_err(),
                Error::Pending
            );
            a.pay(key, amount, 74);
            let duplicate = a
                .event(&format!("duplicate_{key}"), paid(key, amount, 74))
                .unwrap();
            assert_eq!(
                duplicate.wallet,
                money(threshold - 1 + if amount == 1500 { 1500 } else { 20400 })
            );
        }
        a.ctx.balance.wallet = Amount::ZERO;
        assert_eq!(a.event("limit", trigger("c")).unwrap_err(), Error::Cap);
        a.ctx.now_ms += 32 * 86_400_000;
        for (i, key) in ["c", "d", "e"].into_iter().enumerate() {
            a.event(&format!("start_{key}"), trigger(key)).unwrap();
            let failed = Event::Failed { key: key.into() };
            a.event(key, failed.clone()).unwrap();
            let replay = a.event(&format!("replay_{key}"), failed).unwrap();
            assert_eq!(replay.reload.declines as usize, i + 1);
            assert_eq!(replay.reload.spent, Amount::ZERO);
        }
        assert_eq!(a.event("stop", trigger("f")).unwrap_err(), Error::Disabled);
    }
}

fn stripe_topup(key: &str) -> StripeLink {
    StripeLink {
        sandbox: "acct_test".into(),
        account: AccountId::parse("acct_fixture").unwrap(),
        key: key.into(),
        customer: "cus_fixture".into(),
        checkout: format!("cs_test_{key}"),
        invoice: format!("in_{key}"),
        line: format!("il_{key}"),
        intent: format!("pi_{key}"),
        charge: format!("ch_{key}"),
        subscription: None,
        price: None,
        tier: None,
        quantity: 1,
        amount: money(20000),
    }
}

fn payment(link: &StripeLink, fee: u64, settled: bool) -> Event {
    Event::Paid {
        key: link.key.clone(),
        payment: link.intent.clone(),
        amount: link.amount,
        fee: money(fee),
        settled,
    }
}

#[test]
fn stripe_reopens_one_order_across_checkout_payment_settlement_and_refund() {
    let mut a = Account::new();
    let link = stripe_topup("wallet");
    a.checkout(
        "wallet",
        Purchase::Topup {
            amount: money(20000),
        },
        20000,
        20400,
        0,
    );
    assert!(!a.book.has_stripe_links());
    let paid = payment(&link, 610, false);
    assert_eq!(
        a.deliver(Some(&link), "evt_paid", paid.clone())
            .unwrap_err(),
        Error::Conflict
    );
    let registration = a.register(&link).unwrap();
    assert_eq!(a.register(&link).unwrap().stock, registration.stock);
    assert_eq!(a.book.stripe_link_count(), 1);
    let checkout = a
        .deliver(
            Some(&link),
            "evt_checkout",
            Event::Pending {
                key: link.key.clone(),
            },
        )
        .unwrap();
    assert_eq!((checkout.wallet, checkout.liability), (money(0), money(0)));
    assert_eq!(
        a.event("evt_paid", paid.clone()).unwrap_err(),
        Error::Conflict
    );
    let first = a.deliver(Some(&link), "evt_paid", paid.clone()).unwrap();
    let retry = a.deliver(Some(&link), "evt_paid", paid.clone()).unwrap();
    assert_eq!(first.stock, retry.stock);
    assert_eq!(retry.wallet, money(20400));
    assert_eq!(a.book.report().unwrap().pending_net, total(19390));
    let available = payment(&link, 610, true);
    let repeated = a
        .deliver(Some(&link), "evt_paid", available.clone())
        .unwrap();
    assert_eq!(repeated.stock, first.stock);
    assert!(!repeated.invoices[0].settled);
    assert_eq!(
        a.deliver(Some(&link), "evt_paid", payment(&link, 611, true))
            .unwrap_err(),
        Error::Conflict
    );
    a.deliver(Some(&link), "evt_available", available).unwrap();
    let stale = a.deliver(Some(&link), "evt_late", paid.clone()).unwrap();
    assert!(stale.invoices[0].settled);
    assert_eq!(
        (stale.wallet, stale.liability),
        (money(20400), money(20400))
    );
    let report = a.book.report().unwrap();
    assert_eq!(
        (report.gross, report.fees, report.pending_net),
        (total(20000), total(610), total(0))
    );
    let refund = Event::Refund {
        key: link.key.clone(),
        payment: link.intent.clone(),
        refund: "re_return".into(),
        amount: link.amount,
    };
    for delivery in ["evt_refund1", "evt_refund2"] {
        let v = a.deliver(Some(&link), delivery, refund.clone()).unwrap();
        assert_eq!((v.wallet, v.liability), (money(0), money(0)));
    }
    let final_view = a.deliver(Some(&link), "evt_last", paid).unwrap();
    assert_eq!(final_view.invoices[0].state, State::Refunded);
    assert_eq!(final_view.wallet, money(0));
    assert_eq!(a.book.report().unwrap().net_pico, -6_100_000_000_000);
    assert_eq!(a.register(&link).unwrap().stock, final_view.stock);
}

#[test]
fn stripe_rejects_rebinding_and_other_routes_cannot_claim_its_intent() {
    let mut a = Account::new();
    let link = stripe_topup("first");
    let other = stripe_topup("second");
    for key in ["first", "second"] {
        a.checkout(
            key,
            Purchase::Topup {
                amount: money(20000),
            },
            20000,
            20400,
            0,
        );
    }
    a.register(&link).unwrap();
    let wrong = StripeLink {
        invoice: "in_changed".into(),
        ..link.clone()
    };
    assert_eq!(a.register(&wrong).unwrap_err(), Error::Conflict);
    assert_eq!(
        a.deliver(Some(&wrong), "evt_wrong", payment(&link, 610, false))
            .unwrap_err(),
        Error::Conflict
    );
    assert_eq!(
        a.deliver(Some(&link), "evt_wrong", payment(&other, 610, false))
            .unwrap_err(),
        Error::Conflict
    );
    assert_eq!(
        a.deliver(Some(&link), "evt_wrong", paid("first", 20000, 610))
            .unwrap_err(),
        Error::Conflict
    );
    let mut reject = |edit: fn(&mut StripeLink, &StripeLink)| {
        let mut changed = other.clone();
        edit(&mut changed, &link);
        assert_eq!(a.register(&changed).unwrap_err(), Error::Conflict);
    };
    reject(|b, a| b.checkout.clone_from(&a.checkout));
    reject(|b, a| b.invoice.clone_from(&a.invoice));
    reject(|b, a| b.line.clone_from(&a.line));
    reject(|b, a| b.intent.clone_from(&a.intent));
    reject(|b, a| b.charge.clone_from(&a.charge));
    reject(|b, _| b.customer = "cus_other".into());
    reject(|b, _| b.sandbox = "acct_changed".into());
    reject(|b, _| b.account = AccountId::parse("another").unwrap());
    reject(|b, _| b.quantity = 2);
    reject(|b, _| b.amount = money(1));
    let collision = StripeLink {
        intent: link.intent.clone(),
        ..other.clone()
    };
    assert_eq!(
        a.event("collision", payment(&collision, 610, true))
            .unwrap_err(),
        Error::Conflict
    );
    assert_eq!(a.book.report().unwrap().gross, total(0));
    assert_eq!(a.register(&other).unwrap().wallet, money(0));
}

#[test]
fn stripe_rejects_wrong_plan_or_quantity_and_late_seat_stays_in_review() {
    let mut a = Account::new();
    a.ctx.members = 2;
    a.checkout(
        "seats",
        Purchase::Subscribe {
            tier: Usd100,
            seats: 1,
        },
        20000,
        21000,
        0,
    );
    let link = StripeLink {
        tier: Some(Usd100),
        price: Some("price_team".into()),
        quantity: 2,
        subscription: Some("sub_team".into()),
        ..stripe_topup("seats")
    };
    let mut reject = |edit: fn(&mut StripeLink)| {
        let mut changed = link.clone();
        edit(&mut changed);
        assert!(a.register(&changed).is_err());
    };
    reject(|s| s.tier = Some(Usd20));
    reject(|s| s.quantity = 1);
    reject(|s| s.price = None);
    reject(|s| s.checkout = "cs_live_forbidden".into());
    reject(|s| s.line.clear());
    a.register(&link).unwrap();
    a.ctx.now_ms += 1_800_000;
    for delivery in ["evt_late1", "evt_late2"] {
        let late = a
            .deliver(Some(&link), delivery, payment(&link, 610, true))
            .unwrap();
        assert!(late.review && late.tier.is_none());
        assert_eq!((late.stock.units, late.monthly), (0, money(0)));
    }
    assert_eq!(a.book.report().unwrap().suspense_pico, 200_000_000_000_000);
}

#[test]
fn stripe_addition_must_reference_the_paid_subscription_and_grants_once() {
    let mut a = Account::new();
    let subscription = StripeLink {
        tier: Some(Usd100),
        price: Some("price_team".into()),
        subscription: Some("sub_team".into()),
        amount: money(10000),
        ..stripe_topup("first")
    };
    a.checkout(
        "first",
        Purchase::Subscribe {
            tier: Usd100,
            seats: 1,
        },
        10000,
        10500,
        0,
    );
    a.register(&subscription).unwrap();
    a.deliver(
        Some(&subscription),
        "evt_first",
        payment(&subscription, 320, true),
    )
    .unwrap();
    a.ctx.now_ms += TERM_MS / 2;
    a.checkout("second", Purchase::AddSeats { seats: 1 }, 5000, 5250, 0);
    let mut addon = StripeLink {
        tier: subscription.tier,
        price: subscription.price,
        subscription: Some("sub_unrelated".into()),
        amount: money(5000),
        ..stripe_topup("second")
    };
    assert_eq!(a.register(&addon).unwrap_err(), Error::Conflict);
    addon.subscription = subscription.subscription;
    a.register(&addon).unwrap();
    assert_eq!(a.book.stripe_purchase("second").unwrap().1, Some(2));
    for delivery in ["evt_add", "evt_add_again"] {
        let v = a
            .deliver(Some(&addon), delivery, payment(&addon, 175, true))
            .unwrap();
        assert_eq!((v.monthly, v.seats, v.stock.units), (money(15750), 2, 2));
    }
    assert_eq!(a.book.stripe_purchase("second").unwrap().1, None);
    assert_eq!(a.book.report().unwrap().gross, total(15000));
}

#[test]
fn stripe_refund_total_is_rechecked_in_the_writer() {
    let mut a = Account::new();
    let link = stripe_topup("wallet");
    a.checkout(
        "wallet",
        Purchase::Topup {
            amount: money(20000),
        },
        20000,
        20400,
        0,
    );
    a.register(&link).unwrap();
    let paid = payment(&link, 610, true);
    assert_eq!(
        a.observe(Some(&link), "evt_paid", paid.clone(), money(10000))
            .unwrap_err(),
        Error::Conflict
    );
    let refund = |id: &str| Event::Refund {
        key: link.key.clone(),
        payment: link.intent.clone(),
        refund: id.to_owned(),
        amount: money(10000),
    };
    for id in ["evt_a", "evt_retry"] {
        a.observe(Some(&link), id, refund("re_a"), money(10000))
            .unwrap();
    }
    assert_eq!(
        a.observe(Some(&link), "evt_b", refund("re_b"), money(10000))
            .unwrap_err(),
        Error::Conflict
    );
    assert_eq!(a.book.report().unwrap().refunds, total(10000));
    assert_eq!(
        a.observe(Some(&link), "evt_paid", paid.clone(), money(0))
            .unwrap_err(),
        Error::Conflict
    );
    a.observe(Some(&link), "evt_b", refund("re_b"), money(20000))
        .unwrap();
    let view = a
        .observe(Some(&link), "evt_paid", paid, money(20000))
        .unwrap();
    assert_eq!(view.invoices[0].state, State::Refunded);
    assert_eq!((view.wallet, view.liability), (money(0), money(0)));
    assert_eq!(a.book.report().unwrap().net_pico, -6_100_000_000_000);
}

#[test]
fn a_confirmed_removal_records_exactly_the_credit_that_was_shown() {
    let mut a = Account::new();
    a.start(Usd100, 2, 20000, 21000);
    let end = a.ctx.now_ms + TERM_MS;
    let purchase = Purchase::RemoveSeats { seats: 1 };
    a.ctx.now_ms = end - 1_296_264_000;
    let shown = a.quote(purchase);
    assert_eq!((shown.offset, shown.reclaim), (money(5001), money(5252)));

    a.ctx.now_ms = end - 1_296_254_000;
    let before = serde_json::to_vec(&a.book).unwrap();
    assert_eq!(
        a.confirm("remove", purchase, shown).unwrap_err(),
        Error::Conflict
    );
    assert_eq!(serde_json::to_vec(&a.book).unwrap(), before);

    let fresh = a.quote(purchase);
    assert_eq!((fresh.offset, fresh.reclaim), (money(5000), money(5252)));
    let done = a.confirm("remove", purchase, fresh).unwrap();
    assert_eq!((done.invoice_credit, done.seats), (fresh.offset, 1));
    // A retry of the same confirmation stays valid after the amounts move on.
    a.ctx.now_ms = end - 1_000_000_000;
    let retry = a.confirm("remove", purchase, fresh).unwrap();
    assert_eq!(
        (retry.invoice_credit, retry.seats, retry.stock),
        (fresh.offset, 1, done.stock)
    );
    assert_eq!(
        a.confirm("remove", purchase, shown).unwrap_err(),
        Error::Conflict
    );
}

#[test]
fn every_purchase_requires_each_confirmed_amount() {
    let cent = money(1);
    let edits: [fn(&mut Quote, Amount); 4] = [
        |q, c| q.due = q.due.checked_add(c).unwrap(),
        |q, c| q.offset = q.offset.checked_add(c).unwrap(),
        |q, c| q.grant = q.grant.checked_add(c).unwrap(),
        |q, c| q.reclaim = q.reclaim.checked_add(c).unwrap(),
    ];
    let subscribed = || {
        let mut a = Account::new();
        a.start(Usd100, 2, 20000, 21000);
        a.ctx.now_ms += TERM_MS / 2;
        a
    };
    // Cancel after a removal, so the next subscription spends the $50 credit.
    let mut returning = subscribed();
    let removal = Purchase::RemoveSeats { seats: 1 };
    let quote = returning.quote(removal);
    returning.confirm("remove", removal, quote).unwrap();
    returning
        .owner(Action::Cancel {
            key: "cancel".into(),
        })
        .unwrap();
    returning.ctx.now_ms += TERM_MS / 2;
    let end_ms = returning.ctx.now_ms;
    returning
        .event(
            "ended",
            Event::Boundary {
                key: "end".into(),
                end_ms,
            },
        )
        .unwrap();
    for (mut a, purchase, offset) in [
        (
            returning,
            Purchase::Subscribe {
                tier: Usd100,
                seats: 1,
            },
            5000,
        ),
        (subscribed(), Purchase::AddSeats { seats: 1 }, 0),
        (subscribed(), removal, 5000),
        (subscribed(), Purchase::Upgrade { tier: Usd250 }, 10000),
        (
            subscribed(),
            Purchase::Topup {
                amount: money(20000),
            },
            0,
        ),
    ] {
        let quote = a.quote(purchase);
        assert_eq!(quote.offset, money(offset), "{purchase:?}");
        let before = serde_json::to_vec(&a.book).unwrap();
        for edit in edits {
            let mut changed = quote;
            edit(&mut changed, cent);
            assert_eq!(
                a.confirm("buy", purchase, changed).unwrap_err(),
                Error::Conflict
            );
        }
        assert_eq!(serde_json::to_vec(&a.book).unwrap(), before);
        a.confirm("buy", purchase, quote).unwrap();
    }
}

#[test]
fn a_client_that_omits_the_credit_must_quote_again() {
    let mut a = Account::new();
    a.start(Usd100, 2, 20000, 21000);
    a.ctx.now_ms += TERM_MS / 2;
    let stale: Action = serde_json::from_value(serde_json::json!({
        "op": "checkout", "key": "remove", "purchase": {"kind": "remove_seats", "seats": 1},
        "expected_due": money(0), "expected_grant": money(0), "expected_reclaim": money(5250)
    }))
    .unwrap();
    let before = serde_json::to_vec(&a.book).unwrap();
    assert_eq!(a.owner(stale.clone()).unwrap_err(), Error::Conflict);
    assert_eq!(serde_json::to_vec(&a.book).unwrap(), before);
    let purchase = Purchase::RemoveSeats { seats: 1 };
    let quote = a.quote(purchase);
    let done = a.confirm("remove", purchase, quote).unwrap();

    // A checkout recorded before the credit was confirmed still answers its own retry.
    let mut stored = serde_json::to_value(&a.book).unwrap();
    stored["commands"]["remove"][1]
        .as_object_mut()
        .unwrap()
        .remove("expected_offset")
        .unwrap();
    a.book = serde_json::from_value(stored).unwrap();
    let retry = a.owner(stale).unwrap();
    assert_eq!(
        (retry.stock, retry.invoice_credit),
        (done.stock, money(5000))
    );
}

#[test]
fn an_unpaid_addition_returns_its_seat_once_and_a_late_payment_waits_for_review() {
    let mut a = Account::new();
    let first = StripeLink {
        tier: Some(Usd100),
        price: Some("price_team".into()),
        subscription: Some("sub_team".into()),
        amount: money(10000),
        ..stripe_topup("first")
    };
    let subscribe = Purchase::Subscribe {
        tier: Usd100,
        seats: 1,
    };
    a.checkout("first", subscribe, 10000, 10500, 0);
    a.register(&first).unwrap();
    assert_eq!(a.book.stripe_unpaid("first"), Some((Usd100, 0)));
    a.deliver(Some(&first), "evt_first", payment(&first, 320, true))
        .unwrap();
    assert_eq!(a.book.stripe_unpaid("first"), None);
    a.ctx.now_ms += TERM_MS / 2;
    a.checkout("add", Purchase::AddSeats { seats: 1 }, 5000, 5250, 0);
    let addition = StripeLink {
        tier: first.tier,
        price: first.price.clone(),
        subscription: first.subscription.clone(),
        amount: money(5000),
        ..stripe_topup("add")
    };
    a.register(&addition).unwrap();
    assert_eq!(a.book.stripe_unpaid("add"), Some((Usd100, 1)));
    let upgrade = Purchase::Upgrade { tier: Usd250 };
    // The checkout window passes many times over. Time alone returns nothing.
    for _ in 0..5 {
        a.ctx.now_ms += 1_800_000;
        assert_eq!(a.owner(Action::View).unwrap().stock.units, 2);
        assert_eq!(
            a.owner(Action::Quote { purchase: upgrade }).unwrap_err(),
            Error::Pending
        );
    }
    let failed = Event::Failed { key: "add".into() };
    for delivery in ["evt_expired", "evt_expired", "evt_voided"] {
        let v = a
            .deliver(Some(&addition), delivery, failed.clone())
            .unwrap();
        assert_eq!((v.stock.units, v.seats, v.review), (1, 1, false));
    }
    let quote = a.quote(upgrade);
    a.confirm("up", upgrade, quote).unwrap();
    a.pay("up", quote.due.pico() / 10_000_000_000, 500);
    // The subscription now belongs to the upgrade. The late payment must still be recorded.
    assert_eq!(a.book.stripe_purchase("add").unwrap().1, None);
    for delivery in ["evt_late", "evt_late", "evt_later"] {
        let v = a
            .deliver(Some(&addition), delivery, payment(&addition, 175, true))
            .unwrap();
        assert_eq!((v.stock.units, v.seats, v.review), (1, 1, true));
        assert_eq!(v.monthly, quote.grant);
    }
    assert_eq!(a.book.report().unwrap().suspense_pico, 50_000_000_000_000);
}

#[test]
fn an_order_with_settled_money_cannot_close_as_unpaid() {
    let mut a = Account::new();
    let link = StripeLink {
        tier: Some(Usd100),
        price: Some("price_team".into()),
        subscription: Some("sub_team".into()),
        amount: money(10000),
        ..stripe_topup("seat")
    };
    let subscribe = Purchase::Subscribe {
        tier: Usd100,
        seats: 1,
    };
    a.checkout("seat", subscribe, 10000, 10500, 0);
    a.register(&link).unwrap();
    let settled = Event::Settled {
        key: "seat".into(),
        payment: link.intent.clone(),
        net: money(9680),
    };
    a.deliver(Some(&link), "evt_settled", settled).unwrap();
    let failed = Event::Failed { key: "seat".into() };
    assert_eq!(
        a.deliver(Some(&link), "evt_expired", failed).unwrap_err(),
        Error::Conflict
    );
    let v = a
        .deliver(Some(&link), "evt_paid", payment(&link, 320, true))
        .unwrap();
    assert_eq!((v.stock.units, v.monthly), (1, money(10500)));
}

fn returned(link: &StripeLink, refund: &str, cents: u64) -> Event {
    Event::Refund {
        key: link.key.clone(),
        payment: link.intent.clone(),
        refund: refund.into(),
        amount: money(cents),
    }
}

fn wallet_order(a: &mut Account, key: &str) -> StripeLink {
    let link = stripe_topup(key);
    let purchase = Purchase::Topup {
        amount: link.amount,
    };
    a.checkout(key, purchase, 20000, 20400, 0);
    a.register(&link).unwrap();
    link
}

#[test]
fn an_unmatched_return_stops_new_spend_until_its_refunds_are_recorded_once() {
    let mut a = Account::new();
    let link = wallet_order(&mut a, "wallet");
    let paid = payment(&link, 610, true);
    a.deliver(Some(&link), "evt_paid", paid.clone()).unwrap();
    assert!(!a.book.blocks_spend(a.ctx.now_ms));

    // The charge shows a return before any refund notice. The notice that
    // carried it must repeat, and the total it showed is kept.
    for (delivery, total, suspense) in [
        ("evt_late", 5000, "-50000000000000"),
        ("evt_late", 5000, "-50000000000000"),
        ("evt_paid", 20000, "-200000000000000"),
        ("evt_other", 20000, "-200000000000000"),
        // An older read arrives last. It is not proof that money came back.
        ("evt_old", 5000, "-200000000000000"),
        ("evt_old", 0, "-200000000000000"),
    ] {
        let refused = a.observe(Some(&link), delivery, paid.clone(), money(total));
        assert_eq!(refused.unwrap_err(), Error::Conflict);
        assert!(a.book.blocks_spend(a.ctx.now_ms), "{delivery} {total}");
        let report = a.book.report().unwrap();
        assert_eq!(report.suspense_pico.to_string(), suspense);
        assert_eq!(report.refunds.to_string(), money(0).to_string());
        assert_eq!(report.net_pico.to_string(), "193900000000000");
    }
    let v = a.owner(Action::View).unwrap();
    assert!(v.review);
    assert_eq!((v.wallet, v.invoices[0].state), (money(20400), State::Paid));
    let topup = Purchase::Topup {
        amount: money(20000),
    };
    assert_eq!(
        a.owner(Action::Quote { purchase: topup }).unwrap_err(),
        Error::Review
    );

    // The two refunds arrive out of order and repeat. The first one explains
    // only part of the total.
    for delivery in ["evt_b", "evt_b", "evt_b2"] {
        let v = a
            .observe(
                Some(&link),
                delivery,
                returned(&link, "re_b", 15000),
                money(20000),
            )
            .unwrap();
        assert!(v.review && a.book.blocks_spend(a.ctx.now_ms));
        let report = a.book.report().unwrap();
        assert_eq!(report.suspense_pico.to_string(), "-200000000000000");
    }
    for delivery in ["evt_a", "evt_a", "evt_a2"] {
        let v = a
            .observe(
                Some(&link),
                delivery,
                returned(&link, "re_a", 5000),
                money(20000),
            )
            .unwrap();
        assert_eq!((v.review, v.wallet), (false, money(0)));
        assert_eq!(v.invoices[0].state, State::Refunded);
        assert!(!a.book.blocks_spend(a.ctx.now_ms));
        let report = a.book.report().unwrap();
        assert_eq!(report.suspense_pico.to_string(), "0");
        assert_eq!(report.net_pico.to_string(), "-6100000000000");
    }
    // The notice that first carried the total is now acknowledged.
    a.observe(Some(&link), "evt_late", paid, money(20000))
        .unwrap();
    assert!(a.owner(Action::Quote { purchase: topup }).is_ok());
}

fn one(name: &str) -> Names {
    Names::from([name.to_owned()])
}

fn standing(id: &str, cents: u64) -> (&str, RefundSeen) {
    let seen = RefundSeen {
        amount: money(cents),
        failed: false,
        out: one(&format!("txn_out_{id}")),
        back: Names::new(),
    };
    (id, seen)
}

fn failed(id: &str, cents: u64) -> (&str, RefundSeen) {
    ended(id, cents, Some(&format!("txn_{id}")))
}

/// A refund that failed or was canceled. Without a way back nothing says where its money is.
fn ended<'a>(id: &'a str, cents: u64, back: Option<&str>) -> (&'a str, RefundSeen) {
    let seen = RefundSeen {
        failed: true,
        out: back.map_or_else(Names::new, |_| standing(id, cents).1.out),
        back: back.map_or_else(Names::new, one),
        ..standing(id, cents).1
    };
    (id, seen)
}

impl Account {
    /// The notice that a refund failed, with the complete list of refunds.
    fn fail(
        &mut self,
        link: &StripeLink,
        delivery: &str,
        returned: u64,
        refunds: &[(&str, RefundSeen)],
    ) -> Result<View, Error> {
        let read = self.read(link, money(returned), Some(refunds));
        self.settle(link, delivery, read)
    }

    fn settle(
        &mut self,
        link: &StripeLink,
        delivery: &str,
        read: ChargeRead,
    ) -> Result<View, Error> {
        let key = link.key.clone();
        self.apply(Some(link), delivery, Event::Pending { key }, Some(read))
    }

    /// The same, and the owner of `foreign` is something else than the first refund.
    fn fail_without(
        &mut self,
        link: &StripeLink,
        delivery: &str,
        refunds: &[(&str, RefundSeen)],
        foreign: &[&str],
    ) -> Result<View, Error> {
        let mut read = self.read(link, Amount::ZERO, Some(refunds));
        let proof = read.proven.get_mut(refunds[0].0).unwrap();
        for name in foreign {
            let names = match name.starts_with("txn_out") {
                true => &mut proof.not_out,
                false => &mut proof.not_back,
            };
            names.insert(name.to_string());
        }
        self.settle(link, delivery, read)
    }

    /// Wallet credit, whether new spend is stopped, refunds, net cash and suspense in cents.
    fn cash(&self) -> (Amount, bool, Total, i128, i128) {
        let report = self.book.report().unwrap();
        let cents = |pico: i128| pico / 10_000_000_000;
        (
            self.ctx.balance.wallet,
            self.book.blocks_spend(self.ctx.now_ms),
            report.refunds,
            cents(report.net_pico),
            cents(report.suspense_pico),
        )
    }
}

#[test]
fn a_refund_that_fails_leaves_the_same_order_whenever_each_notice_arrives() {
    #[derive(Clone, Copy, Debug)]
    enum Step {
        Paid,
        Returned,
        Failed,
    }
    use Step::*;
    for steps in [
        &[Paid, Returned, Failed][..],
        &[Returned, Paid, Failed],
        &[Returned, Failed, Paid],
        &[Paid, Failed],
        &[Failed, Paid],
        &[Returned, Paid, Failed, Returned, Failed, Paid],
    ] {
        let mut a = Account::new();
        let link = wallet_order(&mut a, "wallet");
        let first = a.read(&link, money(20000), None);
        let mut gone = false;
        for (i, step) in steps.iter().enumerate() {
            // Each notice comes twice, under its own delivery and under another one.
            for delivery in [format!("evt_{i}"), format!("evt_{i}"), format!("evt_{i}b")] {
                let result = match step {
                    Paid if gone || i == 0 => {
                        let event = payment(&link, 610, true);
                        a.observe(Some(&link), &delivery, event, Amount::ZERO)
                    }
                    Paid => {
                        let event = payment(&link, 610, true);
                        a.observe(Some(&link), &delivery, event, money(20000))
                    }
                    Returned => {
                        let event = returned(&link, "re_a", 20000);
                        // Once it has failed, only a read from before that still shows it.
                        let read = match gone {
                            true => first.clone(),
                            false => a.read(&link, money(20000), None),
                        };
                        a.apply(Some(&link), &delivery, event, Some(read))
                    }
                    Failed => a.fail(&link, &delivery, 0, &[failed("re_a", 20000)]),
                };
                if gone && matches!(step, Returned) {
                    assert_eq!(result.unwrap_err(), Error::Stale);
                } else {
                    result.unwrap();
                }
            }
            gone |= matches!(step, Failed);
        }
        let v = a.owner(Action::View).unwrap();
        assert_eq!((v.invoices[0].state, v.review), (State::Paid, false));
        let cash = (money(20400), false, total(0), 19390, 0);
        assert_eq!(a.cash(), cash, "{steps:?}");
        assert_eq!(a.book.report().unwrap().fees, total(610));
    }
}

#[test]
fn one_failed_refund_of_two_restores_the_credit_and_waits_for_the_rest() {
    let mut a = Account::new();
    let link = wallet_order(&mut a, "wallet");
    a.deliver(Some(&link), "evt_paid", payment(&link, 610, true))
        .unwrap();
    for (refund, cents, total) in [("re_a", 5000, 5000), ("re_b", 15000, 20000)] {
        let event = returned(&link, refund, cents);
        a.observe(Some(&link), refund, event, money(total)).unwrap();
    }
    assert_eq!(a.cash(), (money(0), false, total(20000), -610, 0));
    let mut list = vec![standing("re_a", 5000), failed("re_b", 15000)];
    for delivery in ["evt_b", "evt_b", "evt_b2"] {
        let v = a.fail(&link, delivery, 5000, &list).unwrap();
        assert_eq!(v.invoices[0].state, State::Review);
        assert_eq!(a.cash(), (money(20400), true, total(5000), 14390, -5000));
    }
    // A third refund completes the return. Its credit is taken once.
    let event = returned(&link, "re_c", 15000);
    a.observe(Some(&link), "evt_c", event, money(20000))
        .unwrap();
    assert_eq!(a.cash(), (money(0), false, total(20000), -610, 0));
    // Both fail after all, in one read.
    list = vec![
        failed("re_a", 5000),
        failed("re_b", 15000),
        failed("re_c", 15000),
    ];
    a.fail(&link, "evt_both", 0, &list).unwrap();
    assert_eq!(a.cash(), (money(20400), false, total(0), 19390, 0));
}

#[test]
fn a_smaller_return_needs_the_complete_list_and_every_reversal() {
    let mut a = Account::new();
    let link = wallet_order(&mut a, "wallet");
    let paid = payment(&link, 610, true);
    a.deliver(Some(&link), "evt_paid", paid.clone()).unwrap();
    let event = returned(&link, "re_a", 5000);
    a.observe(Some(&link), "evt_a", event, money(5000)).unwrap();
    a.observe(Some(&link), "evt_late", paid.clone(), money(20000))
        .unwrap_err();
    let pending = || Event::Pending {
        key: link.key.clone(),
    };
    for (why, returned, list) in [
        ("total alone", 0, None),
        ("total alone", 5000, None),
        ("empty list", 0, Some(vec![])),
        (
            "recorded refund is missing",
            0,
            Some(vec![failed("re_b", 15000)]),
        ),
        (
            "list and charge differ",
            0,
            Some(vec![standing("re_a", 5000), failed("re_b", 15000)]),
        ),
        (
            "list and charge differ",
            5000,
            Some(vec![failed("re_a", 5000), failed("re_b", 15000)]),
        ),
        ("nothing failed", 5000, Some(vec![standing("re_a", 5000)])),
        (
            "part of it is unexplained",
            5000,
            Some(vec![standing("re_a", 5000), failed("re_b", 14999)]),
        ),
        (
            "recorded refund has no reversal",
            0,
            Some(vec![ended("re_a", 5000, None), failed("re_b", 15000)]),
        ),
        (
            "recorded refund has another amount",
            0,
            Some(vec![failed("re_a", 4999), failed("re_b", 15001)]),
        ),
    ] {
        // Every case starts from the same account, so that none decides about the next one.
        let mut b = a.clone();
        for event in [pending(), paid.clone()] {
            let read = b.read(&link, money(returned), list.as_deref());
            let refused = b.apply(Some(&link), "evt_less", event, Some(read));
            assert_eq!(refused.unwrap_err(), Error::Conflict, "{why}");
            assert_eq!((a.books(), a.cash()), (b.books(), b.cash()), "{why}");
        }
    }
    // A read that began before the last return is stale in both directions.
    let old = Returns {
        total: money(5000),
        ..a.book.stripe_returns(&link.key).unwrap()
    };
    let list = [standing("re_a", 5000), failed("re_b", 15000)];
    for (returned, list) in [(5000, &list[..]), (20000, &[][..])] {
        let refunds = (!list.is_empty()).then_some(list);
        let mut b = a.clone();
        let mut read = b.read(&link, money(returned), refunds);
        read.since = old;
        let refused = b.apply(Some(&link), "evt_old", pending(), Some(read));
        // The second one shows nothing new, so its age does not matter.
        let why = [Error::Stale, Error::Conflict][usize::from(returned == 20000)];
        assert_eq!(refused.unwrap_err(), why);
        assert_eq!((a.books(), a.cash()), (b.books(), b.cash()));
    }
    assert!(a.book.blocks_spend(a.ctx.now_ms));

    // A refund whose money came back explains its part of the total.
    let list = [standing("re_a", 5000), failed("re_b", 15000)];
    a.fail(&link, "evt_b", 5000, &list).unwrap();
    assert_eq!(a.cash().4, -5000);
    // The same failure cannot explain a second return of the same size.
    a.observe(Some(&link), "evt_more", pending(), money(20000))
        .unwrap_err();
    assert_eq!(a.cash().4, -20000);
    assert_eq!(
        a.fail(&link, "evt_again", 5000, &list).unwrap_err(),
        Error::Conflict
    );
    assert_eq!(a.cash().4, -20000);
}

#[test]
fn a_read_that_still_counts_a_failed_refund_changes_nothing() {
    let mut a = Account::new();
    let link = wallet_order(&mut a, "wallet");
    let paid = payment(&link, 610, true);
    a.deliver(Some(&link), "evt_paid", paid.clone()).unwrap();
    let refund = returned(&link, "re_a", 20000);
    a.observe(Some(&link), "evt_a", refund.clone(), money(20000))
        .unwrap();
    a.fail(&link, "evt_failed", 0, &[failed("re_a", 20000)])
        .unwrap();
    let healed = a.cash();
    for (event, list) in [
        (refund, None),
        (paid.clone(), Some(vec![standing("re_a", 20000)])),
    ] {
        let read = a.read(&link, money(20000), list.as_deref());
        let refused = a.apply(Some(&link), "evt_before", event, Some(read));
        assert_eq!(refused.unwrap_err(), Error::Stale);
        assert_eq!(a.cash(), healed);
    }
    // A return that no list explains still counts by itself.
    a.observe(Some(&link), "evt_new", paid, money(20000))
        .unwrap_err();
    assert_eq!((a.cash().1, a.cash().4), (true, -20000));
}

#[test]
fn what_a_refused_notice_said_about_a_refund_binds_every_later_one() {
    let mut a = Account::new();
    let link = wallet_order(&mut a, "wallet");
    let paid = payment(&link, 610, true);
    a.deliver(Some(&link), "evt_paid", paid.clone()).unwrap();
    let healed = a.cash();
    a.observe(Some(&link), "evt_seen", paid.clone(), money(20000))
        .unwrap_err();
    let stopped = a.cash();
    assert!(stopped.1);
    let books = a.books();
    let pending = || Event::Pending {
        key: link.key.clone(),
    };
    let told = |a: &Account, (id, seen): (&str, RefundSeen)| ChargeRead {
        refunds: [(id.to_owned(), seen)].into(),
        complete: false,
        ..a.read(&link, Amount::ZERO, None)
    };
    // The notice names both transactions and is refused, because its records did not agree.
    for delivery in ["evt_failed", "evt_failed", "evt_failed_again"] {
        let read = told(&a, failed("re_a", 20000));
        let refused = a.apply(Some(&link), delivery, pending(), Some(read));
        assert_eq!(refused.unwrap_err(), Error::Conflict);
    }
    let revision = a.book.revision();
    assert!(a.book.has_open_refunds());
    let other_way_out = RefundSeen {
        out: one("txn_out_other"),
        ..failed("re_a", 20000).1
    };
    let real = [failed("re_a", 20000)];
    for (why, list) in [
        ("nothing is named", vec![ended("re_a", 20000, None)]),
        (
            "another way back",
            vec![ended("re_a", 20000, Some("txn_other"))],
        ),
        ("another way out", vec![("re_a", other_way_out)]),
        ("not in the list", vec![failed("re_b", 20000)]),
        (
            "one more than the list had",
            vec![ended("re_a", 20000, None), ended("re_b", 20000, None)],
        ),
    ] {
        let mut b = a.clone();
        for event in [pending(), paid.clone()] {
            let read = b.read(&link, Amount::ZERO, Some(&list));
            let refused = b.apply(Some(&link), "evt_next", event, Some(read));
            assert_eq!(refused.unwrap_err(), Error::Conflict, "{why}");
            assert_eq!((b.books(), b.cash()), (books.clone(), stopped), "{why}");
        }
        // Nulls take nothing back, so the first proof is still good. Another name stays until it
        // is proven to belong to something else.
        if why.starts_with("another") {
            let refused = b.fail(&link, "evt_true", 0, &real);
            assert_eq!(refused.unwrap_err(), Error::Conflict, "{why}");
            assert_eq!((b.books(), b.cash()), (books.clone(), stopped), "{why}");
            b.fail_without(&link, "evt_true", &real, &["txn_other", "txn_out_other"])
                .unwrap();
            assert_eq!(b.cash(), healed, "{why}");
        } else if why == "nothing is named" {
            b.fail(&link, "evt_true", 0, &real).unwrap();
            assert_eq!(b.cash(), healed, "{why}");
        }
    }
    // A failure is final as well, so the refund cannot stand again.
    let mut b = a.clone();
    let mut read = told(&b, standing("re_a", 20000));
    read.returned = money(20000);
    let event = returned(&link, "re_a", 20000);
    let refused = b.apply(Some(&link), "evt_stands", event, Some(read));
    assert_eq!(refused.unwrap_err(), Error::Conflict);
    assert_eq!((b.books(), b.cash()), (books.clone(), stopped));
    // The first name gives way only if it belongs elsewhere and the new ones are proven. An amount
    // that nothing proves does not replace the first one either.
    let proof = |out: &[&str], back: &[&str], not_back: &[&str]| {
        let names = |list: &[&str]| list.iter().map(|name| name.to_string()).collect();
        Proof {
            out: names(out),
            back: names(back),
            not_back: names(not_back),
            ..Proof::default()
        }
    };
    let (way_out, way_back) = (["txn_out_re_a"], ["txn_real"]);
    let full = proof(&way_out, &way_back, &["txn_re_a"]);
    for (why, cents, refund, proven, displaced) in [
        ("not proven", 20000, "re_a", Proof::default(), false),
        (
            "proven for another refund",
            20000,
            "re_b",
            full.clone(),
            false,
        ),
        (
            "both are proven",
            20000,
            "re_a",
            proof(&way_out, &["txn_real", "txn_re_a"], &[]),
            false,
        ),
        (
            "another name belongs elsewhere",
            20000,
            "re_a",
            proof(&way_out, &way_back, &["txn_else"]),
            false,
        ),
        (
            "the new way back is not proven",
            20000,
            "re_a",
            proof(&way_out, &[], &["txn_re_a"]),
            false,
        ),
        (
            "the way out is not proven",
            20000,
            "re_a",
            proof(&[], &way_back, &["txn_re_a"]),
            false,
        ),
        ("another amount", 19999, "re_a", Proof::default(), false),
        ("proven", 20000, "re_a", full.clone(), true),
    ] {
        let mut b = a.clone();
        let named = [ended("re_a", cents, Some("txn_real"))];
        let mut read = b.read(&link, Amount::ZERO, Some(&named));
        read.proven = BTreeMap::from([(refund.to_owned(), proven)]);
        let result = b.settle(&link, "evt_real", read);
        if displaced {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err(), Error::Conflict, "{why}");
            assert_eq!((b.books(), b.cash()), (books.clone(), stopped), "{why}");
            let mut read = b.read(&link, Amount::ZERO, Some(&named[..]));
            read.refunds =
                BTreeMap::from([("re_a".into(), ended("re_a", 20000, Some("txn_real")).1)]);
            read.proven = BTreeMap::from([("re_a".into(), full.clone())]);
            b.settle(&link, "evt_true", read).unwrap();
        }
        assert_eq!(b.cash(), healed, "{why}");
    }

    // The true records are taken once, whatever was refused before.
    assert_eq!(a.book.revision(), revision);
    for delivery in ["evt_true", "evt_true", "evt_true_again"] {
        a.fail(&link, delivery, 0, &[failed("re_a", 20000)])
            .unwrap();
        assert_eq!(a.cash(), healed);
    }
    assert!(!a.book.has_open_refunds());
    assert!(!serde_json::to_string(&a.book).unwrap().contains("_seen"));
}

#[test]
fn the_reversal_of_one_refund_says_nothing_about_another_one() {
    let mut a = Account::new();
    let [first, second] = ["one", "two"].map(|key| {
        let link = wallet_order(&mut a, key);
        a.deliver(Some(&link), key, payment(&link, 610, true))
            .unwrap();
        link
    });
    let healed = a.cash();
    // Nothing is named for either refund. They read the same, wherever the money is.
    for (link, id) in [(&first, "re_a"), (&second, "re_b")] {
        a.observe(Some(link), id, payment(link, 610, true), money(20000))
            .unwrap_err();
        for _ in 0..2 {
            a.fail(link, "evt_null", 0, &[ended(id, 20000, None)])
                .unwrap_err();
        }
    }
    assert_eq!((a.cash().1, a.cash().4), (true, -40000));
    a.fail(&first, "evt_one", 0, &[failed("re_a", 20000)])
        .unwrap();
    for _ in 0..2 {
        a.fail(&second, "evt_two", 0, &[ended("re_b", 20000, None)])
            .unwrap_err();
        assert_eq!((a.cash().1, a.cash().4), (true, -20000));
    }
    a.fail(&second, "evt_true", 0, &[failed("re_b", 20000)])
        .unwrap();
    assert_eq!(a.cash(), healed);
}

#[test]
fn a_list_that_contradicts_a_recorded_failure_explains_nothing() {
    let mut a = Account::new();
    let link = wallet_order(&mut a, "wallet");
    let paid = payment(&link, 610, true);
    a.deliver(Some(&link), "evt_paid", paid.clone()).unwrap();
    let healed = a.cash();
    for (refund, reversal) in [("re_a", Some("txn_a")), ("re_b", Some("txn_b"))] {
        a.observe(Some(&link), "evt_seen", paid.clone(), money(5000))
            .unwrap_err();
        let mut list = vec![ended(refund, 5000, reversal)];
        if refund == "re_b" {
            list.push(ended("re_a", 5000, Some("txn_a")));
        }
        a.fail(&link, "evt_failed", 0, &list).unwrap();
        assert_eq!(a.cash(), healed);
    }
    // A third refund fails with proof of its own, but the list changes what it said before.
    a.observe(Some(&link), "evt_more", paid, money(20000))
        .unwrap_err();
    let stopped = a.cash();
    assert!(stopped.1);
    let list = |first: Option<&str>, second: Option<&str>| {
        [
            ended("re_a", 5000, first),
            ended("re_b", 5000, second),
            failed("re_c", 20000),
        ]
    };
    let (back_a, back_b) = (Some("txn_a"), Some("txn_b"));
    for (first, second) in [(None, back_b), (back_a, None), (Some("txn_other"), back_b)] {
        let refused = a.fail(&link, "evt_less", 0, &list(first, second));
        assert_eq!(
            refused.unwrap_err(),
            Error::Conflict,
            "{first:?} {second:?}"
        );
        assert_eq!(a.cash(), stopped);
    }
    // The other name contradicts the record of the first refund, and that is kept as well.
    let real = list(back_a, back_b);
    let refused = a.fail(&link, "evt_c", 0, &real);
    assert_eq!(refused.unwrap_err(), Error::Conflict);
    a.fail_without(&link, "evt_c", &real, &["txn_other"])
        .unwrap();
    assert_eq!(a.cash(), healed);
}

#[test]
fn a_failure_that_names_nothing_never_reopens_the_account() {
    let mut a = Account::new();
    let link = wallet_order(&mut a, "wallet");
    let paid = payment(&link, 610, true);
    a.deliver(Some(&link), "evt_paid", paid.clone()).unwrap();
    let healed = a.cash();
    a.observe(Some(&link), "evt_seen", paid.clone(), money(20000))
        .unwrap_err();
    let stopped = a.cash();
    // Nothing changes however often the list says the same. The debit alone changes nothing either.
    let debit = RefundSeen {
        back: Names::new(),
        ..failed("re_a", 20000).1
    };
    for seen in [ended("re_a", 20000, None), ("re_a", debit)] {
        for n in 0..4 {
            let refused = a.fail(&link, &format!("evt_{n}"), 0, std::slice::from_ref(&seen));
            assert_eq!(refused.unwrap_err(), Error::Conflict);
            assert_eq!(a.cash(), stopped);
        }
    }
    for delivery in ["evt_true", "evt_true", "evt_true_again"] {
        a.fail(&link, delivery, 0, &[failed("re_a", 20000)])
            .unwrap();
        assert_eq!(a.cash(), healed);
    }
}

#[test]
fn a_second_pair_stops_the_account_until_one_of_them_belongs_elsewhere() {
    for posted in [false, true] {
        let mut a = Account::new();
        let link = wallet_order(&mut a, "wallet");
        a.deliver(Some(&link), "evt_paid", payment(&link, 610, true))
            .unwrap();
        let healed = a.cash();
        if posted {
            let event = returned(&link, "re_a", 20000);
            a.observe(Some(&link), "evt_a", event, money(20000))
                .unwrap();
        }
        let first = failed("re_a", 20000);
        let second = RefundSeen {
            out: one("txn_out_second"),
            back: one("txn_second"),
            ..first.1.clone()
        };
        let (first, second) = ([first], [("re_a", second)]);
        a.fail(&link, "evt_first", 0, &first).unwrap();
        assert_eq!(a.cash(), healed);
        // Both pairs are proven for this refund. Neither of them can win.
        for (n, list) in [&second, &first, &second].into_iter().enumerate() {
            for delivery in [format!("evt_{n}"), format!("evt_{n}"), format!("evt_{n}b")] {
                a.fail(&link, &delivery, 0, list).unwrap_err();
                assert_eq!(a.cash(), (healed.0, true, healed.2, healed.3, healed.4));
            }
        }
        assert!(a.owner(Action::View).unwrap().review);
        // Half of the proof is not enough.
        for foreign in ["txn_second", "txn_out_second"] {
            let mut b = a.clone();
            b.fail_without(&link, "evt_half", &first, &[foreign])
                .unwrap_err();
            assert!(b.cash().1);
        }
        for (right, foreign) in [
            (&first, ["txn_second", "txn_out_second"]),
            (&second, ["txn_re_a", "txn_out_re_a"]),
        ] {
            let mut b = a.clone();
            for delivery in ["evt_right", "evt_right", "evt_right_again"] {
                b.fail_without(&link, delivery, right, &foreign).unwrap();
                assert_eq!(b.cash(), healed);
            }
            let failure = &serde_json::to_value(&b.book).unwrap()["failures"]["re_a"];
            let stored = [&failure["out"], &failure["reversal"]].map(|v| one(v.as_str().unwrap()));
            assert_eq!(stored, [right[0].1.out.clone(), right[0].1.back.clone()]);
            assert!(!b.book.has_open_refunds());
        }
    }
}

#[test]
fn a_refund_that_stands_waits_while_two_transactions_claim_its_money() {
    let mut a = Account::new();
    let link = wallet_order(&mut a, "wallet");
    a.deliver(Some(&link), "evt_paid", payment(&link, 610, true))
        .unwrap();
    let read = |a: &Account, seen: &RefundSeen| ChargeRead {
        refunds: [("re_a".to_owned(), seen.clone())].into(),
        ..a.read(&link, money(20000), None)
    };
    let (_, seen) = standing("re_a", 20000);
    let event = || returned(&link, "re_a", 20000);
    let first = read(&a, &seen);
    a.apply(Some(&link), "evt_a", event(), Some(first.clone()))
        .unwrap();
    let posted = a.cash();
    assert!(!posted.1);
    let other = RefundSeen {
        out: one("txn_out_other"),
        ..seen
    };
    for _ in 0..2 {
        let second = read(&a, &other);
        a.apply(Some(&link), "evt_b", event(), Some(second))
            .unwrap_err();
        assert_eq!(a.cash(), (posted.0, true, posted.2, posted.3, posted.4));
        let again = read(&a, &first.refunds["re_a"]);
        a.apply(Some(&link), "evt_a", event(), Some(again))
            .unwrap_err();
        assert!(a.cash().1);
    }
    let mut last = read(&a, &first.refunds["re_a"]);
    let not_out = one("txn_out_other");
    last.proven = [(
        "re_a".to_owned(),
        Proof {
            not_out,
            ..Proof::default()
        },
    )]
    .into();
    a.apply(Some(&link), "evt_c", event(), Some(last)).unwrap();
    assert_eq!(a.cash(), posted);
}

/// Changes every failure in the stored record, as if an earlier build had written it.
fn inherited(mut a: Account, change: impl Fn(&mut serde_json::Map<String, Value>)) -> Account {
    let mut book = serde_json::to_value(&a.book).unwrap();
    for failure in book["failures"].as_object_mut().unwrap().values_mut() {
        change(failure.as_object_mut().unwrap());
    }
    a.book = serde_json::from_value(book).unwrap();
    a
}

#[test]
fn nulls_that_an_earlier_build_took_for_proof_stop_the_account_before_any_notice() {
    let mut settled = Account::new();
    let link = wallet_order(&mut settled, "wallet");
    let paid = payment(&link, 610, true);
    settled
        .deliver(Some(&link), "evt_paid", paid.clone())
        .unwrap();
    let healed = settled.cash();
    let held = (healed.0, true, healed.2, healed.3, healed.4);
    let real = [failed("re_a", 20000)];
    settled.fail(&link, "evt_null", 0, &real).unwrap();
    assert_eq!(settled.cash(), healed);

    // One build did not keep the word "canceled", and the next one took it for proof.
    for word in [None, Some(true)] {
        let mut a = inherited(settled.clone(), |failure| {
            failure.remove("out");
            failure["reversal"] = Value::Null;
            if let Some(word) = word {
                failure.insert("canceled".into(), word.into());
            }
        });
        assert_eq!(a.cash(), held);
        assert!(a.book.has_open_refund("wallet"));
        assert!(a.owner(Action::View).unwrap().review);
        // The same nulls settle nothing, whether the read gets far enough or not.
        let nothing = [ended("re_a", 20000, None)];
        for complete in [false, true, true] {
            let mut read = a.read(&link, Amount::ZERO, Some(&nothing));
            read.complete = complete;
            a.settle(&link, "evt_same", read).unwrap_err();
            assert_eq!(a.cash(), held);
        }
        // The true answer completes the record, whether a refused notice came first or not.
        for refused in [false, true] {
            let mut b = a.clone();
            if refused {
                for delivery in ["evt_named", "evt_named", "evt_named_again"] {
                    let mut read = b.read(&link, Amount::ZERO, Some(&real));
                    (read.complete, read.proven) = (false, BTreeMap::new());
                    b.apply(Some(&link), delivery, paid.clone(), Some(read))
                        .unwrap_err();
                }
                b.fail(&link, "evt_null", 0, &nothing).unwrap_err();
                assert_eq!(b.cash(), held);
            }
            for delivery in ["evt_true", "evt_true", "evt_true_again"] {
                b.fail(&link, delivery, 0, &real).unwrap();
                assert_eq!(b.cash(), healed);
            }
            let stored = serde_json::to_value(&b.book).unwrap();
            assert_eq!(stored["failures"]["re_a"]["reversal"], "txn_re_a");
            assert!(!b.book.has_open_refunds());
            // It explained its return before. A second one of the same size needs its own refund.
            b.observe(Some(&link), "evt_more", paid.clone(), money(20000))
                .unwrap_err();
            b.fail(&link, "evt_less", 0, &real).unwrap_err();
            assert_eq!((b.cash().1, b.cash().4), (true, -20000));
            let both = [real[0].clone(), failed("re_b", 20000)];
            b.fail(&link, "evt_both", 0, &both).unwrap();
            assert_eq!(b.cash(), healed);
        }
    }

    // A reversal that an earlier build proved is still good, whatever the word was. The way out is
    // kept once it is named, and from then on another one contradicts it.
    let mut d = inherited(settled, |failure| {
        failure.remove("out");
        failure.insert("canceled".into(), true.into());
    });
    assert_eq!(d.cash(), healed);
    let mut unread = d.read(&link, Amount::ZERO, Some(&real));
    (unread.complete, unread.proven) = (false, BTreeMap::new());
    d.settle(&link, "evt_late", unread).unwrap();
    assert_eq!(d.cash(), healed);
    let other = RefundSeen {
        out: one("txn_out_other"),
        ..failed("re_a", 20000).1
    };
    d.fail(&link, "evt_other", 0, &[("re_a", other)])
        .unwrap_err();
    assert_eq!(d.cash(), held);
}

#[test]
fn the_owner_and_the_books_see_how_much_is_under_review() {
    // The first invoice and the report, in cents. A view without an amount has nothing to review.
    let told = |a: &mut Account| {
        let view = serde_json::to_value(a.owner(Action::View).unwrap()).unwrap();
        let report = serde_json::to_value(a.book.report().unwrap()).unwrap();
        let stored = serde_json::to_string(&a.book).unwrap();
        assert!(!stored.contains("disputed"), "{stored}");
        assert_eq!(view["review"], a.book.blocks_spend(a.ctx.now_ms));
        [&view["invoices"][0]["disputed"], &report["disputed"]]
            .map(|v| v.as_str().map(|v| v.parse::<Amount>().unwrap()))
    };
    let (amount, nothing) = (|c| [Some(money(c)); 2], [None, Some(Amount::ZERO)]);
    let mut fresh = Account::new();
    let link = wallet_order(&mut fresh, "wallet");
    let paid = payment(&link, 610, true);
    fresh
        .deliver(Some(&link), "evt_paid", paid.clone())
        .unwrap();
    assert_eq!(told(&mut fresh), nothing);

    // The charge shows a return, and the refunds that explain it come one by one.
    let mut a = fresh.clone();
    for cents in [5000, 20000, 20000] {
        a.observe(Some(&link), "evt_more", paid.clone(), money(cents))
            .unwrap_err();
        assert_eq!(told(&mut a), amount(cents));
    }
    for (id, cents, left) in [("re_a", 5000, amount(20000)), ("re_b", 15000, nothing)] {
        let event = returned(&link, id, cents);
        a.observe(Some(&link), id, event, money(20000)).unwrap();
        assert_eq!(told(&mut a), left);
    }
    // One of them fails, so the other one waits for a decision.
    let list = [standing("re_a", 5000), failed("re_b", 15000)];
    a.fail(&link, "evt_failed", 5000, &list).unwrap();
    assert_eq!(told(&mut a), amount(5000));

    // Nothing shows where the money of a canceled refund is. The return on the charge and the
    // refund are the same money.
    for seen in [0, 20000] {
        let mut a = fresh.clone();
        if seen > 0 {
            a.observe(Some(&link), "evt_seen", paid.clone(), money(seen))
                .unwrap_err();
        }
        for _ in 0..2 {
            a.fail(&link, "evt_null", 0, &[ended("re_a", 20000, None)])
                .unwrap_err();
            assert_eq!(told(&mut a), amount(20000));
        }
        a.fail(&link, "evt_true", 0, &[failed("re_a", 20000)])
            .unwrap();
        assert_eq!(told(&mut a), nothing);
        // An earlier build recorded the same cancellation without a movement.
        let mut old = inherited(a, |failure| {
            failure.remove("out");
            failure["reversal"] = Value::Null;
        });
        assert_eq!(told(&mut old), amount(20000));
    }

    // A payment that came too late bought nothing.
    let mut a = Account::new();
    let purchase = Purchase::Subscribe {
        tier: Usd100,
        seats: 1,
    };
    a.checkout("late", purchase, 10000, 10500, 0);
    a.ctx.now_ms += 1_800_000;
    a.pay("late", 10000, 320);
    assert_eq!(told(&mut a), amount(10000));
}

#[test]
fn what_an_earlier_build_kept_about_an_open_refund_is_still_read() {
    let mut a = Account::new();
    let link = wallet_order(&mut a, "wallet");
    a.deliver(Some(&link), "evt_paid", payment(&link, 610, true))
        .unwrap();
    let healed = a.cash();
    let real = [failed("re_a", 20000)];
    let mut read = a.read(&link, Amount::ZERO, Some(&real));
    read.complete = false;
    a.settle(&link, "evt_named", read).unwrap_err();
    let book = serde_json::to_value(&a.book).unwrap();
    let way_out = book["orders"]["wallet"]["refunds_seen"]["re_a"]["out"][0].clone();
    for (out, back, word) in [
        (way_out, Value::Null, None),
        (Value::Null, "txn_re_a".into(), None),
        (Value::Null, Value::Null, None),
        (json!([]), json!([]), Some(true)),
    ] {
        let mut book = book.clone();
        let seen = &mut book["orders"]["wallet"]["refunds_seen"]["re_a"];
        (seen["out"], seen["back"]) = (out, back);
        if let Some(word) = word {
            seen["canceled"] = Value::Bool(word);
        }
        let mut b = a.clone();
        b.book = serde_json::from_value(book).unwrap();
        assert!(b.cash().1);
        b.fail(&link, "evt_null", 0, &[ended("re_a", 20000, None)])
            .unwrap_err();
        b.fail(&link, "evt_true", 0, &real).unwrap();
        assert_eq!(b.cash(), healed);
    }
}

#[test]
fn a_failure_that_is_not_explained_stops_an_account_that_never_saw_the_return() {
    for posted in [false, true] {
        let mut a = Account::new();
        let link = wallet_order(&mut a, "wallet");
        a.deliver(Some(&link), "evt_paid", payment(&link, 610, true))
            .unwrap();
        let healed = a.cash();
        if posted {
            let event = returned(&link, "re_a", 20000);
            a.observe(Some(&link), "evt_a", event, money(20000))
                .unwrap();
        }
        let before = a.cash();
        assert!(!before.1);
        let pending = Event::Pending {
            key: link.key.clone(),
        };
        let mut read = a.read(&link, Amount::ZERO, None);
        read.refunds = [failed("re_a", 20000)]
            .map(|(id, seen)| (id.to_string(), seen))
            .into();
        a.apply(Some(&link), "evt_named", pending, Some(read))
            .unwrap_err();
        assert_eq!(a.cash(), (before.0, true, before.2, before.3, before.4));
        a.fail(&link, "evt_null", 0, &[ended("re_a", 20000, None)])
            .unwrap_err();
        assert!(a.cash().1);
        a.fail(&link, "evt_true", 0, &[failed("re_a", 20000)])
            .unwrap();
        assert_eq!(a.cash(), healed);
    }
}

#[test]
fn a_failed_refund_never_revives_a_plan_or_a_declined_reload() {
    let mut a = Account::new();
    let plan = Purchase::Subscribe {
        tier: Usd100,
        seats: 1,
    };
    let link = StripeLink {
        subscription: Some("sub_plan".into()),
        price: Some("price_usd100".into()),
        tier: Some(Usd100),
        amount: money(10000),
        ..stripe_topup("plan")
    };
    for paid_first in [true, false] {
        a = Account::new();
        a.checkout("plan", plan, 10000, 10500, 0);
        a.register(&link).unwrap();
        let mut steps = [payment(&link, 320, true), returned(&link, "re_a", 10000)];
        if !paid_first {
            steps.reverse();
        }
        for (i, event) in steps.into_iter().enumerate() {
            let back = if i == 1 || !paid_first { 10000 } else { 0 };
            a.observe(Some(&link), &format!("evt_{i}"), event, money(back))
                .unwrap();
        }
        let v = a
            .fail(&link, "evt_failed", 0, &[failed("re_a", 10000)])
            .unwrap();
        // A paid plan simply goes on. If the refund came first, the order gave up its seat.
        let (state, monthly, units, review) = if paid_first {
            (State::Paid, 10500, 1, false)
        } else {
            (State::Review, 0, 0, true)
        };
        assert_eq!(
            (v.invoices[0].state, v.monthly, v.stock.units, v.review),
            (state, money(monthly), units, review)
        );
    }
    assert_eq!(a.cash().4, 10000);

    for declined in [true, false] {
        let mut a = Account::new();
        let trigger = |key: &str| Event::Trigger { key: key.into() };
        a.owner(Action::Configure {
            key: "on".into(),
            amount: money(20000),
            cap: money(40000),
        })
        .unwrap();
        a.event("start", trigger("reload")).unwrap();
        let link = stripe_topup("reload");
        a.register(&link).unwrap();
        if declined {
            let key = link.key.clone();
            a.deliver(Some(&link), "evt_declined", Event::Failed { key })
                .unwrap();
        }
        let refund = returned(&link, "re_a", 20000);
        a.observe(Some(&link), "evt_refund", refund, money(20000))
            .unwrap();
        let paid = payment(&link, 610, true);
        a.observe(Some(&link), "evt_paid", paid, money(20000))
            .unwrap();
        // The next reload starts in between and must stay the pending one.
        a.event("next", trigger("second")).unwrap();
        let v = a
            .fail(&link, "evt_failed", 0, &[failed("re_a", 20000)])
            .unwrap();
        let (state, credit, spent) = match declined {
            true => (State::Review, 0, 0),
            false => (State::Paid, 20400, 20000),
        };
        assert_eq!((v.invoices[0].state, v.wallet), (state, money(credit)));
        assert_eq!((v.reload.spent, v.reload.pending), (money(spent), true));
    }
}

#[test]
fn a_closed_checkout_can_never_commit_and_a_committed_one_is_never_closed() {
    let mut a = Account::new();
    let purchase = Purchase::Topup {
        amount: money(20000),
    };
    let quote = a.owner(Action::Quote { purchase }).unwrap().quote.unwrap();
    let confirm = |a: &mut Account, key: &str, revision| {
        let action = Action::Checkout {
            key: key.into(),
            purchase,
            expected_due: quote.due,
            expected_offset: Some(quote.offset),
            expected_grant: quote.grant,
            expected_reclaim: quote.reclaim,
        };
        let owner = Owner {
            action,
            by: UserId::parse("owner").unwrap(),
            generation: "0".into(),
            expected_revision: Some(revision),
            clock_ms: None,
        };
        a.book.owner(&a.ctx, owner)
    };
    for _ in 0..3 {
        let v = a.book.close_checkout(&a.ctx, 1).unwrap();
        assert_eq!((v.stock.revision, v.stock.units), (1, 0));
    }
    assert_eq!(confirm(&mut a, "late", 0).unwrap_err(), Error::Conflict);
    confirm(&mut a, "next", 1).unwrap();
    let v = a.book.close_checkout(&a.ctx, 2).unwrap();
    assert_eq!((v.stock.revision, v.invoices.len()), (2, 1));
    // The lost reply is still there for the same command.
    assert_eq!(confirm(&mut a, "next", 1).unwrap().stock.revision, 2);
    // A pool that is ahead of this account was not restored with it.
    let ahead = a.book.close_checkout(&a.ctx, 4);
    assert_eq!(ahead.unwrap_err(), Error::Conflict);
    assert!(!a.book.blocks_spend(a.ctx.now_ms));
}

#[test]
fn a_repeated_refund_notice_still_reports_a_larger_return() {
    let mut a = Account::new();
    let link = wallet_order(&mut a, "wallet");
    let first = returned(&link, "re_a", 5000);
    a.observe(Some(&link), "evt_a", first.clone(), money(5000))
        .unwrap();
    for _ in 0..2 {
        a.observe(Some(&link), "evt_a", first.clone(), money(20000))
            .unwrap();
        assert_eq!(
            a.book.report().unwrap().suspense_pico.to_string(),
            "-200000000000000"
        );
    }
    let over = returned(&link, "re_b", 15001);
    assert_eq!(
        a.observe(Some(&link), "evt_b", over, money(20000))
            .unwrap_err(),
        Error::Conflict
    );
    assert_eq!(
        a.book.report().unwrap().refunds.to_string(),
        "50.000000000000"
    );
}

#[test]
fn a_payment_during_an_unmatched_return_is_credited_once_and_stays_frozen() {
    let mut a = Account::new();
    let first = wallet_order(&mut a, "first");
    let second = wallet_order(&mut a, "second");
    let paid = payment(&first, 610, true);
    a.deliver(Some(&first), "evt_first", paid.clone()).unwrap();
    a.observe(Some(&first), "evt_first", paid, money(20000))
        .unwrap_err();
    // A return on one order says nothing against the payment of another.
    for delivery in ["evt_second", "evt_again"] {
        let event = payment(&second, 610, true);
        let v = a.observe(Some(&second), delivery, event, money(0)).unwrap();
        assert_eq!((v.wallet, v.review), (money(40800), true));
        assert_eq!(v.invoices[1].state, State::Paid);
        assert!(a.book.blocks_spend(a.ctx.now_ms));
    }
    let refund = returned(&first, "re_first", 20000);
    let v = a
        .observe(Some(&first), "evt_refund", refund, money(20000))
        .unwrap();
    assert_eq!((v.wallet, v.review), (money(20400), false));
    assert!(!a.book.blocks_spend(a.ctx.now_ms));
}

#[test]
fn lifetime_totals_never_refuse_a_paid_order() {
    let mut a = Account::new();
    let purchase = Purchase::Topup {
        amount: money(1_000_000),
    };
    // This history is long, so only the last state is read back from storage.
    let open = |a: &mut Account, key: &str| {
        let command = Owner {
            action: Action::Checkout {
                key: key.into(),
                purchase,
                expected_due: money(1_000_000),
                expected_offset: Some(Amount::ZERO),
                expected_grant: money(1_250_000),
                expected_reclaim: Amount::ZERO,
            },
            by: UserId::parse("owner").unwrap(),
            generation: "0".into(),
            expected_revision: None,
            clock_ms: None,
        };
        a.book.owner(&a.ctx, command).unwrap();
    };
    let post = |a: &mut Account, delivery: &str, event: Event| {
        let input = Notification {
            delivery: delivery.into(),
            event,
            clock_ms: None,
            account: a.ctx.account.clone(),
            currency: "USD".into(),
            price_version: PRICE_VERSION.into(),
        };
        a.book.notify(&a.ctx, input)
    };
    let expected = [
        (922, "9220000.000000000000", "8952343400000000000"),
        (923, "9230000.000000000000", "8962053100000000000"),
        (960, "9600000.000000000000", "9321312000000000000"),
    ];
    for n in 1..=960 {
        let key = format!("topup{n}");
        open(&mut a, &key);
        for delivery in [format!("evt_{n}"), format!("again_{n}")] {
            let v = post(&mut a, &delivery, paid(&key, 1_000_000, 29_030))
                .unwrap_or_else(|e| panic!("top-up {n} was refused: {e:?}"));
            assert_eq!(v.wallet, money(1_250_000), "{delivery}");
            a.ctx.balance.wallet = v.wallet;
        }
        assert_eq!(
            post(&mut a, "changed", paid(&key, 1_000_000, 1)).unwrap_err(),
            Error::Conflict
        );
        if let Some((_, gross, net)) = expected.iter().find(|row| row.0 == n) {
            let report = a.book.report().unwrap();
            assert_eq!(report.gross.to_string(), *gross);
            assert_eq!(report.net_pico.to_string(), *net);
        }
        // The grant is spent before the next purchase.
        a.ctx.balance.wallet = Amount::ZERO;
        a.ctx.wallet_debit += 1;
    }
    let v = a.owner(Action::View).unwrap();
    assert_eq!((v.invoices.len(), v.liability), (960, Amount::ZERO));
    // A balance keeps its own limit, so a credit it cannot hold is refused.
    a.ctx.balance.wallet = Amount::MAX;
    open(&mut a, "full");
    let event = paid("full", 1_000_000, 29_030);
    assert_eq!(
        post(&mut a, "evt_full", event).unwrap_err(),
        Error::Overflow
    );
}

#[test]
fn every_lifetime_total_stays_exact_past_the_single_amount_limit() {
    const PLAN: u64 = 800_000_000;
    let seats = Purchase::Subscribe {
        tier: Usd2000,
        seats: 4000,
    };
    let mut a = Account::new();
    for (n, key) in ["first", "second", "third"].into_iter().enumerate() {
        let n = n as i64 + 1;
        a.checkout(key, seats, PLAN, 900_000_000, 0);
        let refund = Event::Refund {
            key: key.into(),
            payment: format!("pay_{key}"),
            refund: format!("re_{key}"),
            amount: money(PLAN),
        };
        a.event(&format!("return_{key}"), refund).unwrap();
        let v = a.pay(key, PLAN, PLAN);
        assert_eq!((v.review, v.monthly), (false, money(0)));
        let report = a.book.report().unwrap();
        let total = format!("{}000000.000000000000", 8 * n);
        assert_eq!(
            [
                report.gross.to_string(),
                report.fees.to_string(),
                report.refunds.to_string()
            ],
            [total.clone(), total.clone(), total]
        );
        let net = format!("-{}000000000000000000", 8 * n);
        assert_eq!(report.net_pico.to_string(), net);
        assert_eq!(report.suspense_pico.to_string(), "0");
    }

    // Late payments wait in suspense. Each is recorded, and none adds credit.
    let mut b = Account::new();
    b.checkout("plan", seats, PLAN, 900_000_000, 0);
    let large = Purchase::Topup {
        amount: money(1_000_000),
    };
    let keys: Vec<String> = (0..130).map(|n| format!("pack{n}")).collect();
    for key in &keys {
        b.checkout(key, large, 1_000_000, 1_250_000, 0);
    }
    b.ctx.now_ms += 1_800_000;
    for (key, due) in [("plan", PLAN)]
        .into_iter()
        .chain(keys.iter().map(|k| (k.as_str(), 1_000_000)))
    {
        let mut event = paid(key, due, 0);
        if let Event::Paid { settled, .. } = &mut event {
            *settled = false;
        }
        let v = b.event(key, event).unwrap();
        assert_eq!((v.review, v.liability), (true, money(0)));
    }
    let report = b.book.report().unwrap();
    let total = "9300000.000000000000";
    assert_eq!(
        [report.gross.to_string(), report.pending_net.to_string()],
        [total, total]
    );
    assert_eq!(report.suspense_pico.to_string(), "9300000000000000000");
    assert_eq!(report.net_pico.to_string(), "9300000000000000000");
}

#[test]
fn an_unpaid_renewal_ends_the_plan_and_returns_its_seats_once() {
    let mut a = Account::new();
    a.start(Usd100, 2, 20000, 21000);
    a.ctx.balance.wallet = money(1500);
    a.ctx.now_ms += TERM_MS;
    let end_ms = a.ctx.now_ms;
    let boundary = Event::Boundary {
        key: "renew".into(),
        end_ms,
    };
    let v = a.event("boundary", boundary.clone()).unwrap();
    assert_eq!((v.stock.units, v.seats, v.monthly), (2, 2, money(0)));
    let resubscribe = Purchase::Subscribe {
        tier: Usd20,
        seats: 1,
    };
    assert_eq!(
        a.owner(Action::Quote {
            purchase: resubscribe
        })
        .unwrap_err(),
        Error::Pending
    );
    let failed = Event::Failed {
        key: "renew".into(),
    };
    for delivery in ["unpaid", "unpaid", "unpaid_again"] {
        let v = a.event(delivery, failed.clone()).unwrap();
        assert_eq!((v.stock.units, v.tier, v.seats), (0, None, 1));
        assert_eq!((v.wallet, v.review), (money(1500), false));
        assert!(!a.book.blocks_spend(a.ctx.now_ms));
    }
    // A repeated schedule cannot reopen the term.
    assert_eq!(a.event("again", boundary).unwrap().tier, None);
    a.checkout("new", resubscribe, 2000, 2000, 0);
    let v = a.pay("new", 2000, 88);
    assert_eq!((v.tier, v.stock.units), (Some(Usd20), 1));
    let late = a.pay("renew", 20000, 610);
    assert_eq!((late.review, late.monthly), (true, money(2000)));
    assert_eq!((late.tier, late.stock.units), (Some(Usd20), 1));
}

fn cents_of(amount: Amount) -> u64 {
    amount.pico() / 10_000_000_000
}

#[test]
fn a_seat_paid_during_a_hold_is_granted_once() {
    let mut a = Account::new();
    a.start(Usd100, 1, 10000, 10500);
    let purchase = Purchase::AddSeats { seats: 1 };
    let quote = a.quote(purchase);
    a.confirm("seat", purchase, quote).unwrap();
    // The open order does not stop new work. A request takes its hold now.
    assert!(!a.book.blocks_spend(a.ctx.now_ms));
    a.ctx.balance.monthly = money(10200);
    a.ctx.balance.held = money(300);
    let event = paid("seat", cents_of(quote.due), 175);
    let granted = money(10200).checked_add(quote.grant).unwrap();
    for delivery in ["evt_seat", "evt_seat", "evt_seat_again"] {
        let v = a.event(delivery, event.clone()).unwrap();
        assert_eq!((v.seats, v.review, v.monthly), (2, false, granted));
        assert_eq!(v.invoices[1].state, State::Paid);
        assert!(!a.book.blocks_spend(a.ctx.now_ms));
    }
    // The request settles for $1.20 and releases the rest of its hold.
    a.ctx.balance.held = Amount::ZERO;
    a.ctx.balance.monthly = granted.checked_add(money(180)).unwrap();
    let v = a.event("evt_seat_later", event).unwrap();
    assert_eq!((v.seats, v.review), (2, false));
    assert_eq!(v.monthly, granted.checked_add(money(180)).unwrap());
    let report = a.book.report().unwrap();
    assert_eq!(
        report.gross,
        money(10000).checked_add(quote.due).unwrap().into()
    );
    assert_eq!(report.suspense_pico, 0);
}

#[test]
fn a_renewal_paid_after_a_decline_starts_the_term() {
    let mut a = Account::new();
    a.start(Usd100, 2, 20000, 21000);
    a.ctx.now_ms += TERM_MS;
    let end_ms = a.ctx.now_ms;
    let boundary = Event::Boundary {
        key: "renew".into(),
        end_ms,
    };
    a.event("boundary", boundary).unwrap();
    assert!(a.book.blocks_spend(a.ctx.now_ms));
    // The card is declined, which leaves the order open. The processor retries two days
    // later and the payment goes through.
    a.ctx.now_ms += 2 * 86_400_000;
    for delivery in ["evt_renew", "evt_renew", "evt_renew_again"] {
        let v = a.pay_as(delivery, "renew", 20000, 610);
        assert_eq!((v.tier, v.seats, v.review), (Some(Usd100), 2, false));
        assert_eq!(v.monthly, money(21000));
        assert_eq!(v.renew_at_ms, Some(a.ctx.now_ms + TERM_MS));
        assert!(!a.book.blocks_spend(a.ctx.now_ms));
    }
    assert_eq!(a.book.report().unwrap().suspense_pico, 0);
}

#[test]
fn a_second_refund_after_a_failed_early_one_removes_the_credit() {
    let mut a = Account::new();
    // The account has spent from other wallet money before.
    a.ctx.balance.wallet = money(1000);
    let link = wallet_order(&mut a, "wallet");
    // The return arrives before the payment, so the credit waits for it.
    let early = a.read(&link, money(20000), None);
    a.apply(
        Some(&link),
        "evt_re_a",
        returned(&link, "re_a", 20000),
        Some(early),
    )
    .unwrap();
    let event = payment(&link, 610, true);
    a.observe(Some(&link), "evt_paid", event, money(20000))
        .unwrap();
    assert_eq!(a.ctx.balance.wallet, money(1000));
    // Other wallet money is spent before the refund fails.
    a.ctx.balance.wallet = money(900);
    a.ctx.wallet_debit = 7;
    let v = a
        .fail(&link, "evt_failed", 0, &[failed("re_a", 20000)])
        .unwrap();
    assert_eq!((v.invoices[0].state, v.wallet), (State::Paid, money(21300)));
    // A second refund returns the whole payment. Its credit is still unspent.
    for delivery in ["evt_re_b", "evt_re_b", "evt_re_b_again"] {
        let event = returned(&link, "re_b", 20000);
        let v = a
            .observe(Some(&link), delivery, event, money(20000))
            .unwrap();
        assert_eq!(v.invoices[0].state, State::Refunded);
        assert_eq!((v.wallet, v.review), (money(900), false));
    }
    assert_eq!(a.cash(), (money(900), false, total(20000), -610, 0));
}

#[test]
fn notification_for_another_account_is_refused() {
    let mut a = Account::new();
    a.checkout(
        "topup",
        Purchase::Topup {
            amount: money(20000),
        },
        20000,
        20400,
        0,
    );
    let before = serde_json::to_vec(&a.book).unwrap();
    let wrong = Notification {
        account: AccountId::parse("acct_other").unwrap(),
        currency: "USD".into(),
        price_version: PRICE_VERSION.into(),
        delivery: "evt_other_account".into(),
        event: paid("topup", 20000, 610),
        clock_ms: None,
    };
    assert_eq!(a.book.notify(&a.ctx, wrong).unwrap_err(), Error::Invalid);
    assert_eq!(serde_json::to_vec(&a.book).unwrap(), before);
    assert_eq!(a.pay("topup", 20000, 610).wallet, money(20400));
}

#[test]
fn refund_of_spent_wallet_credit_does_not_take_a_later_top_up() {
    let mut a = Account::new();
    let first = wallet_order(&mut a, "one");
    a.deliver(Some(&first), "p1", payment(&first, 610, true))
        .unwrap();
    // The first credit is spent, then a second top-up fills the wallet again.
    a.ctx.balance.wallet = money(400);
    a.ctx.wallet_debit = 5;
    let second = wallet_order(&mut a, "two");
    a.deliver(Some(&second), "p2", payment(&second, 610, true))
        .unwrap();
    assert_eq!(a.ctx.balance.wallet, money(20800));
    let read = a.read(&first, money(20000), None);
    let v = a
        .apply(
            Some(&first),
            "r1",
            returned(&first, "re_1", 20000),
            Some(read),
        )
        .unwrap();
    let state = v.invoices.iter().find(|i| i.key == "one").unwrap().state;
    assert_eq!(
        (state, v.wallet, v.review),
        (State::Review, money(20800), true)
    );
    assert!(a.book.blocks_spend(a.ctx.now_ms));
}

#[test]
fn repeated_refund_delivery_after_failure_is_acknowledged_and_mismatched_content_is_refused() {
    let mut a = Account::new();
    let link = wallet_order(&mut a, "wallet");
    a.deliver(Some(&link), "evt_paid", payment(&link, 610, true))
        .unwrap();
    let refund_failed = |refund: &str, cents: u64| Event::RefundFailed {
        key: link.key.clone(),
        payment: link.intent.clone(),
        refund: refund.into(),
        amount: money(cents),
    };
    a.observe(
        Some(&link),
        "evt_re_1",
        returned(&link, "re_1", 20000),
        money(20000),
    )
    .unwrap();
    a.fail(&link, "evt_fail_1", 0, &[failed("re_1", 20000)])
        .unwrap();
    a.observe(
        Some(&link),
        "evt_re_2",
        returned(&link, "re_2", 20000),
        money(20000),
    )
    .unwrap();
    a.fail(&link, "evt_fail_2", 0, &[failed("re_2", 20000)])
        .unwrap();
    let rev = serde_json::to_value(&a.book).unwrap()["revision"].clone();
    let books = a.books();
    let cash = a.cash();
    a.observe(
        Some(&link),
        "evt_re_1",
        refund_failed("re_1", 20000),
        Amount::ZERO,
    )
    .unwrap();
    assert_eq!(serde_json::to_value(&a.book).unwrap()["revision"], rev);
    assert_eq!(a.books(), books);
    assert_eq!(a.cash(), cash);
    for bad in [
        refund_failed("re_2", 20000),
        refund_failed("re_1", 19900),
        Event::Pending {
            key: link.key.clone(),
        },
        payment(&link, 610, true),
    ] {
        assert_eq!(
            a.observe(Some(&link), "evt_re_1", bad, Amount::ZERO)
                .unwrap_err(),
            Error::Conflict
        );
    }
    a.observe(
        Some(&link),
        "evt_re_live",
        returned(&link, "re_live", 20000),
        money(20000),
    )
    .unwrap();
    for delivery in ["evt_bad_fail", "evt_re_live"] {
        assert_eq!(
            a.observe(
                Some(&link),
                delivery,
                refund_failed("re_live", 20000),
                money(20000),
            )
            .unwrap_err(),
            Error::Conflict
        );
    }

    // Exact repeat arriving after failure at the processor and before refund.failed
    // restores the credit once and acknowledges a subsequent exact repeat unchanged.
    let mut b = Account::new();
    let link = wallet_order(&mut b, "wallet");
    b.deliver(Some(&link), "evt_paid", payment(&link, 610, true))
        .unwrap();
    b.observe(
        Some(&link),
        "evt_re_early",
        returned(&link, "re_early", 20000),
        money(20000),
    )
    .unwrap();
    let read = b.read(&link, Amount::ZERO, Some(&[failed("re_early", 20000)]));
    let event = Event::RefundFailed {
        key: link.key.clone(),
        payment: link.intent.clone(),
        refund: "re_early".into(),
        amount: money(20000),
    };
    let v = b
        .apply(Some(&link), "evt_re_early", event.clone(), Some(read))
        .unwrap();
    assert_eq!((v.invoices[0].state, v.wallet), (State::Paid, money(20400)));
    let rev = serde_json::to_value(&b.book).unwrap()["revision"].clone();
    let books = b.books();
    let cash = b.cash();
    let repeat_read = b.read(&link, Amount::ZERO, Some(&[failed("re_early", 20000)]));
    b.apply(Some(&link), "evt_re_early", event, Some(repeat_read))
        .unwrap();
    assert_eq!(serde_json::to_value(&b.book).unwrap()["revision"], rev);
    assert_eq!(b.books(), books);
    assert_eq!(b.cash(), cash);
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum RollbackEvent {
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
    Trigger {
        key: String,
    },
    Boundary {
        key: String,
        end_ms: i64,
    },
}

// Strict mirror of the documented rollback builds (9cac851 and 5e3aa46).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct RollbackBilling {
    revision: u64,
    generation: u64,
    subscription: Option<Value>,
    invoice_credit: Amount,
    reload: Value,
    month: String,
    orders: BTreeMap<String, Value>,
    commands: Value,
    deliveries: BTreeMap<String, RollbackEvent>,
    refunds: BTreeMap<String, (String, String, Amount)>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    failures: BTreeMap<String, Value>,
    boundaries: BTreeMap<String, i64>,
}

#[test]
fn failed_and_canceled_refund_books_open_in_rollback_readers_and_keep_replay_and_conflict_guards() {
    let mut a = Account::new();
    let link = wallet_order(&mut a, "wallet");
    a.deliver(Some(&link), "evt_paid", payment(&link, 610, true))
        .unwrap();
    let refund_failed = |refund: &str, cents: u64| Event::RefundFailed {
        key: link.key.clone(),
        payment: link.intent.clone(),
        refund: refund.into(),
        amount: money(cents),
    };
    // First refund accepted as Refund, then fails under a separate RefundFailed delivery.
    a.observe(
        Some(&link),
        "evt_re_1",
        returned(&link, "re_1", 20000),
        money(20000),
    )
    .unwrap();
    let read_1 = a.read(&link, Amount::ZERO, Some(&[failed("re_1", 20000)]));
    a.apply(
        Some(&link),
        "evt_fail_1",
        refund_failed("re_1", 20000),
        Some(read_1),
    )
    .unwrap();
    // Second refund exercises the canceled path (same has_failed / RefundFailed code path).
    a.observe(
        Some(&link),
        "evt_cancel_created",
        returned(&link, "re_cancel", 20000),
        money(20000),
    )
    .unwrap();
    let read_cancel = a.read(
        &link,
        Amount::ZERO,
        Some(&[ended("re_cancel", 20000, Some("txn_re_cancel"))]),
    );
    a.apply(
        Some(&link),
        "evt_cancel_1",
        refund_failed("re_cancel", 20000),
        Some(read_cancel),
    )
    .unwrap();
    // Third failed refund gives a distinct failed refund ID for mismatch checks.
    a.observe(
        Some(&link),
        "evt_re_2",
        returned(&link, "re_2", 20000),
        money(20000),
    )
    .unwrap();
    let read_2 = a.read(&link, Amount::ZERO, Some(&[failed("re_2", 20000)]));
    a.apply(
        Some(&link),
        "evt_fail_2",
        refund_failed("re_2", 20000),
        Some(read_2),
    )
    .unwrap();

    // Uninvolved account with no refund must also decode cleanly.
    let mut plain = Account::new();
    let plain_link = wallet_order(&mut plain, "wallet");
    plain
        .deliver(
            Some(&plain_link),
            "evt_plain_paid",
            payment(&plain_link, 610, true),
        )
        .unwrap();

    let a_json = serde_json::to_string(&a.book).unwrap();
    let plain_json = serde_json::to_string(&plain.book).unwrap();
    assert!(!a_json.contains("refund_failed"), "{a_json}");
    assert!(!plain_json.contains("refund_failed"), "{plain_json}");

    let a_old: RollbackBilling = serde_json::from_str(&a_json).unwrap();
    let plain_old: RollbackBilling = serde_json::from_str(&plain_json).unwrap();
    assert_eq!(a_old.revision, a.book.revision());
    assert_eq!(a_old.failures.len(), 3);
    assert_eq!(a_old.deliveries.len(), 7);
    assert_eq!(plain_old.revision, plain.book.revision());
    assert!(plain_old.failures.is_empty());
    assert_eq!(a.cash(), (money(20400), false, total(0), 19390, 0));
    assert_eq!(plain.cash(), (money(20400), false, total(0), 19390, 0));

    // Roll-forward from the rollback reader preserves revision and report totals.
    let roundtrip: Billing = serde_json::from_str(&serde_json::to_string(&a_old).unwrap()).unwrap();
    assert_eq!(roundtrip.revision(), a.book.revision());
    assert_eq!(roundtrip.report().unwrap(), a.book.report().unwrap());

    // Exact replays of original, failed, and canceled deliveries stay acknowledged unchanged.
    let rev = serde_json::to_value(&a.book).unwrap()["revision"].clone();
    let books = a.books();
    let cash = a.cash();
    for (delivery, refund) in [
        ("evt_re_1", "re_1"),
        ("evt_fail_1", "re_1"),
        ("evt_cancel_1", "re_cancel"),
    ] {
        a.observe(
            Some(&link),
            delivery,
            refund_failed(refund, 20000),
            Amount::ZERO,
        )
        .unwrap();
        assert_eq!(serde_json::to_value(&a.book).unwrap()["revision"], rev);
        assert_eq!(a.books(), books);
        assert_eq!(a.cash(), cash);
    }

    // Mismatched content under either the original or failed delivery ID is refused.
    for delivery in ["evt_re_1", "evt_fail_1"] {
        for bad in [
            refund_failed("re_2", 20000),
            refund_failed("re_1", 19900),
            Event::Pending {
                key: link.key.clone(),
            },
            payment(&link, 610, true),
        ] {
            assert_eq!(
                a.observe(Some(&link), delivery, bad, Amount::ZERO)
                    .unwrap_err(),
                Error::Conflict
            );
        }
        let wrong_account = Notification {
            account: AccountId::parse("acct_other").unwrap(),
            currency: "USD".into(),
            price_version: PRICE_VERSION.into(),
            delivery: delivery.into(),
            event: refund_failed("re_1", 20000),
            clock_ms: None,
        };
        let before = serde_json::to_vec(&a.book).unwrap();
        let read = a.read(&link, Amount::ZERO, None);
        assert_eq!(
            a.book
                .notify_stripe(&a.ctx, &link, Some(wrong_account), &read)
                .unwrap_err(),
            Error::Invalid
        );
        assert_eq!(serde_json::to_vec(&a.book).unwrap(), before);
        assert_eq!(
            a.observe(
                Some(&link),
                delivery,
                returned(&link, "re_1", 20000),
                Amount::ZERO,
            )
            .unwrap_err(),
            Error::Stale
        );
    }

    // A new delivery ID with a wrong amount must still be refused by the RefundFailed arm.
    assert_eq!(
        a.observe(
            Some(&link),
            "evt_new_wrong_amount",
            refund_failed("re_1", 19900),
            Amount::ZERO,
        )
        .unwrap_err(),
        Error::Conflict
    );
}

#[test]
fn stale_refund_failed_read_is_retryable_and_preserves_conflicts() {
    let mut a = Account::new();
    let link = wallet_order(&mut a, "wallet");
    a.deliver(Some(&link), "evt_paid", payment(&link, 610, true))
        .unwrap();
    let refund_failed = |refund: &str, cents: u64| Event::RefundFailed {
        key: link.key.clone(),
        payment: link.intent.clone(),
        refund: refund.into(),
        amount: money(cents),
    };
    a.observe(
        Some(&link),
        "evt_re_1",
        returned(&link, "re_1", 20000),
        money(20000),
    )
    .unwrap();
    let read_1 = a.read(&link, Amount::ZERO, Some(&[failed("re_1", 20000)]));
    a.apply(
        Some(&link),
        "evt_fail_1",
        refund_failed("re_1", 20000),
        Some(read_1),
    )
    .unwrap();
    let rev = a.book.revision();
    let books = a.books();
    let cash = a.cash();
    assert_eq!(cash, (money(20400), false, total(0), 19390, 0));
    assert!(!a.book.blocks_spend(a.ctx.now_ms));

    let stale_seen = RefundSeen {
        amount: money(20000),
        failed: false,
        out: one("txn_out_re_1"),
        back: one("txn_re_1"),
    };
    let stale_read = ChargeRead {
        since: a.book.stripe_returns(&link.key).unwrap(),
        returned: money(20000),
        refunds: [("re_1".to_owned(), stale_seen.clone())].into(),
        complete: false,
        proven: BTreeMap::new(),
    };

    // An incomplete stale read (without or with a refund.failed event) is retryable 503.
    assert_eq!(
        a.book
            .notify_stripe(&a.ctx, &link, None, &stale_read)
            .unwrap_err(),
        Error::Stale
    );
    assert_eq!(
        a.apply(
            Some(&link),
            "evt_stale_fail",
            refund_failed("re_1", 20000),
            Some(stale_read.clone()),
        )
        .unwrap_err(),
        Error::Stale
    );
    assert_eq!(a.book.revision(), rev);
    assert_eq!(a.books(), books);
    assert_eq!(a.cash(), cash);
    assert!(!a.book.blocks_spend(a.ctx.now_ms));

    // Once a fresh read arrives, recovery/replay succeeds with unchanged cash.
    let fresh = a.read(&link, Amount::ZERO, Some(&[failed("re_1", 20000)]));
    a.apply(
        Some(&link),
        "evt_fail_1",
        refund_failed("re_1", 20000),
        Some(fresh),
    )
    .unwrap();
    assert_eq!(a.book.revision(), rev);
    assert_eq!(a.books(), books);
    assert_eq!(a.cash(), cash);
    assert!(!a.book.blocks_spend(a.ctx.now_ms));

    // Wrong amount on the same incomplete stale read stays a genuine conflict and pauses spend.
    let mut c = a.clone();
    let wrong_amt = ChargeRead {
        refunds: [(
            "re_1".to_owned(),
            RefundSeen {
                amount: money(19900),
                ..stale_seen.clone()
            },
        )]
        .into(),
        ..stale_read.clone()
    };
    let (view, err) = c
        .book
        .notify_stripe(&c.ctx, &link, None, &wrong_amt)
        .unwrap();
    assert_eq!(err, Some(Error::Conflict));
    c.save(&view);
    assert!(c.book.blocks_spend(c.ctx.now_ms));

    // Rival transaction name on the same incomplete stale read stays a conflict, leaves suspense
    // at 0, pauses spending until proven foreign, and recovers once proven foreign.
    let mut b = a.clone();
    let rival_read = ChargeRead {
        refunds: [(
            "re_1".to_owned(),
            RefundSeen {
                out: one("txn_evil_stale"),
                ..stale_seen
            },
        )]
        .into(),
        ..stale_read.clone()
    };
    let (view, err) = b
        .book
        .notify_stripe(
            &b.ctx,
            &link,
            Some(Notification {
                delivery: "evt_stale_rival".into(),
                event: refund_failed("re_1", 20000),
                clock_ms: None,
                account: b.ctx.account.clone(),
                currency: "USD".into(),
                price_version: PRICE_VERSION.into(),
            }),
            &rival_read,
        )
        .unwrap();
    assert_eq!(err, Some(Error::Conflict));
    b.save(&view);
    assert!(b.book.has_open_refunds());
    assert!(b.book.blocks_spend(b.ctx.now_ms));
    assert_eq!(b.cash().4, 0);
    // Repeating the same stale read once the rival name is already stored (news == false,
    // as after Api::keep()) still returns Conflict without raising processor_returned.
    assert_eq!(
        b.book
            .notify_stripe(&b.ctx, &link, None, &rival_read)
            .unwrap_err(),
        Error::Conflict
    );
    assert_eq!(b.cash().4, 0);
    let mut heal = b.read(&link, Amount::ZERO, Some(&[failed("re_1", 20000)]));
    heal.proven
        .get_mut("re_1")
        .unwrap()
        .not_out
        .insert("txn_evil_stale".into());
    b.apply(
        Some(&link),
        "evt_stale_rival_healed",
        refund_failed("re_1", 20000),
        Some(heal),
    )
    .unwrap();
    assert!(!b.book.has_open_refunds());
    assert!(!b.book.blocks_spend(b.ctx.now_ms));
    assert_eq!(b.cash(), cash);

    // An unrecorded refund on an incomplete read pauses spending and conflicts (not stale).
    let mut d = a.clone();
    let (unrec_id, unrec_seen) = standing("re_unrecorded", 20000);
    let unrec_read = ChargeRead {
        refunds: [(unrec_id.to_owned(), unrec_seen)].into(),
        ..stale_read
    };
    let (view, err) = d
        .book
        .notify_stripe(&d.ctx, &link, None, &unrec_read)
        .unwrap();
    assert_eq!(err, Some(Error::Conflict));
    d.save(&view);
    assert!(d.book.blocks_spend(d.ctx.now_ms));
    assert_eq!(d.cash().4, -20000);

    // Cross-build replay: a delivery stored as Pending by a rollback build conflicts against
    // RefundFailed without modifying books, balances, or spend state.
    let mut e = a.clone();
    let mut book = serde_json::to_value(&e.book).unwrap();
    book["deliveries"]["evt_rb_failed"] = json!({ "op": "pending", "key": link.key });
    e.book = serde_json::from_value(book).unwrap();
    let e_rev = e.book.revision();
    let e_books = e.books();
    let e_cash = e.cash();
    assert_eq!(
        e.observe(
            Some(&link),
            "evt_rb_failed",
            refund_failed("re_1", 20000),
            Amount::ZERO,
        )
        .unwrap_err(),
        Error::Conflict
    );
    assert_eq!(e.book.revision(), e_rev);
    assert_eq!(e.books(), e_books);
    assert_eq!(e.cash(), e_cash);
    assert!(!e.book.blocks_spend(e.ctx.now_ms));
}

impl Account {
    fn pay_as(&mut self, delivery: &str, key: &str, amount: u64, fee: u64) -> View {
        self.event(delivery, paid(key, amount, fee)).unwrap()
    }
}
