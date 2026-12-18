mod common;

use common::{MODEL_A, ai, held_reasons, m9r_world, model, sale, two_group_pools, world};
use gannet_eligibility::book::{Decision, SalesBook};
use gannet_eligibility::cash::{
    self, CashPosition, CloseId, FundingRecommendation, Recommendations, Recorded,
};
use gannet_eligibility::evidence::{Basis, Evidence};
use gannet_eligibility::money::Usd;
use gannet_eligibility::reason::Reason;
use gannet_eligibility::supply::{RouteCheck, RouteId};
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

fn preview_usd20_with(position: CashPosition) -> Decision {
    let mut snapshot = m9r_world(Basis::Synthetic);
    snapshot.cash = position;
    SalesBook::default().preview(&sale("syn-buyer-1", Tier::Usd20, 1), &snapshot, None)
}

#[test]
fn t11_a_sale_is_held_when_cash_cannot_honor_its_credit() {
    // $520 of credit costs $312 to honor against $100 on hand.
    assert_eq!(
        held_reasons(&preview_usd20_with(short_position())),
        [Reason::CashShortfall {
            shortfall: dollars(212)
        }]
    );
    let covered = CashPosition {
        available: dollars(312),
        ..short_position()
    };
    assert!(matches!(
        preview_usd20_with(covered),
        Decision::Qualified { .. }
    ));
}

#[test]
fn t11_a_large_pending_settlement_does_not_rescue_a_held_sale() {
    let delayed = CashPosition {
        pending_settlement: dollars(1_000_000),
        ..short_position()
    };
    assert_eq!(
        held_reasons(&preview_usd20_with(delayed)),
        [Reason::CashShortfall {
            shortfall: dollars(212)
        }]
    );
}

#[test]
fn t11_a_refuted_funding_route_holds_via_supply() {
    let mut pools = two_group_pools(ai(100, 10_000_000, 50), Basis::Synthetic);
    pools[1].routes[0]
        .evidence
        .insert(RouteCheck::Funding, Evidence::Refuted);
    let decision = SalesBook::default().preview(
        &sale("syn-buyer-1", Tier::Usd20, 1),
        &world(pools, Basis::Synthetic),
        None,
    );
    let reasons = held_reasons(&decision);
    assert!(reasons.contains(&Reason::RouteEvidenceRefuted {
        route: RouteId::new("syn-pool-b-route"),
        check: RouteCheck::Funding,
    }));
    assert!(reasons.iter().any(|r| matches!(
        r,
        Reason::CapacityShortfall { service, .. } if *service == model(MODEL_A)
    )));
    assert!(!reasons.iter().any(|r| r.code() == "CASH_SHORTFALL"));
}
