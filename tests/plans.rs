#![allow(clippy::unwrap_used)]

use gannet_core::catalog::Catalog;
use gannet_core::int::MAX_SAFE;
use gannet_core::money::Amount;
use gannet_core::plan::{Limits, Quote, QuoteOutOfRange, Seats, Starts, TierId, quote};

fn seats(n: u64) -> Seats {
    Seats::new(n).unwrap()
}

fn usd(s: &str) -> Amount {
    Amount::parse(s).unwrap()
}

/// [calls/min, tokens/min, streams, computers, saved slots, starts/min, /hour, /day]
fn limits(q: &Quote) -> [u64; 8] {
    let Limits {
        calls_per_minute,
        tokens_per_minute,
        streams,
        computers,
        saved_slots,
        starts:
            Starts {
                per_minute,
                per_hour,
                per_day,
            },
    } = q.limits;
    [
        calls_per_minute,
        tokens_per_minute,
        streams,
        computers,
        saved_slots,
        per_minute,
        per_hour,
        per_day,
    ]
    .map(|n| n.get())
}

#[test]
fn five_twenty_dollar_seats_against_one_hundred_dollar_seat() {
    let five = quote(TierId::Usd20, seats(5)).unwrap();
    assert_eq!(five.price, usd("100.000000000000"));
    assert_eq!(five.monthly_credit, usd("100.000000000000"));
    assert_eq!(limits(&five), [9, 900_000, 3, 1, 0, 1, 5, 14]);

    let one = quote(TierId::Usd100, seats(1)).unwrap();
    assert_eq!(one.price, usd("100.000000000000"));
    assert_eq!(one.monthly_credit, usd("105.000000000000"));
    assert_eq!(limits(&one), [15, 1_500_000, 5, 3, 1, 2, 8, 24]);
}

#[test]
fn twenty_twenty_dollar_seats_stop_at_the_one_hundred_dollar_seat() {
    let twenty = quote(TierId::Usd20, seats(20)).unwrap();
    let mut capped = limits(&quote(TierId::Usd100, seats(1)).unwrap());
    capped[4] = 0;
    assert_eq!(limits(&twenty), capped);
    assert_eq!(twenty.price, usd("400.000000000000"));
    assert_eq!(twenty.monthly_credit, usd("400.000000000000"));
}

#[test]
fn top_tier_seats_add_full_limits() {
    let one = quote(TierId::Usd2000, seats(1)).unwrap();
    let three = quote(TierId::Usd2000, seats(3)).unwrap();
    assert_eq!(limits(&three), limits(&one).map(|n| n * 3));
    assert_eq!(limits(&three), [300, 30_000_000, 96, 72, 48, 24, 180, 720]);
    assert_eq!(three.price, usd("6000.000000000000"));
    assert_eq!(three.monthly_credit, usd("6750.000000000000"));
}

#[test]
fn one_seat_is_the_catalog_plan() {
    let catalog = Catalog::current();
    let plans = catalog.plans.as_ref().unwrap();
    assert_eq!(plans.len(), TierId::ALL.len());
    for (plan, tier) in plans.iter().zip(&catalog.tiers) {
        let q = quote(plan.id, seats(1)).unwrap();
        assert_eq!(q.limits, plan.limits, "{:?}", plan.id);
        assert_eq!(
            (q.price, q.monthly_credit),
            (plan.seat_price, plan.monthly_credit)
        );
        assert_eq!(
            [
                tier.calls_per_minute,
                tier.tokens_per_minute,
                tier.streams,
                tier.computers,
                tier.saved_slots
            ],
            [
                plan.limits.calls_per_minute,
                plan.limits.tokens_per_minute,
                plan.limits.streams,
                plan.limits.computers,
                plan.limits.saved_slots
            ]
        );
        assert_eq!(
            (tier.seat_price, tier.monthly_credit),
            (plan.seat_price, plan.monthly_credit)
        );
    }
}

#[test]
fn six_one_hundred_dollar_seats_reach_the_next_tier_exactly() {
    let next = limits(&quote(TierId::Usd250, seats(1)).unwrap());
    let at = |n| limits(&quote(TierId::Usd100, seats(n)).unwrap());
    assert_eq!(at(5), [27, 2_700_000, 9, 5, 5, 3, 14, 43]);
    assert_eq!(at(6), [30, 3_000_000, 10, 6, 6, 3, 15, 48]);
    assert_eq!(at(6)[..4], next[..4]);
    assert_eq!(at(7), [30, 3_000_000, 10, 6, 7, 3, 15, 50]);
}

#[test]
fn shared_limits_grow_with_seats_and_never_pass_the_next_tier() {
    for pair in TierId::ALL.windows(2) {
        let (tier, next) = (pair[0], limits(&quote(pair[1], seats(1)).unwrap()));
        let mut previous = limits(&quote(tier, seats(1)).unwrap());
        for n in 2..=60 {
            let current = limits(&quote(tier, seats(n)).unwrap());
            for (i, value) in current.into_iter().enumerate() {
                assert!(value >= previous[i], "{tier:?} x{n} dimension {i}");
                if i != 4 {
                    assert!(value <= next[i], "{tier:?} x{n} dimension {i}");
                }
            }
            previous = current;
        }
    }
}

#[test]
fn seats_and_results_stay_in_range() {
    assert!(Seats::new(0).is_err());
    assert!(Seats::new(MAX_SAFE + 1).is_err());
    assert_eq!(seats(MAX_SAFE).get(), MAX_SAFE);
    let zero = serde_json::from_str::<Seats>("0").unwrap_err();
    assert_eq!(zero.classify(), serde_json::error::Category::Data);
    assert_eq!(serde_json::from_str::<Seats>("1").unwrap().get(), 1);

    assert!(quote(TierId::Usd2000, seats(4_099)).is_ok());
    assert_eq!(quote(TierId::Usd2000, seats(4_100)), Err(QuoteOutOfRange));
    assert_eq!(quote(TierId::Usd20, seats(MAX_SAFE)), Err(QuoteOutOfRange));
}
