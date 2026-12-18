//! The caller proposes the supply. Trusted records, not the proposal, decide which pool each
//! route reaches, which service it carries and which routes each pool has.
use super::common::*;
use super::{Live, NOW, proven, trusted};
use crate::book::{Decision, Sale, SalesBook, Snapshot};
use crate::evidence::Basis;
use crate::quantity::Quantities;
use crate::record::{Claim, DecisionId, Record, SourceId, Verdict};
use crate::supply::{ModelId, PoolId, Route, RouteCheck, RouteId, Service, UpstreamId};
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

/// Records of `truth`, except that every pool's route list is the one `proposal` gives. The
/// route's own records must then catch the lie.
fn echoing_route_lists(truth: &Snapshot, proposal: &Snapshot) -> Vec<Record> {
    let is_list = |r: &Record| matches!(r.claim, Claim::PoolRoutes { .. });
    let mut records = honest(truth);
    records.retain(|r| !is_list(r));
    records.extend(honest(proposal).into_iter().filter(is_list));
    records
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
    assert_held(decide(
        &relabelled,
        echoing_route_lists(&truth, &relabelled),
    ));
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
    assert_held(decide(&moved, echoing_route_lists(&truth, &moved)));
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

fn elsewhere(pool: &str, service: Service, check: RouteCheck) -> Claim {
    Claim::Route {
        pool: PoolId::parse(pool).unwrap(),
        route: RouteId::parse("syn-route-elsewhere").unwrap(),
        service,
        check,
    }
}

fn pool_b_upstream(upstream: &str) -> Claim {
    Claim::PoolUpstream {
        pool: PoolId::parse("syn-pool-b").unwrap(),
        upstream: UpstreamId::parse(upstream).unwrap(),
    }
}

#[test]
fn records_about_other_pools_or_services_or_without_standing_are_ignored() {
    let world = two_route_world(LIVE);
    let unrelated = [
        (
            "a refutation in a pool the caller does not count",
            trusted(
                elsewhere("syn-pool-other", model(MODEL_A), RouteCheck::GatewayRights),
                Verdict::Refutes,
            ),
        ),
        (
            "a refutation for a model the catalog does not sell",
            trusted(
                elsewhere("syn-pool-a", model(MODEL_B), RouteCheck::GatewayRights),
                Verdict::Refutes,
            ),
        ),
        (
            "a model refutation in a pool counted only for compute",
            trusted(
                elsewhere("syn-pool-c1", model(MODEL_A), RouteCheck::GatewayRights),
                Verdict::Refutes,
            ),
        ),
        (
            "another pool's upstream",
            trusted(
                Claim::PoolUpstream {
                    pool: PoolId::parse("syn-pool-other").unwrap(),
                    upstream: UpstreamId::parse("syn-up-a").unwrap(),
                },
                Verdict::Supports,
            ),
        ),
        (
            "a refutation of another upstream",
            trusted(pool_b_upstream("syn-up-a"), Verdict::Refutes),
        ),
        (
            "an untrusted contradiction",
            Record {
                source: SourceId::parse("syn-source-research").unwrap(),
                ..trusted(pool_b_upstream("syn-up-a"), Verdict::Supports)
            },
        ),
        (
            "an expired refutation",
            Record {
                valid_until: NOW,
                ..trusted(
                    elsewhere("syn-pool-a", model(MODEL_A), RouteCheck::GatewayRights),
                    Verdict::Refutes,
                )
            },
        ),
    ];
    for (name, record) in unrelated {
        let mut records = honest(&world);
        records.push(record);
        assert_eq!(decide(&world, records), Decision::Authorized, "{name}");
    }
}

#[test]
fn trusted_records_against_a_counted_pool_hold_whatever_their_decision_or_basis() {
    let world = two_route_world(LIVE);
    let another = || DecisionId::parse("syn-decision-2").unwrap();
    let against = [
        (
            trusted(
                elsewhere("syn-pool-a", model(MODEL_B), RouteCheck::Upstream),
                Verdict::Refutes,
            ),
            "RECORD_REFUTED route=syn-route-elsewhere check=upstream",
        ),
        (
            Record {
                decision: another(),
                basis: Basis::Research,
                ..trusted(
                    elsewhere("syn-pool-b", model(MODEL_A), RouteCheck::Region),
                    Verdict::Refutes,
                )
            },
            "RECORD_REFUTED route=syn-route-elsewhere check=region",
        ),
        (
            Record {
                decision: another(),
                basis: Basis::Simulation,
                ..trusted(pool_b_upstream("syn-up-a"), Verdict::Supports)
            },
            "RECORD_CONTRADICTED pool_upstream=syn-pool-b",
        ),
        (
            trusted(
                Claim::PoolCapacity {
                    pool: PoolId::parse("syn-pool-a").unwrap(),
                    capacity: ai(1, 1, 1),
                },
                Verdict::Supports,
            ),
            "RECORD_CONTRADICTED pool_capacity=syn-pool-a",
        ),
        (
            trusted(
                Claim::PoolRoutes {
                    pool: PoolId::parse("syn-pool-a").unwrap(),
                    routes: [
                        ("syn-pool-a-route", model(MODEL_A)),
                        ("syn-route-elsewhere", model(MODEL_B)),
                    ]
                    .into_iter()
                    .map(|(id, service)| (RouteId::parse(id).unwrap(), service))
                    .collect(),
                },
                Verdict::Supports,
            ),
            "RECORD_CONTRADICTED pool_routes=syn-pool-a",
        ),
    ];
    for (record, expected) in against {
        let mut records = honest(&world);
        records.push(record);
        let decision = decide(&world, records);
        let reasons: Vec<String> = held_reasons(&decision)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(reasons, [expected]);
    }
}

#[test]
fn a_hold_names_the_route_the_caller_left_out() {
    let mut pools = two_group_pools(capacity(), LIVE);
    let mut refuted = route("syn-route-b2", model(MODEL_A), LIVE);
    refuted.evidence.clear();
    pools[1].routes.push(refuted);
    let full = world(pools, LIVE);
    pools = two_group_pools(capacity(), LIVE);
    let omitted = world(pools, LIVE);

    let mut records = honest(&full);
    records.push(trusted(
        Claim::Route {
            pool: PoolId::parse("syn-pool-b").unwrap(),
            route: RouteId::parse("syn-route-b2").unwrap(),
            service: model(MODEL_A),
            check: RouteCheck::Isolation,
        },
        Verdict::Refutes,
    ));
    let decision = decide(&omitted, records);
    let reasons: Vec<String> = held_reasons(&decision)
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        reasons,
        [
            "RECORD_CONTRADICTED pool_routes=syn-pool-b",
            "RECORD_REFUTED route=syn-route-b2 check=isolation",
        ]
    );
}

