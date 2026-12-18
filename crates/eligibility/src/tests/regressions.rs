use super::common::*;
use super::{Live, proven};
use crate::book::{Decision, Sale, SalesBook, Snapshot};
use crate::cash::honor_cost;
use crate::evidence::Basis;
use crate::money::Usd;
use crate::reason::Reason;
use crate::record::DecisionId;
use crate::supply::PoolId;
use crate::tier::Tier;

const LIVE: Basis = Basis::Measured;

/// Gives every consulted claim a trusted live record, so only the rule under test can hold.
fn attempt(book: &SalesBook, sale: &Sale, world: &Snapshot) -> Decision {
    let live = Live::new(proven(book, sale, world));
    book.preview(sale, world, Some(&live.authority()))
}

fn commit_attempt(book: &mut SalesBook, sale: &Sale, world: &Snapshot) -> Decision {
    let live = Live::new(proven(book, sale, world));
    book.commit(sale, world, Some(&live.authority()))
}

/// Records prove every claim for `approved()`. The caller then names a decision by text.
fn attempt_with_decision_text(text: &str) -> Decision {
    let buyer = sale("syn-buyer-1", Tier::Usd20, 1);
    let world = two_route_world(LIVE);
    let book = SalesBook::default();
    match DecisionId::parse(text) {
        Err(_) => book.preview(&buyer, &world, None),
        Ok(decision) => {
            let live = Live::deciding(decision, proven(&book, &buyer, &world));
            book.preview(&buyer, &world, Some(&live.authority()))
        }
    }
}

fn usd20_single() -> Sale {
    sale("syn-buyer-1", Tier::Usd20, 1)
}

#[test]
fn regression_variants_of_one_upstream_never_count_as_independent_groups() {
    let second_upstream = |name: &str| {
        let mut pools = two_group_pools(ai(100, 10_000_000, 50), LIVE);
        pools[1].upstream = upstream(name);
        attempt(&SalesBook::default(), &usd20_single(), &world(pools, LIVE))
    };
    assert!(codes(&second_upstream("syn-up-a")).contains("CAPACITY_SHORTFALL"));
    for variant in [
        "syn-up-a ",
        "SYN-UP-A",
        "syn-up-a\u{200b}",
        "syn_up_a",
        "syn.up.a",
    ] {
        let decision = second_upstream(variant);
        let unknown = Reason::PoolUpstreamUnknown {
            pool: PoolId::parse("syn-pool-b").unwrap(),
        };
        assert!(
            matches!(&decision, Decision::Held { reasons } if reasons.contains(&unknown)),
            "{variant:?}: {decision}"
        );
    }
}

#[test]
fn regression_decision_text_alone_never_authorizes() {
    assert_eq!(
        attempt_with_decision_text("syn-decision-1"),
        Decision::Authorized
    );
    for text in ["TBD", "\u{200b}", "not verified", "tbd", "syn-decision-2"] {
        let decision = attempt_with_decision_text(text);
        assert_ne!(decision, Decision::Authorized, "{text:?}");
    }
}

#[test]
fn regression_the_projection_must_cover_every_seat_after_the_sale() {
    let mut one_seat_each = two_route_world(LIVE);
    one_seat_each.projection.mix = Tier::ALL.into_iter().map(|t| contract(t, 1)).collect();

    let two_seats = attempt(
        &SalesBook::default(),
        &sale("syn-buyer-1", Tier::Usd20, 2),
        &one_seat_each,
    );
    assert!(
        codes(&two_seats).contains("PROJECTION_SHORT_OF_BOOK"),
        "{two_seats}"
    );

    let committed = book(vec![singles("syn-existing", Tier::Usd20, 1)]);
    let after_commitment = attempt(&committed, &usd20_single(), &one_seat_each);
    assert!(
        codes(&after_commitment).contains("PROJECTION_SHORT_OF_BOOK"),
        "{after_commitment}"
    );
}

#[test]
fn regression_supplier_balances_never_cover_refunds_or_bills() {
    let restricted_only = |refunds: Usd, bills: Usd| {
        let mut snapshot = two_route_world(LIVE);
        snapshot.cash.available = Usd::ZERO;
        snapshot.cash.eligible_supplier_balances = dollars(1_000);
        snapshot.cash.refunds_due = refunds;
        snapshot.cash.near_term_bills = bills;
        attempt(&SalesBook::default(), &usd20_single(), &snapshot)
    };
    let refund = restricted_only(dollars(100), Usd::ZERO);
    assert!(
        matches!(&refund, Decision::Held { reasons }
            if reasons.contains(&Reason::CashShortfall { shortfall: dollars(100) })),
        "{refund}"
    );
    let bill = restricted_only(Usd::ZERO, dollars(50));
    assert!(
        matches!(&bill, Decision::Held { reasons }
            if reasons.contains(&Reason::CashShortfall { shortfall: dollars(50) })),
        "{bill}"
    );
}

#[test]
fn regression_cash_for_one_sale_funds_only_one_commit() {
    let one_seat = honor_cost(Tier::Usd20.seat_credit()).unwrap();
    let mut snapshot = two_route_world(LIVE);
    snapshot.cash.available = one_seat;
    let mut book = SalesBook::default();

    assert_eq!(
        commit_attempt(&mut book, &usd20_single(), &snapshot),
        Decision::Authorized
    );
    let second = commit_attempt(&mut book, &sale("syn-buyer-2", Tier::Usd20, 1), &snapshot);
    assert!(
        matches!(&second, Decision::Held { reasons }
            if reasons.contains(&Reason::CashShortfall { shortfall: one_seat })),
        "{second}"
    );
    assert_eq!(book.contracts().len(), 1);
}
