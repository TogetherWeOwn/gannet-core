//! The caller proposes the supply. Trusted records, not the proposal, decide which pool each
//! route reaches, which service it carries and which routes each pool has.
use super::common::*;
use super::{Live, proven};
use crate::book::{Decision, Sale, SalesBook, Snapshot};
use crate::evidence::Basis;
use crate::quantity::Quantities;
use crate::record::{Claim, Record, Verdict};
use crate::supply::{ModelId, Route, RouteCheck, Service, UpstreamId};
use crate::tier::Tier;

const LIVE: Basis = Basis::Measured;

fn buyer() -> Sale {
    sale("syn-buyer-1", Tier::Usd20, 1)
}

fn capacity() -> Quantities {
    ai(100, 10_000_000, 50)
}

fn honest(world: &Snapshot) -> Vec<Record> {
    proven(&SalesBook::default(), &buyer(), world)
}

/// Previews and commits the buyer on an empty book. Both must agree, and a refused commit must
/// leave the book as it was.
fn decide(world: &Snapshot, records: Vec<Record>) -> Decision {
    let live = Live::new(records);
    let book = SalesBook::default();
    let previewed = book.preview(&buyer(), world, Some(&live.authority()));
    let mut committed = book.clone();
    let decision = committed.commit(&buyer(), world, Some(&live.authority()));
    assert_eq!(decision, previewed);
    if decision != Decision::Authorized {
        assert_eq!(committed, book);
    }
    decision
}

#[track_caller]
fn assert_held(decision: Decision) {
    assert!(matches!(decision, Decision::Held { .. }), "{decision}");
}

/// Two pools each carry model A through two routes. Relabelling the second route in each pool as
/// model B claims model B supply that no trusted record gives.
#[test]
fn p1_relabelling_a_route_service_never_authorizes() {
    let world_where_second_serves = |second: Service| {
        let mut pools = vec![
            pool(
                "syn-pool-a",
                "syn-up-a",
                capacity(),
                vec![
                    route("syn-route-a1", model(MODEL_A), LIVE),
                    route("syn-route-a2", second.clone(), LIVE),
                ],
            ),
            pool(
                "syn-pool-b",
                "syn-up-b",
                capacity(),
                vec![
                    route("syn-route-b1", model(MODEL_A), LIVE),
                    route("syn-route-b2", second, LIVE),
                ],
            ),
        ];
        pools.extend(compute_pools(LIVE));
        let mut world = world(pools, LIVE);
        world.catalog.insert(ModelId::parse(MODEL_B).unwrap());
        world
    };
    let truth = world_where_second_serves(model(MODEL_A));
    let relabelled = world_where_second_serves(model(MODEL_B));

    assert_held(decide(&truth, honest(&truth)));
    assert_held(decide(&relabelled, honest(&truth)));
    assert_eq!(
        decide(&relabelled, honest(&relabelled)),
        Decision::Authorized
    );
}

/// Route a2 reaches pool a. Pool b has AI capacity but only a compute route. Moving a2 into pool b
/// claims a second failure group for model A.
#[test]
fn p2_moving_a_route_to_another_pool_never_authorizes() {
    let world_where_a2_is_in = |pool_b: bool| {
        let a2 = route("syn-route-a2", model(MODEL_A), LIVE);
        let mut a = vec![route("syn-route-a1", model(MODEL_A), LIVE)];
        let mut b = vec![route("syn-route-b-compute", Service::Compute, LIVE)];
        if pool_b {
            b.push(a2)
        } else {
            a.push(a2)
        }
        let compute = vec![route("syn-route-c1", Service::Compute, LIVE)];
        world(
            vec![
                pool("syn-pool-a", "syn-up-a", capacity(), a),
                pool("syn-pool-b", "syn-up-b", ample(), b),
                pool("syn-pool-c1", "syn-up-c1", ample(), compute),
            ],
            LIVE,
        )
    };
    let truth = world_where_a2_is_in(false);
    let moved = world_where_a2_is_in(true);

    assert_held(decide(&truth, honest(&truth)));
    assert_held(decide(&moved, honest(&truth)));
    assert_eq!(decide(&moved, honest(&moved)), Decision::Authorized);
}

/// Pool b has routes b1 and b2 for model A. A trusted record refutes b2's gateway rights, which
/// excludes pool b for model A. No way of presenting b2 may bring pool b back.
#[test]
fn p3_a_trusted_refutation_of_a_member_route_holds_however_the_caller_presents_it() {
    let world_where_b_has = |b2: Option<Route>| {
        let mut b = vec![route("syn-route-b1", model(MODEL_A), LIVE)];
        b.extend(b2);
        let a = vec![route("syn-route-a1", model(MODEL_A), LIVE)];
        let mut pools = vec![
            pool("syn-pool-a", "syn-up-a", capacity(), a),
            pool("syn-pool-b", "syn-up-b", capacity(), b),
        ];
        pools.extend(compute_pools(LIVE));
        world(pools, LIVE)
    };
    let b2 = route("syn-route-b2", model(MODEL_A), LIVE);
    let full = world_where_b_has(Some(b2.clone()));
    assert_eq!(decide(&full, honest(&full)), Decision::Authorized);

    let mut trusted = honest(&full);
    let refutation = trusted
        .iter_mut()
        .find(|r| {
            matches!(&r.claim, Claim::Route { route, check: RouteCheck::GatewayRights, .. }
                if route.as_str() == "syn-route-b2")
        })
        .unwrap();
    refutation.verdict = Verdict::Refutes;
    let refutation = refutation.clone();

    let omitted = world_where_b_has(None);
    assert_held(decide(&omitted, trusted.clone()));

    let mut echoing_the_omission = honest(&omitted);
    echoing_the_omission.push(refutation);
    assert_held(decide(&omitted, echoing_the_omission));

    let mut unproven = b2;
    unproven.evidence.remove(&RouteCheck::Privacy);
    let shadowed = world_where_b_has(Some(unproven));
    assert_held(decide(&shadowed, trusted.clone()));

    assert_held(decide(&full, trusted));
}

/// Two trusted, current, supporting records put pool b behind different upstreams, so its
/// failure group is unknown.
#[test]
fn p4_conflicting_trusted_upstreams_hold() {
    let world = two_route_world(LIVE);
    let mut records = honest(&world);
    assert_eq!(decide(&world, records.clone()), Decision::Authorized);

    let b_upstream = records
        .iter()
        .find(|r| matches!(&r.claim, Claim::PoolUpstream { pool, .. } if pool.as_str() == "syn-pool-b"))
        .unwrap()
        .clone();
    let Claim::PoolUpstream { pool, .. } = b_upstream.claim.clone() else {
        unreachable!()
    };
    records.push(Record {
        claim: Claim::PoolUpstream {
            pool,
            upstream: UpstreamId::parse("syn-up-a").unwrap(),
        },
        ..b_upstream
    });
    assert_held(decide(&world, records));
}