/// The route the two-route world counts in pool a for model A.
const COUNTED: &str = "syn-pool-a-route";

/// Every kind of record that places `route` in `pool` for `service`.
fn placing(route: &str, pool: &str, service: &Service) -> [Claim; 4] {
    let pool = PoolId::parse(pool).unwrap();
    let route = RouteId::parse(route).unwrap();
    let check = |check| Claim::Route {
        pool: pool.clone(),
        route: route.clone(),
        service: service.clone(),
        check,
    };
    [
        check(RouteCheck::GatewayRights),
        check(RouteCheck::Upstream),
        Claim::RouteCost {
            pool: pool.clone(),
            route: route.clone(),
            service: service.clone(),
            cost_bp: 5_000,
        },
        Claim::PoolRoutes {
            pool,
            routes: [(route, service.clone())].into_iter().collect(),
        },
    ]
}

/// The honest records of `world` plus `record`, decided.
fn with(world: &Snapshot, record: Record) -> Decision {
    let mut records = honest(world);
    records.push(record);
    decide(world, records)
}

/// Decides every record alone and lists those whose outcome `expected` rejects.
fn unexpected(
    world: &Snapshot,
    records: impl IntoIterator<Item = Record>,
    expected: fn(&Decision) -> bool,
) -> Vec<String> {
    records
        .into_iter()
        .filter_map(|record| {
            let decision = with(world, record.clone());
            (!expected(&decision))
                .then(|| format!("{:?} {:?}: {decision}", record.verdict, record.claim))
        })
        .collect()
}

fn held(decision: &Decision) -> bool {
    matches!(decision, Decision::Held { .. })
}

fn authorized(decision: &Decision) -> bool {
    *decision == Decision::Authorized
}

