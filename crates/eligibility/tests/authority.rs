mod common;

use common::{
    ai, authority, book, contract, held_reasons, model_pool, sale, singles, two_group_pools,
    two_route_world,
};
use gannet_eligibility::book::{Decision, LiveAuthority, SalesBook, Snapshot};
use gannet_eligibility::evidence::{Basis, Evidence};
use gannet_eligibility::launch::LaunchCheck;
use gannet_eligibility::reason::Reason;
use gannet_eligibility::supply::{PoolId, RouteCheck, Supply, UpstreamId};
use gannet_eligibility::tier::{Feature, Tier};

const LIVE: Basis = Basis::Measured;

#[test]
fn authorization_synthetic_evidence_without_authority_qualifies_but_is_withheld() {
    let decision = SalesBook::default().preview(
        &sale("syn-buyer-1", Tier::Usd20, 1),
        &two_route_world(Basis::Synthetic),
        None,
    );
    assert_eq!(
        decision,
        Decision::Qualified {
            weakest: Basis::Synthetic,
            withheld: vec![
                Reason::EvidenceNotLiveGrade {
                    weakest: Basis::Synthetic
                },
                Reason::LiveAuthorityAbsent,
            ],
        }
    );
}

#[test]
fn authorization_shape_only_live_grade_evidence_with_authority_is_authorized() {
    let covers = authority(&[Tier::Usd20, Tier::Usd100]);
    let buyer = sale("syn-buyer-1", Tier::Usd20, 1);
    let book = SalesBook::default();

    assert_eq!(
        book.preview(&buyer, &two_route_world(LIVE), Some(&covers)),
        Decision::Authorized
    );
    let mut mixed = two_route_world(LIVE);
    mixed.cash.basis = Basis::SupplierWritten;
    assert_eq!(
        book.preview(&buyer, &mixed, Some(&covers)),
        Decision::Authorized
    );
    assert_eq!(
        book.preview(&buyer, &two_route_world(LIVE), None),
        Decision::Qualified {
            weakest: LIVE,
            withheld: vec![Reason::LiveAuthorityAbsent],
        }
    );
}

#[test]
fn authorization_a_tier_outside_the_authority_is_withheld() {
    let decision = SalesBook::default().preview(
        &sale("syn-buyer-1", Tier::Usd250, 1),
        &two_route_world(LIVE),
        Some(&authority(&[Tier::Usd20, Tier::Usd100])),
    );
    assert_eq!(
        decision,
        Decision::Qualified {
            weakest: LIVE,
            withheld: vec![Reason::LiveAuthorityExcludesTier { tier: Tier::Usd250 }],
        }
    );
}

#[test]
fn authorization_a_blank_authority_decision_counts_as_absent() {
    let blank = LiveAuthority {
        decision: "  ".to_string(),
        ..authority(&[Tier::Usd20])
    };
    let decision = SalesBook::default().preview(
        &sale("syn-buyer-1", Tier::Usd20, 1),
        &two_route_world(LIVE),
        Some(&blank),
    );
    assert_eq!(
        decision,
        Decision::Qualified {
            weakest: LIVE,
            withheld: vec![Reason::LiveAuthorityAbsent],
        }
    );
}

