use gannet_eligibility::cash::{
    self, CashPosition, CloseId, FundingRecommendation, Recommendations, Recorded,
};
use gannet_eligibility::evidence::Basis;
use gannet_eligibility::money::Usd;
use gannet_eligibility::tier::Tier;

fn dollars(d: u64) -> Usd {
    Usd::from_cents(d * 100).unwrap()
}

fn cents(c: u64) -> Usd {
    Usd::from_cents(c).unwrap()
}

/// $500 of open credit costs $300 to honor. $100 on hand leaves $200 short.
fn short_position() -> CashPosition {
    CashPosition {
        close: CloseId::new("syn-close-2026-12"),
        basis: Basis::Synthetic,
        available: dollars(100),
        pending_settlement: Usd::ZERO,
        eligible_supplier_balances: Usd::ZERO,
        open_credit_face: dollars(500),
        near_term_bills: Usd::ZERO,
        refunds_due: Usd::ZERO,
    }
}

#[test]
fn t11_insufficient_cash_gives_a_funding_recommendation() {
    assert_eq!(
        cash::review(&short_position()).unwrap(),
        Some(FundingRecommendation {
            close: CloseId::new("syn-close-2026-12"),
            amount: dollars(200),
        })
    );
    let covered = CashPosition {
        available: dollars(100),
        eligible_supplier_balances: dollars(200),
        ..short_position()
    };
    assert_eq!(cash::review(&covered).unwrap(), None);
}

#[test]
fn t11_bills_and_refunds_count_against_cash() {
    let covered = CashPosition {
        available: dollars(300),
        ..short_position()
    };
    assert_eq!(cash::review(&covered).unwrap(), None);
    let billed = CashPosition {
        near_term_bills: dollars(7),
        refunds_due: dollars(3),
        ..covered
    };
    assert_eq!(cash::review(&billed).unwrap().unwrap().amount, dollars(10));
}

#[test]
fn t11_pending_settlement_does_not_rescue_a_shortfall() {
    let delayed = CashPosition {
        pending_settlement: dollars(1_000_000),
        ..short_position()
    };
    assert_eq!(
        cash::review(&delayed).unwrap().unwrap().amount,
        dollars(200)
    );
}

#[test]
fn t11_new_credit_adds_its_honor_cost() {
    let exact = CashPosition {
        available: dollars(300),
        ..short_position()
    };
    assert_eq!(cash::shortfall(&exact, Usd::ZERO).unwrap(), None);
    assert_eq!(
        cash::shortfall(&exact, dollars(20)).unwrap(),
        Some(dollars(12))
    );
    let room = CashPosition {
        available: dollars(312),
        ..short_position()
    };
    assert_eq!(cash::shortfall(&room, dollars(20)).unwrap(), None);
}

#[test]
fn t11_sale_liability_per_tier_is_60_percent_of_credit() {
    let approved = [
        (Tier::Usd20, cents(1_200)),
        (Tier::Usd100, cents(6_300)),
        (Tier::Usd250, cents(16_080)),
        (Tier::Usd500, cents(32_700)),
        (Tier::Usd1000, cents(66_600)),
        (Tier::Usd2000, cents(135_000)),
    ];
    for (tier, liability) in approved {
        assert_eq!(
            cash::honor_cost(tier.seat_credit()).unwrap(),
            liability,
            "{tier}"
        );
    }
}

#[test]
fn t11_honor_cost_rounds_up() {
    let one = Usd::from_pico(1).unwrap();
    assert_eq!(cash::honor_cost(one).unwrap(), one);
}

#[test]
fn t11_two_deliveries_of_one_close_record_one_recommendation() {
    let rec = cash::review(&short_position()).unwrap().unwrap();
    let mut recs = Recommendations::default();
    assert_eq!(recs.record(rec.clone()), Recorded::New);
    assert_eq!(recs.record(rec.clone()), Recorded::Duplicate);
    assert_eq!(recs.iter().collect::<Vec<_>>(), [rec]);
}

#[test]
fn t11_a_changed_amount_under_the_same_close_conflicts_and_keeps_the_first() {
    let first = cash::review(&short_position()).unwrap().unwrap();
    let changed = FundingRecommendation {
        amount: dollars(250),
        ..first.clone()
    };
    let mut recs = Recommendations::default();
    assert_eq!(recs.record(first.clone()), Recorded::New);
    assert_eq!(recs.record(changed), Recorded::Conflict);
    assert_eq!(recs.iter().collect::<Vec<_>>(), [first]);
}