/// Route ids are unique across pools. A record that places the counted route anywhere else
/// contradicts the caller, whichever pool it names and whether it supports or refutes.
#[test]
fn rr_a_trusted_record_placing_a_counted_route_elsewhere_holds_under_either_verdict() {
    let world = two_route_world(LIVE);
    assert_eq!(decide(&world, honest(&world)), Decision::Authorized);
    let elsewhere = [
        ("syn-pool-q", model(MODEL_A)),
        ("syn-pool-b", model(MODEL_A)),
        ("syn-pool-a", model(MODEL_B)),
        ("syn-pool-a", Service::Compute),
    ];
    let records = elsewhere.iter().flat_map(|(pool, service)| {
        placing(COUNTED, pool, service)
            .into_iter()
            .flat_map(|claim| {
                [Verdict::Supports, Verdict::Refutes].map(|verdict| trusted(claim.clone(), verdict))
            })
    });
    let missed = unexpected(&world, records, held);
    assert!(missed.is_empty(), "not held:\n{}", missed.join("\n"));
}

#[test]
fn rr_a_misplacing_record_holds_whatever_its_decision_or_basis() {
    let world = two_route_world(LIVE);
    let another = DecisionId::parse("syn-decision-2").unwrap();
    let records = [Basis::Research, Basis::Simulation, Basis::Synthetic]
        .into_iter()
        .flat_map(|basis| {
            let another = another.clone();
            placing(COUNTED, "syn-pool-q", &model(MODEL_A))
                .into_iter()
                .flat_map(move |claim| {
                    let another = another.clone();
                    [Verdict::Supports, Verdict::Refutes].map(|verdict| Record {
                        decision: another.clone(),
                        basis,
                        ..trusted(claim.clone(), verdict)
                    })
                })
        });
    let missed = unexpected(&world, records, held);
    assert!(missed.is_empty(), "not held:\n{}", missed.join("\n"));
}

/// The caller presents pool q with no capacity, so q is never counted. Records of q still bind
/// every route a counted pool lists, an unproven one included.
#[test]
fn rr_a_pool_the_caller_presents_but_does_not_count_still_binds_counted_routes() {
    let mut pools = two_group_pools(capacity(), LIVE);
    let q1 = route("syn-route-q1", model(MODEL_A), LIVE);
    pools.push(pool("syn-pool-q", "syn-up-q", Quantities::ZERO, vec![q1]));
    let mut unproven = route("syn-route-b2", model(MODEL_A), LIVE);
    unproven.evidence.remove(&RouteCheck::Privacy);
    pools[1].routes.push(unproven);
    let world = world(pools, LIVE);
    assert_eq!(decide(&world, honest(&world)), Decision::Authorized);

    let records = [COUNTED, "syn-route-b2"].into_iter().flat_map(|counted| {
        let list = Claim::PoolRoutes {
            pool: PoolId::parse("syn-pool-q").unwrap(),
            routes: ["syn-route-q1", counted]
                .into_iter()
                .map(|id| (RouteId::parse(id).unwrap(), model(MODEL_A)))
                .collect(),
        };
        [Verdict::Supports, Verdict::Refutes].map(|verdict| trusted(list.clone(), verdict))
    });
    let missed = unexpected(&world, records, held);
    assert!(missed.is_empty(), "not held:\n{}", missed.join("\n"));
}

#[test]
fn rr_records_about_other_route_ids_or_without_standing_do_not_hold() {
    let world = two_route_world(LIVE);
    let mut records = Vec::new();
    for service in [model(MODEL_A), Service::Compute] {
        for claim in placing("syn-route-elsewhere", "syn-pool-q", &service) {
            records
                .extend([Verdict::Supports, Verdict::Refutes].map(|v| trusted(claim.clone(), v)));
        }
    }
    let [gateway, _, cost, _] = placing("syn-route-elsewhere", "syn-pool-a", &model(MODEL_B));
    for claim in [gateway, cost] {
        records.extend([Verdict::Supports, Verdict::Refutes].map(|v| trusted(claim.clone(), v)));
    }
    for claim in placing(COUNTED, "syn-pool-q", &model(MODEL_A)) {
        for verdict in [Verdict::Supports, Verdict::Refutes] {
            records.push(Record {
                valid_until: NOW,
                ..trusted(claim.clone(), verdict)
            });
            records.push(Record {
                source: SourceId::parse("syn-source-research").unwrap(),
                ..trusted(claim.clone(), verdict)
            });
        }
    }
    let wrongly_held = unexpected(&world, records, authorized);
    assert!(
        wrongly_held.is_empty(),
        "held:\n{}",
        wrongly_held.join("\n")
    );
}
