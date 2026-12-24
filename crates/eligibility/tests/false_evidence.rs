#![allow(clippy::unwrap_used)]

mod common;

use common::{
    MODEL_A, MODEL_B, ai, held_reasons, model, route, sale, two_group_pools, two_route_world, world,
};
use gannet_eligibility::book::{Decision, SalesBook};
use gannet_eligibility::evidence::{Basis, Evidence};
use gannet_eligibility::launch::LaunchCheck;
use gannet_eligibility::quantity::Resource;
use gannet_eligibility::reason::Reason;
use gannet_eligibility::supply::{Pool, PoolId, RouteCheck, RouteId, Service, UpstreamId};
use gannet_eligibility::tier::{Feature, Tier};

const SYN: Basis = Basis::Synthetic;

fn pools() -> Vec<Pool> {
    two_group_pools(ai(100, 10_000_000, 50), SYN)
}

fn second_route() -> RouteId {
    RouteId::parse("syn-pool-b-route").unwrap()
}

fn preview_usd20(pools: Vec<Pool>) -> Decision {
    SalesBook::default().preview(
        &sale("syn-buyer-1", Tier::Usd20, 1),
        &world(pools, SYN),
        None,
    )
}

fn route_reasons(reasons: &[Reason]) -> Vec<&Reason> {
    reasons
        .iter()
        .filter(|r| {
            matches!(
                r,
                Reason::RouteEvidenceMissing { .. }
                    | Reason::RouteEvidenceRefuted { .. }
                    | Reason::RouteCostUnknown { .. }
                    | Reason::RouteCostAboveScreen { .. }
            )
        })
        .collect()
}

fn lone_group_shortfall() -> Reason {
    Reason::CapacityShortfall {
        service: model(MODEL_A),
        lost: Some(UpstreamId::parse("syn-up-a").unwrap()),
        resource: Resource::AiRequestsPerMinute,
        required: 7,
        available: 0,
    }
}

#[test]
fn false_evidence_a_usd20_sale_qualifies_with_both_routes_fully_verified() {
    assert!(matches!(
        preview_usd20(pools()),
        Decision::Qualified {
            weakest: Basis::Synthetic,
            ..
        }
    ));
}

#[test]
fn false_evidence_any_missing_or_refuted_check_on_the_second_route_holds_the_sale() {
    assert_eq!(RouteCheck::required(&model(MODEL_A)), RouteCheck::ALL);
    for check in RouteCheck::ALL {
        for refuted in [false, true] {
            let mut broken = pools();
            let evidence = &mut broken[1].routes[0].evidence;
            let expected = if refuted {
                evidence.insert(check, Evidence::Refuted);
                Reason::RouteEvidenceRefuted {
                    route: second_route(),
                    check,
                }
            } else {
                evidence.remove(&check);
                Reason::RouteEvidenceMissing {
                    route: second_route(),
                    check,
                }
            };
            let decision = preview_usd20(broken);
            let reasons = held_reasons(&decision);
            assert_eq!(route_reasons(reasons), [&expected], "{decision}");
            assert!(reasons.contains(&lone_group_shortfall()), "{decision}");
        }
    }
}

#[test]
fn false_evidence_malformed_or_negative_evidence_never_unlocks_a_sale() {
    let mut both_refuted = pools();
    for p in &mut both_refuted[..2] {
        p.routes[0]
            .evidence
            .insert(RouteCheck::Privacy, Evidence::Refuted);
    }
    let decision = preview_usd20(both_refuted);
    assert!(
        held_reasons(&decision)
            .iter()
            .any(|r| matches!(r, Reason::CapacityShortfall { lost: None, .. }))
    );

    let mut unknown_cost = pools();
    unknown_cost[1].routes[0].cost_bp = None;
    let decision = preview_usd20(unknown_cost);
    assert_eq!(
        route_reasons(held_reasons(&decision)),
        [&Reason::RouteCostUnknown {
            route: second_route()
        }]
    );

    let mut misrouted = pools();
    misrouted[1].routes[0].service = model(MODEL_B);
    let decision = preview_usd20(misrouted);
    assert!(held_reasons(&decision).contains(&lone_group_shortfall()));

    let mut compute_evidence_only = pools();
    let compute_checks = RouteCheck::required(&Service::Compute);
    compute_evidence_only[1].routes[0]
        .evidence
        .retain(|check, _| compute_checks.contains(check));
    let decision = preview_usd20(compute_evidence_only);
    let missing: Vec<&Reason> = route_reasons(held_reasons(&decision));
    assert_eq!(
        missing,
        [
            &Reason::RouteEvidenceMissing {
                route: second_route(),
                check: RouteCheck::ExactVersion
            },
            &Reason::RouteEvidenceMissing {
                route: second_route(),
                check: RouteCheck::Capabilities
            },
            &Reason::RouteEvidenceMissing {
                route: second_route(),
                check: RouteCheck::Context
            },
        ]
    );
}

#[test]
fn false_evidence_refuted_launch_or_feature_evidence_holds_alongside_valid_routes() {
    let buyer = sale("syn-buyer-1", Tier::Usd100, 1);
    let mut world = two_route_world(SYN);
    world.launch.insert(LaunchCheck::Privacy, Evidence::Refuted);
    world
        .features
        .insert(Feature::NamedSnapshots, Evidence::Refuted);
    let decision = SalesBook::default().preview(&buyer, &world, None);
    assert_eq!(
        held_reasons(&decision),
        [
            Reason::LaunchCheckRefuted {
                check: LaunchCheck::Privacy
            },
            Reason::FeatureEvidenceRefuted {
                feature: Feature::NamedSnapshots
            },
        ]
    );
}

#[test]
fn false_evidence_a_refuted_upstream_on_any_route_leaves_its_pool_without_a_group() {
    let with_compute_upstream = |evidence| {
        let mut pools = pools();
        let mut compute = route("syn-pool-a-compute", Service::Compute, SYN);
        compute.evidence.insert(RouteCheck::Upstream, evidence);
        pools[0].routes.push(compute);
        preview_usd20(pools)
    };
    assert!(matches!(
        with_compute_upstream(Evidence::Verified(SYN)),
        Decision::Qualified { .. }
    ));

    let decision = with_compute_upstream(Evidence::Refuted);
    assert!(
        held_reasons(&decision).contains(&Reason::PoolUpstreamUnknown {
            pool: PoolId::parse("syn-pool-a").unwrap()
        }),
        "{decision}"
    );
}
