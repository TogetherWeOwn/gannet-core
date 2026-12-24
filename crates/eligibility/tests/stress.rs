#![allow(clippy::unwrap_used)]

mod common;

use common::{contract, held_reasons, sale, two_route_world};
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
fn m13_the_approved_mix_has_a_stressed_net_of_minus_41_06() {
    let margin = approved_mix().margin().unwrap();
    assert_eq!(margin.revenue, cents(500_000));
    assert_eq!(margin.supply, cents(327_960));
    assert_eq!(margin.stressed_supply, cents(360_756));
    assert_eq!(margin.stressed_net, -4_106 * PICO_PER_CENT);
    assert_eq!(margin.deficit().unwrap(), Some(cents(4_106)));
}

#[test]
fn m13_a_positive_stressed_net_has_no_deficit() {
    let lean = Projection {
        fixed_cost: cents(50_000),
        ..approved_mix()
    };
    let margin = lean.margin().unwrap();
    assert_eq!(margin.stressed_net, 48_394 * PICO_PER_CENT);
    assert_eq!(margin.deficit().unwrap(), None);
}

#[test]
fn m13_an_exactly_zero_stressed_net_is_a_deficit_of_zero() {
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
fn m13_uncovered_lists_each_tier_the_book_outgrows() {
    let book = [
        contract(Tier::Usd20, 20),
        contract(Tier::Usd20, 6),
        contract(Tier::Usd100, 5),
        contract(Tier::Usd250, 1),
    ];
    assert_eq!(approved_mix().uncovered(&book[1..]), []);
    assert_eq!(approved_mix().uncovered(&book), [(Tier::Usd20, 26, 25)]);
    let small = Projection {
        mix: singles(Tier::Usd20, 3),
        ..approved_mix()
    };
    assert_eq!(
        small.uncovered(&book),
        [
            (Tier::Usd20, 26, 3),
            (Tier::Usd100, 5, 0),
            (Tier::Usd250, 1, 0)
        ]
    );
}

fn preview_with(projection: Projection, tier: Tier) -> Decision {
    let mut snapshot = two_route_world(Basis::Synthetic);
    snapshot.projection = projection;
    SalesBook::default().preview(&sale("syn-buyer-1", tier, 1), &snapshot, None)
}

#[test]
fn m13_the_approved_mix_holds_a_sale_on_its_stress_margin() {
    assert_eq!(
        held_reasons(&preview_with(approved_mix(), Tier::Usd20)),
        [Reason::StressMarginInsufficient {
            deficit: cents(4_106)
        }]
    );
}

#[test]
fn m13_a_positive_stressed_net_lets_the_sale_qualify() {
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
fn m13_an_exactly_zero_stressed_net_holds() {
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
fn m13_a_projection_short_of_the_book_after_the_sale_holds() {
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
        [Reason::ProjectionShortOfBook {
            tier: Tier::Usd100,
            booked: 1,
            projected: 0
        }]
    );
}
