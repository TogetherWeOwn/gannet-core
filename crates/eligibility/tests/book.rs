mod common;

use std::collections::BTreeSet;

use common::{
    MODEL_A, MODEL_B, ai, authority, codes, compute_pools, model, model_pool, pool, route, sale,
    world,
};
use gannet_eligibility::book::{Decision, SalesBook, Snapshot};
use gannet_eligibility::evidence::{Basis, Evidence};
use gannet_eligibility::supply::{ModelId, Pool, RouteCheck};
use gannet_eligibility::tier::Tier;

const LIVE: Basis = Basis::Measured;
const SYN: Basis = Basis::Synthetic;

#[test]
fn t10_the_second_of_two_previewed_buyers_is_held_at_commit() {
    // Each group holds exactly one $20 seat plus its reserve: 7 / 625_000 / 3.
    let mut pools = vec![
        model_pool("syn-pool-a", "syn-up-a", ai(7, 625_000, 3), LIVE),
        model_pool("syn-pool-b", "syn-up-b", ai(7, 625_000, 3), LIVE),
    ];
    pools.extend(compute_pools(LIVE));
    let snapshot = world(pools, LIVE);
    let covers = authority(&[Tier::Usd20]);
    let first = sale("syn-buyer-1", Tier::Usd20, 1);
    let second = sale("syn-buyer-2", Tier::Usd20, 1);
    let mut book = SalesBook::default();

    assert_eq!(
        book.preview(&first, &snapshot, Some(&covers)),
        Decision::Authorized
    );
    assert_eq!(
        book.preview(&second, &snapshot, Some(&covers)),
        Decision::Authorized
    );

    assert_eq!(
        book.commit(&first, &snapshot, Some(&covers)),
        Decision::Authorized
    );
    let late = book.commit(&second, &snapshot, Some(&covers));
    assert_eq!(codes(&late), BTreeSet::from(["CAPACITY_SHORTFALL"]));
    assert_eq!(
        book.contracts().keys().cloned().collect::<Vec<_>>(),
        [first.contract]
    );
}

/// A world with several excluded pools and routes across two models, so that the held
/// decision carries many reasons. `reverse` supplies pools and routes in the opposite order.
fn noisy_world(reverse: bool) -> Snapshot {
    let mut refuted = route("syn-route-b2", model(MODEL_A), SYN);
    refuted
        .evidence
        .insert(RouteCheck::Region, Evidence::Refuted);
    refuted.evidence.remove(&RouteCheck::Funding);
    let mut costly = route("syn-route-b1", model(MODEL_A), SYN);
    costly.cost_bp = Some(7_000);
    let mut pools: Vec<Pool> = vec![
        model_pool("syn-pool-a", "syn-up-a", ai(100, 10_000_000, 50), SYN),
        pool(
            "syn-pool-b",
            "syn-up-b",
            ai(100, 10_000_000, 50),
            vec![costly, refuted],
        ),
        Pool {
            upstream: None,
            ..pool(
                "syn-pool-x",
                "syn-unused",
                ai(100, 10_000_000, 0),
                vec![route("syn-route-x", model(MODEL_B), SYN)],
            )
        },
        pool(
            "syn-pool-y",
            "syn-up-y",
            ai(100, 10_000_000, 50),
            vec![route("syn-route-y", model(MODEL_B), SYN)],
        ),
    ];
    pools.extend(compute_pools(SYN));
    if reverse {
        pools.reverse();
        for p in &mut pools {
            p.routes.reverse();
        }
    }
    let mut snapshot = world(pools, SYN);
    snapshot.catalog = if reverse {
        [MODEL_B, MODEL_A].into_iter().map(ModelId::new).collect()
    } else {
        [MODEL_A, MODEL_B].into_iter().map(ModelId::new).collect()
    };
    snapshot
}

#[test]
fn determinism_input_order_never_changes_the_decision_or_its_text() {
    let forward = noisy_world(false);
    let backward = noisy_world(true);
    assert_eq!(forward.supply, backward.supply);

    let buyer = sale("syn-buyer-1", Tier::Usd20, 1);
    let a = SalesBook::default().preview(&buyer, &forward, None);
    let b = SalesBook::default().preview(&buyer, &backward, None);
    assert_eq!(a, b);
    assert_eq!(a.to_string(), b.to_string());
    assert_eq!(
        codes(&a),
        BTreeSet::from([
            "CAPACITY_SHORTFALL",
            "POOL_CAPACITY_UNKNOWN",
            "POOL_UPSTREAM_UNKNOWN",
            "ROUTE_COST_ABOVE_SCREEN",
            "ROUTE_EVIDENCE_MISSING",
            "ROUTE_EVIDENCE_REFUTED",
        ])
    );
    assert_eq!(
        SalesBook::default().status(&forward),
        SalesBook::default().status(&backward)
    );
}
