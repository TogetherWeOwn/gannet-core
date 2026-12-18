mod common;

use common::{held_reasons, m9r_world, sale};
use gannet_eligibility::book::{Decision, SalesBook};
use gannet_eligibility::evidence::Basis;
use gannet_eligibility::money::Usd;
use gannet_eligibility::projection::Projection;
use gannet_eligibility::reason::Reason;
use gannet_eligibility::tier::{Contract, Seats, Tier};

const PICO_PER_CENT: i128 = 10_000_000_000;

fn cents(c: u64) -> Usd {
    Usd::from_cents(c).unwrap()
}

fn singles(tier: Tier, count: usize) -> Vec<Contract> {
    let one = Contract {
        tier,
        seats: Seats::new(1).unwrap(),
    };
    vec![one; count]
}

/// The approved launch mix: 25 x 20, 5 x 100, 2 x 250, 1 x 500, 1 x 1000, 1 x 2000.
fn approved_mix() -> Projection {
    let mut mix = singles(Tier::Usd20, 25);
    mix.extend(singles(Tier::Usd100, 5));
    mix.extend(singles(Tier::Usd250, 2));
    mix.extend(singles(Tier::Usd500, 1));
    mix.extend(singles(Tier::Usd1000, 1));
    mix.extend(singles(Tier::Usd2000, 1));
    Projection {
        basis: Basis::Research,
        mix,
        other_variable_cost: cents(40_850),
        fixed_cost: cents(102_500),
    }
}

#[test]
fn t12_the_approved_mix_has_a_stressed_net_of_minus_41_06() {
    let margin = approved_mix().margin().unwrap();
    assert_eq!(margin.revenue, cents(500_000));
    assert_eq!(margin.supply, cents(327_960));
    assert_eq!(margin.stressed_supply, cents(360_756));
    assert_eq!(margin.stressed_net, -4_106 * PICO_PER_CENT);
    assert_eq!(margin.deficit().unwrap(), Some(cents(4_106)));
}

#[test]
fn t12_a_positive_stressed_net_has_no_deficit() {
    let lean = Projection {
        fixed_cost: cents(50_000),
        ..approved_mix()
    };
    let margin = lean.margin().unwrap();
    assert_eq!(margin.stressed_net, 48_394 * PICO_PER_CENT);
    assert_eq!(margin.deficit().unwrap(), None);
}

#[test]
fn t12_an_exactly_zero_stressed_net_is_a_deficit_of_zero() {
    // One $20 seat: credit $20 costs $12, stressed $13.20, leaving $6.80 for fixed cost.
    let zero = Projection {
        basis: Basis::Synthetic,
        mix: singles(Tier::Usd20, 1),
        other_variable_cost: Usd::ZERO,
        fixed_cost: cents(680),
    };
    let margin = zero.margin().unwrap();
    assert_eq!(margin.stressed_net, 0);
    assert_eq!(margin.deficit().unwrap(), Some(Usd::ZERO));
}

#[test]
fn t12_includes_reports_whether_the_mix_holds_a_tier() {
    let projection = approved_mix();
    assert!(Tier::ALL.into_iter().all(|t| projection.includes(t)));
    let small = Projection {
        mix: singles(Tier::Usd20, 3),
        ..approved_mix()
    };
    assert!(small.includes(Tier::Usd20));
    assert!(!small.includes(Tier::Usd100));
}

fn preview_with(projection: Projection, tier: Tier) -> Decision {
    let mut snapshot = m9r_world(Basis::Synthetic);
    snapshot.projection = projection;
    SalesBook::default().preview(&sale("syn-buyer-1", tier, 1), &snapshot, None)
}

#[test]
fn t12_the_approved_mix_holds_a_sale_on_its_stress_margin() {
    assert_eq!(
        held_reasons(&preview_with(approved_mix(), Tier::Usd20)),
        [Reason::StressMarginInsufficient {
            deficit: cents(4_106)
        }]
    );
}

#[test]
fn t12_a_positive_stressed_net_lets_the_sale_qualify() {
    let lean = Projection {
        fixed_cost: cents(50_000),
        ..approved_mix()
    };
    assert!(matches!(
        preview_with(lean, Tier::Usd20),
        Decision::Qualified { .. }
    ));
}

#[test]
fn t12_an_exactly_zero_stressed_net_holds() {
    let zero = Projection {
        basis: Basis::Synthetic,
        mix: singles(Tier::Usd20, 1),
        other_variable_cost: Usd::ZERO,
        fixed_cost: cents(680),
    };
    assert_eq!(
        held_reasons(&preview_with(zero, Tier::Usd20)),
        [Reason::StressMarginInsufficient { deficit: Usd::ZERO }]
    );
}

#[test]
fn t12_a_projection_without_the_sold_tier_holds() {
    let only_usd20 = Projection {
        basis: Basis::Synthetic,
        mix: singles(Tier::Usd20, 3),
        other_variable_cost: Usd::ZERO,
        fixed_cost: Usd::ZERO,
    };
    assert!(matches!(
        preview_with(only_usd20.clone(), Tier::Usd20),
        Decision::Qualified { .. }
    ));
    assert_eq!(
        held_reasons(&preview_with(only_usd20, Tier::Usd100)),
        [Reason::ProjectionExcludesTier { tier: Tier::Usd100 }]
    );
}