#[test]
fn authorization_research_or_simulation_anywhere_consulted_is_never_authorized() {
    let covers = authority(&Tier::ALL);
    let buyer = sale("syn-buyer-1", Tier::Usd100, 1);
    type Weaken = fn(&mut Snapshot, Basis);
    let places: [(&str, Weaken); 7] = [
        ("launch check", |w, b| {
            w.launch.insert(LaunchCheck::Privacy, Evidence::Verified(b));
        }),
        ("feature", |w, b| {
            w.features
                .insert(Feature::NamedSnapshots, Evidence::Verified(b));
        }),
        ("cash", |w, b| w.cash.basis = b),
        ("projection", |w, b| w.projection.basis = b),
        ("model route", |w, b| {
            let mut pools = two_group_pools(ai(100, 10_000_000, 50), LIVE);
            pools[1].routes[0]
                .evidence
                .insert(RouteCheck::Region, Evidence::Verified(b));
            w.supply = Supply::new(pools).unwrap();
        }),
        ("upstream identity", |w, b| {
            let mut pools = two_group_pools(ai(100, 10_000_000, 50), LIVE);
            pools[0].routes[0]
                .evidence
                .insert(RouteCheck::Upstream, Evidence::Verified(b));
            w.supply = Supply::new(pools).unwrap();
        }),
        ("compute route", |w, b| {
            let mut pools = two_group_pools(ai(100, 10_000_000, 50), LIVE);
            pools[3].routes[0]
                .evidence
                .insert(RouteCheck::Funding, Evidence::Verified(b));
            w.supply = Supply::new(pools).unwrap();
        }),
    ];
    for basis in [Basis::Synthetic, Basis::Simulation, Basis::Research] {
        for (place, weaken) in places {
            let mut world = two_route_world(LIVE);
            weaken(&mut world, basis);
            assert_eq!(
                SalesBook::default().preview(&buyer, &world, Some(&covers)),
                Decision::Qualified {
                    weakest: basis,
                    withheld: vec![Reason::EvidenceNotLiveGrade { weakest: basis }],
                },
                "{place} on {basis:?}"
            );
        }
    }
}

#[test]
fn authorization_an_extra_research_pool_counted_for_the_model_blocks_authorization() {
    let mut pools = two_group_pools(ai(100, 10_000_000, 50), LIVE);
    pools.push(model_pool(
        "syn-pool-r",
        "syn-up-r",
        ai(1, 1, 1),
        Basis::Research,
    ));
    let mut world = two_route_world(LIVE);
    world.supply = Supply::new(pools).unwrap();
    let decision = SalesBook::default().preview(
        &sale("syn-buyer-1", Tier::Usd20, 1),
        &world,
        Some(&authority(&[Tier::Usd20])),
    );
    assert_eq!(
        decision,
        Decision::Qualified {
            weakest: Basis::Research,
            withheld: vec![Reason::EvidenceNotLiveGrade {
                weakest: Basis::Research
            }],
        }
    );
}

#[test]
fn authorization_commit_records_only_authorized_sales() {
    let existing = book(vec![singles("syn-existing", Tier::Usd20, 2)]);
    let covers = authority(&[Tier::Usd20, Tier::Usd100]);
    let buyer = sale("syn-buyer-1", Tier::Usd20, 1);

    let mut qualified = existing.clone();
    let decision = qualified.commit(&buyer, &two_route_world(Basis::Synthetic), Some(&covers));
    assert!(matches!(decision, Decision::Qualified { .. }));
    assert_eq!(qualified, existing);

    let mut held = existing.clone();
    let mut empty = two_route_world(LIVE);
    empty.catalog.clear();
    let decision = held.commit(&buyer, &empty, Some(&covers));
    assert!(held_reasons(&decision).contains(&Reason::CatalogEmpty));
    assert_eq!(held, existing);

    let mut authorized = existing.clone();
    let decision = authorized.commit(&buyer, &two_route_world(LIVE), Some(&covers));
    assert_eq!(decision, Decision::Authorized);
    assert_eq!(authorized.contracts().len(), 3);
    assert_eq!(
        authorized.contracts()[&buyer.contract],
        contract(Tier::Usd20, 1)
    );
}

#[test]
fn authorization_blank_upstream_ids_never_count_as_independent_groups() {
    let decide = |a: &str, b: &str| {
        let mut pools = two_group_pools(ai(100, 10_000_000, 50), LIVE);
        pools[0].upstream = Some(UpstreamId::new(a));
        pools[1].upstream = Some(UpstreamId::new(b));
        let mut world = two_route_world(LIVE);
        world.supply = Supply::new(pools).unwrap();
        SalesBook::default().preview(
            &sale("syn-buyer-1", Tier::Usd20, 1),
            &world,
            Some(&authority(&[Tier::Usd20])),
        )
    };
    assert_eq!(decide("syn-up-x", "syn-up-y"), Decision::Authorized);

    let decision = decide("", " ");
    let reasons = held_reasons(&decision);
    for pool in ["syn-pool-a", "syn-pool-b"] {
        assert!(
            reasons.contains(&Reason::PoolUpstreamUnknown {
                pool: PoolId::new(pool)
            }),
            "{decision}"
        );
    }
}
