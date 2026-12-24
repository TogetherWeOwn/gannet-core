#![allow(clippy::unwrap_used)]

mod common;

use common::{MODEL_A, ai, model, model_pool, pool, route, upstream};
use gannet_eligibility::evidence::{Basis, Evidence};
use gannet_eligibility::quantity::{Quantities, Resource};
use gannet_eligibility::reason::Reason;
use gannet_eligibility::supply::{
    InputError, Pool, PoolId, RouteCheck, RouteId, Supply, UpstreamId,
};

const SYN: Basis = Basis::Synthetic;

fn usd20_single_seat() -> Quantities {
    ai(5, 500_000, 2)
}

fn shortfall(lost: Option<&str>, resource: Resource, required: u64, available: u64) -> Reason {
    Reason::CapacityShortfall {
        service: model(MODEL_A),
        lost: lost.map(|u| UpstreamId::parse(u).unwrap()),
        resource,
        required,
        available,
    }
}

fn reasons(pools: Vec<Pool>, demand: Quantities) -> Vec<Reason> {
    Supply::new(pools)
        .unwrap()
        .assess(&[model(MODEL_A)], &[demand])
        .unwrap()
        .reasons
}

#[test]
fn input_duplicate_pool_ids_are_rejected() {
    let pools = vec![
        model_pool("syn-pool-a", "syn-up-a", ai(1, 1, 1), SYN),
        pool("syn-pool-a", "syn-up-b", ai(1, 1, 1), vec![]),
    ];
    assert_eq!(
        Supply::new(pools),
        Err(InputError::DuplicatePool(
            PoolId::parse("syn-pool-a").unwrap()
        ))
    );
}

#[test]
fn input_duplicate_route_ids_are_rejected_across_pools() {
    let pools = vec![
        model_pool("syn-pool-a", "syn-up-a", ai(1, 1, 1), SYN),
        pool(
            "syn-pool-b",
            "syn-up-b",
            ai(1, 1, 1),
            vec![route("syn-pool-a-route", model(MODEL_A), SYN)],
        ),
    ];
    assert_eq!(
        Supply::new(pools),
        Err(InputError::DuplicateRoute(
            RouteId::parse("syn-pool-a-route").unwrap()
        ))
    );
}

#[test]
fn d5_exactly_the_reserved_requirement_passes_and_one_less_fails() {
    let demand = ai(110, 11_000_000, 40);
    let exact = ai(138, 13_750_000, 50);
    let both = vec![
        model_pool("syn-pool-a", "syn-up-a", exact, SYN),
        model_pool("syn-pool-b", "syn-up-b", exact, SYN),
    ];
    assert_eq!(reasons(both, demand), []);

    for (resource, required) in [
        (Resource::AiRequestsPerMinute, 138),
        (Resource::AiTokensPerMinute, 13_750_000),
        (Resource::AiStreams, 50),
    ] {
        let mut short = exact;
        short[resource] -= 1;
        let pools = vec![
            model_pool("syn-pool-a", "syn-up-a", short, SYN),
            model_pool("syn-pool-b", "syn-up-b", exact, SYN),
        ];
        assert_eq!(
            reasons(pools, demand),
            [shortfall(
                Some("syn-up-b"),
                resource,
                required,
                required - 1
            )]
        );
    }
}

#[test]
fn t10_two_routes_in_one_pool_count_its_capacity_once() {
    let shared = |capacity| {
        pool(
            "syn-pool-a",
            "syn-up-a",
            capacity,
            vec![
                route("syn-route-a1", model(MODEL_A), SYN),
                route("syn-route-a2", model(MODEL_A), SYN),
            ],
        )
    };
    let enough = vec![
        shared(ai(7, 625_000, 3)),
        model_pool("syn-pool-b", "syn-up-b", ai(100, 10_000_000, 50), SYN),
    ];
    assert_eq!(reasons(enough, usd20_single_seat()), []);

    let half = vec![
        shared(ai(4, 400_000, 2)),
        model_pool("syn-pool-b", "syn-up-b", ai(100, 10_000_000, 50), SYN),
    ];
    assert_eq!(
        reasons(half, usd20_single_seat()),
        [
            shortfall(Some("syn-up-b"), Resource::AiRequestsPerMinute, 7, 4),
            shortfall(
                Some("syn-up-b"),
                Resource::AiTokensPerMinute,
                625_000,
                400_000
            ),
            shortfall(Some("syn-up-b"), Resource::AiStreams, 3, 2),
        ]
    );
}

