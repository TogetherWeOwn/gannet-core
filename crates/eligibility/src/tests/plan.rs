//! The projection is the decision's approved plan. It bounds the book and carries the stress
//! margin, but its seats are never sold, supplied or funded.
use super::common::*;
use super::{Live, proven};
use crate::book::{Decision, Sale, SalesBook};
use crate::cash;
use crate::evidence::Basis;
use crate::money::{Overflow, Usd};
use crate::quantity::{Quantities, Resource};
use crate::tier::Tier;

const LIVE: Basis = Basis::Measured;

fn buyer() -> Sale {
    sale("syn-buyer-1", Tier::Usd20, 1)
}

#[test]
fn projected_seats_are_never_booked_supplied_or_funded() {
    let mut pools = vec![
        model_pool("syn-pool-a", "syn-up-a", ai(7, 625_000, 3), LIVE),
        model_pool("syn-pool-b", "syn-up-b", ai(7, 625_000, 3), LIVE),
    ];
    pools.extend(compute_pools(LIVE));
    let snapshot = world(pools, LIVE);
    let plan = &snapshot.projection;
    let planned_demand = plan
        .mix
        .iter()
        .try_fold(Quantities::ZERO, |sum, c| {
            sum.checked_add(&c.entitlement()?)
        })
        .unwrap();
    assert!(planned_demand[Resource::AiRequestsPerMinute] > 7);
    let planned_credit = plan
        .mix
        .iter()
        .try_fold(Usd::ZERO, |sum, c| {
            sum.checked_add(c.credit()?).ok_or(Overflow)
        })
        .unwrap();
    assert!(
        cash::shortfall(&snapshot.cash, planned_credit)
            .unwrap()
            .is_some()
    );

    let mut book = SalesBook::default();
    let live = Live::new(proven(&book, &buyer(), &snapshot));
    assert_eq!(
        book.commit(&buyer(), &snapshot, Some(&live.authority())),
        Decision::Authorized
    );
    assert_eq!(book.contracts().len(), 1);
    assert_eq!(book.demand().unwrap(), Tier::Usd20.single_seat());
}

#[test]
fn a_caller_cannot_swap_in_a_larger_plan_than_the_decision_approved() {
    let approved = two_route_world(LIVE);
    let records = proven(&SalesBook::default(), &buyer(), &approved);
    let mut padded = approved.clone();
    padded.projection.mix.push(contract(Tier::Usd2000, 1_000));
    padded.projection.fixed_cost = dollars(1);

    let live = Live::new(records);
    let mut book = SalesBook::default();
    let decision = book.commit(&buyer(), &padded, Some(&live.authority()));
    let reasons: Vec<String> = held_reasons(&decision)
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(reasons, ["RECORD_CONTRADICTED projection"]);
    assert_eq!(book, SalesBook::default());
}
