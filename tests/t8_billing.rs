use gannet_core::access::UserId;
use gannet_core::billing::{
    Action, Billing, Context, Error, Event, Notification, Owner, Purchase, State, TERM_MS, View,
    wallet,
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
        let before = serde_json::to_vec(&self.book).unwrap();
        let result = self.book.notify(
            &self.ctx,
            Notification {
                delivery: delivery.into(),
                event,
                clock_ms: None,
                account: self.ctx.account.clone(),
                currency: "USD".into(),
                price_version: PRICE_VERSION.into(),
            },
        );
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
        self.owner(Action::Checkout {
            key: key.into(),
            purchase,
            expected_due: money(due),
            expected_grant: money(grant),
            expected_reclaim: money(reclaim),
        })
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
    let quote = a.owner(Action::Quote { purchase }).unwrap();
    let example: serde_json::Value =
        serde_json::from_str(include_str!("billing/owner.json")).unwrap();
    assert_eq!(serde_json::to_value(quote).unwrap(), example);
    a.checkout("failed", purchase, 9500, 10500, 500);
    let failed = a
        .event(
            "decline",
            Event::Failed {
                key: "failed".into(),
            },
        )
        .unwrap();
    assert_eq!((failed.monthly, failed.tier), (money(500), Some(Usd20)));
    a.checkout("upgrade", purchase, 9500, 10500, 500);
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
    for _ in 0..2 {
        let v = b.checkout("remove", purchase, 0, 0, 5250);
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
