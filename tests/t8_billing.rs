use gannet_core::access::UserId;
use gannet_core::billing::{
    Action, Billing, Context, Error, Event, Notification, Owner, Purchase, Quote, State,
    StripeLink, TERM_MS, View, wallet,
};
use gannet_core::catalog::PRICE_VERSION;
use gannet_core::money::Amount;
use gannet_core::plan::TierId::{self, *};
use gannet_core::receipt::{AccountId, Balance};

fn money(cents: u64) -> Amount {
    Amount::from_pico(cents * 10_000_000_000).unwrap()
}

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
            _ => self.book.report().unwrap().refunds,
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
        let before = serde_json::to_vec(&self.book).unwrap();
        let input = Notification {
            delivery: delivery.into(),
            event,
            clock_ms: None,
            account: self.ctx.account.clone(),
            currency: "USD".into(),
            price_version: PRICE_VERSION.into(),
        };
        let result = match link {
            Some(link) => self
                .book
                .notify_stripe(&self.ctx, link.clone(), input, returned),
            None => self.book.notify(&self.ctx, input),
        };
        match &result {
            Ok(view) => self.save(view),
            Err(_) => assert_eq!(before, serde_json::to_vec(&self.book).unwrap()),
        }
        result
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
            (money(20000), money(610), money(20000))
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
    assert_eq!(a.book.report().unwrap().pending_net, money(19390));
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
        (money(20000), money(610), money(0))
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
    assert_eq!(a.book.report().unwrap().gross, money(0));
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
    assert_eq!(a.book.report().unwrap().gross, money(15000));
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
    assert_eq!(a.book.report().unwrap().refunds, money(10000));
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