#[test]
fn t10_a_refuted_route_excludes_its_whole_pool_but_a_missing_one_does_not() {
    let shared = |second: Option<Evidence>| {
        let mut sibling = route("syn-route-a2", model(MODEL_A), SYN);
        match second {
            Some(evidence) => sibling.evidence.insert(RouteCheck::Funding, evidence),
            None => sibling.evidence.remove(&RouteCheck::Funding),
        };
        vec![
            pool(
                "syn-pool-a",
                "syn-up-a",
                ai(100, 10_000_000, 50),
                vec![route("syn-route-a1", model(MODEL_A), SYN), sibling],
            ),
            model_pool("syn-pool-b", "syn-up-b", ai(100, 10_000_000, 50), SYN),
        ]
    };
    assert_eq!(reasons(shared(None), usd20_single_seat()), []);

    let refuted = reasons(shared(Some(Evidence::Refuted)), usd20_single_seat());
    assert!(refuted.contains(&shortfall(
        Some("syn-up-b"),
        Resource::AiRequestsPerMinute,
        7,
        0
    )));
    assert!(refuted.contains(&Reason::RouteEvidenceRefuted {
        route: RouteId::parse("syn-route-a2").unwrap(),
        check: RouteCheck::Funding,
    }));
}

#[test]
fn t10_two_pools_behind_one_upstream_fail_together() {
    let pools = |second_upstream| {
        vec![
            model_pool("syn-pool-a1", "syn-up-a", ai(7, 625_000, 3), SYN),
            model_pool("syn-pool-a2", second_upstream, ai(7, 625_000, 3), SYN),
            model_pool("syn-pool-b", "syn-up-b", ai(4, 400_000, 2), SYN),
        ]
    };
    assert_eq!(reasons(pools("syn-up-c"), usd20_single_seat()), []);
    assert_eq!(
        reasons(pools("syn-up-a"), usd20_single_seat()),
        [
            shortfall(Some("syn-up-a"), Resource::AiRequestsPerMinute, 7, 4),
            shortfall(
                Some("syn-up-a"),
                Resource::AiTokensPerMinute,
                625_000,
                400_000
            ),
            shortfall(Some("syn-up-a"), Resource::AiStreams, 3, 2),
        ]
    );
}

fn lone_group_shortfalls() -> Vec<Reason> {
    vec![
        shortfall(Some("syn-up-a"), Resource::AiRequestsPerMinute, 7, 0),
        shortfall(Some("syn-up-a"), Resource::AiTokensPerMinute, 625_000, 0),
        shortfall(Some("syn-up-a"), Resource::AiStreams, 3, 0),
    ]
}

#[test]
fn t10_an_unknown_upstream_excludes_the_pool() {
    let pools = |up| {
        vec![
            model_pool("syn-pool-a", "syn-up-a", ai(7, 625_000, 3), SYN),
            Pool {
                upstream: up,
                ..model_pool("syn-pool-b", "syn-unused", ai(7, 625_000, 3), SYN)
            },
        ]
    };
    assert_eq!(
        reasons(pools(upstream("syn-up-b")), usd20_single_seat()),
        []
    );

    let mut expected = lone_group_shortfalls();
    expected.push(Reason::PoolUpstreamUnknown {
        pool: PoolId::parse("syn-pool-b").unwrap(),
    });
    assert_eq!(reasons(pools(None), usd20_single_seat()), expected);
}

#[test]
fn t10_zero_streams_capacity_excludes_the_pool() {
    let pools = |streams| {
        vec![
            model_pool("syn-pool-a", "syn-up-a", ai(7, 625_000, 3), SYN),
            model_pool("syn-pool-b", "syn-up-b", ai(7, 625_000, streams), SYN),
        ]
    };
    assert_eq!(reasons(pools(3), usd20_single_seat()), []);

    let mut expected = lone_group_shortfalls();
    expected.push(Reason::PoolCapacityUnknown {
        pool: PoolId::parse("syn-pool-b").unwrap(),
        resource: Resource::AiStreams,
    });
    assert_eq!(reasons(pools(0), usd20_single_seat()), expected);
}

#[test]
fn t10_cost_screen_admits_60_percent_and_rejects_more_or_unknown() {
    let pools = |cost_bp| {
        let mut b = model_pool("syn-pool-b", "syn-up-b", ai(7, 625_000, 3), SYN);
        b.routes[0].cost_bp = cost_bp;
        vec![
            model_pool("syn-pool-a", "syn-up-a", ai(7, 625_000, 3), SYN),
            b,
        ]
    };
    let route_b = RouteId::parse("syn-pool-b-route").unwrap();
    assert_eq!(reasons(pools(Some(6_000)), usd20_single_seat()), []);

    let mut expected = lone_group_shortfalls();
    expected.push(Reason::RouteCostAboveScreen {
        route: route_b.clone(),
        cost_bp: 6_001,
    });
    assert_eq!(reasons(pools(Some(6_001)), usd20_single_seat()), expected);

    let mut expected = lone_group_shortfalls();
    expected.push(Reason::RouteCostUnknown { route: route_b });
    assert_eq!(reasons(pools(None), usd20_single_seat()), expected);
}

#[test]
fn t10_no_eligible_pool_reports_every_resource_with_nothing_lost() {
    let got = reasons(vec![], usd20_single_seat());
    assert_eq!(
        got,
        [
            shortfall(None, Resource::AiRequestsPerMinute, 7, 0),
            shortfall(None, Resource::AiTokensPerMinute, 625_000, 0),
            shortfall(None, Resource::AiStreams, 3, 0),
        ]
    );
}
