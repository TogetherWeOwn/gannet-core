#![allow(clippy::unwrap_used)]

mod common;

use std::collections::BTreeSet;

use common::{
    MODEL_A, MODEL_B, ai, book, compute_pools, contract, held_reasons, model, model_pool, pool,
    route, sale, singles, two_group_pools, world,
};
use gannet_eligibility::book::{Decision, SalesBook};
use gannet_eligibility::evidence::Basis;
use gannet_eligibility::quantity::{Quantities, Resource};
use gannet_eligibility::reason::Reason;
use gannet_eligibility::supply::{ModelId, Pool, Service, UpstreamId};
use gannet_eligibility::tier::Tier;

const SYN: Basis = Basis::Synthetic;
const AI: [Resource; 3] = Resource::AI;

fn t10_book() -> SalesBook {
    book(vec![
        singles("syn-t10-a", Tier::Usd20, 10),
        singles("syn-t10-b", Tier::Usd100, 4),
    ])
}

fn shortfall(lost: &str, resource: Resource, required: u64, available: u64) -> Reason {
    Reason::CapacityShortfall {
        service: model(MODEL_A),
        lost: Some(UpstreamId::parse(lost).unwrap()),
        resource,
        required,
        available,
    }
}

fn ai_of(q: Quantities) -> [u64; 3] {
    AI.map(|r| q[r])
}

#[test]
fn t10_example_book_demand_and_reserved_requirement() {
    let demand = t10_book().demand().unwrap();
    assert_eq!(ai_of(demand), [110, 11_000_000, 40]);
    assert_eq!(
        ai_of(demand.required_with_reserve().unwrap()),
        [138, 13_750_000, 50]
    );
}

#[test]
fn t10_exact_capacity_in_two_groups_does_not_pause() {
    let status = t10_book().status(&world(two_group_pools(ai(138, 13_750_000, 50), SYN), SYN));
    assert_eq!(status.pause, []);
}

#[test]
fn t10_one_less_in_either_group_pauses_with_exact_numbers() {
    let exact = ai(138, 13_750_000, 50);
    for (resource, required) in AI.into_iter().zip([138, 13_750_000, 50]) {
        for (short_pool, other_up) in [("syn-pool-a", "syn-up-b"), ("syn-pool-b", "syn-up-a")] {
            let mut pools = two_group_pools(exact, SYN);
            let short = pools
                .iter_mut()
                .find(|p| p.id.as_str() == short_pool)
                .unwrap();
            short.capacity[resource] -= 1;
            let status = t10_book().status(&world(pools, SYN));
            assert_eq!(
                status.pause,
                [shortfall(other_up, resource, required, required - 1)],
                "{} short in {short_pool}",
                resource.name()
            );
        }
    }
}

#[test]
fn t10_a_further_usd20_sale_is_held() {
    let decision = t10_book().preview(
        &sale("syn-buyer-1", Tier::Usd20, 1),
        &world(two_group_pools(ai(138, 13_750_000, 50), SYN), SYN),
        None,
    );
    let reasons = held_reasons(&decision);
    for lost in ["syn-up-a", "syn-up-b"] {
        assert!(reasons.contains(&shortfall(lost, Resource::AiRequestsPerMinute, 144, 138)));
    }
}

#[test]
fn t10_approved_mix_book_demand_and_reserved_requirement() {
    let mix = book(vec![
        singles("syn-mix-20", Tier::Usd20, 25),
        singles("syn-mix-100", Tier::Usd100, 5),
        singles("syn-mix-250", Tier::Usd250, 2),
        singles("syn-mix-500", Tier::Usd500, 1),
        singles("syn-mix-1000", Tier::Usd1000, 1),
        singles("syn-mix-2000", Tier::Usd2000, 1),
    ]);
    assert_eq!(mix.contracts().len(), 35);
    let demand = mix.demand().unwrap();
    assert_eq!(
        demand,
        Quantities([485, 48_500_000, 167, 102, 59, 270, 910, 37])
    );
    assert_eq!(
        demand.required_with_reserve().unwrap(),
        Quantities([607, 60_625_000, 209, 128, 74, 338, 1_138, 47])
    );
}

fn three_groups(big: usize) -> Vec<Pool> {
    let mut pools: Vec<_> = (1..=3)
        .map(|n| {
            let capacity = if n == big {
                ai(7, 625_000, 3)
            } else {
                ai(3, 300_000, 1)
            };
            model_pool(
                &format!("syn-pool-{n}"),
                &format!("syn-up-{n}"),
                capacity,
                SYN,
            )
        })
        .collect();
    pools.extend(compute_pools(SYN));
    pools
}

#[test]
fn t10_the_decision_names_the_group_whose_loss_causes_the_shortfall() {
    let buyer = sale("syn-buyer-1", Tier::Usd20, 1);
    let roomy = world(two_group_pools(ai(7, 625_000, 3), SYN), SYN);
    assert!(matches!(
        SalesBook::default().preview(&buyer, &roomy, None),
        Decision::Qualified { .. }
    ));
    for big in 1..=3 {
        let lost = format!("syn-up-{big}");
        let decision = SalesBook::default().preview(&buyer, &world(three_groups(big), SYN), None);
        assert_eq!(
            held_reasons(&decision),
            [
                shortfall(&lost, Resource::AiRequestsPerMinute, 7, 6),
                shortfall(&lost, Resource::AiTokensPerMinute, 625_000, 600_000),
                shortfall(&lost, Resource::AiStreams, 3, 2),
            ]
        );
    }
}

/// Any two of the groups have enough in total. The plan allows one call of 500,000 tokens, so two
/// groups must also be able to take the whole plan.
#[test]
fn t10_three_groups_with_room_for_any_loss_qualify() {
    let decide = |capacity| {
        let mut pools: Vec<_> = (1..=3)
            .map(|n| {
                model_pool(
                    &format!("syn-pool-{n}"),
                    &format!("syn-up-{n}"),
                    capacity,
                    SYN,
                )
            })
            .collect();
        pools.extend(compute_pools(SYN));
        let buyer = sale("syn-buyer-1", Tier::Usd20, 1);
        SalesBook::default().preview(&buyer, &world(pools, SYN), None)
    };
    let decision = decide(ai(5, 500_000, 2));
    assert!(matches!(decision, Decision::Qualified { .. }), "{decision}");

    assert_eq!(
        held_reasons(&decide(ai(4, 400_000, 2))),
        [Reason::CapacityStranded {
            service: model(MODEL_A),
            customers: 1,
            placed: 0,
        }]
    );
}

#[test]
fn t10_a_supplier_downgrade_pauses_sales_and_keeps_every_contract() {
    let accepted = t10_book();
    let before = accepted.contracts().clone();
    let fits = world(two_group_pools(ai(150, 15_000_000, 60), SYN), SYN);
    assert_eq!(accepted.status(&fits).pause, []);

    let mut pools = two_group_pools(ai(150, 15_000_000, 60), SYN);
    pools[1].capacity[Resource::AiRequestsPerMinute] = 100;
    let downgraded = world(pools, SYN);

    let status = accepted.status(&downgraded);
    assert_eq!(
        status.pause,
        [shortfall(
            "syn-up-a",
            Resource::AiRequestsPerMinute,
            138,
            100
        )]
    );
    assert_eq!(status.burst_headroom, Quantities::ZERO);
    assert_eq!(accepted.contracts(), &before);

    let new_sale = accepted.preview(&sale("syn-buyer-1", Tier::Usd20, 1), &downgraded, None);
    assert!(held_reasons(&new_sale).contains(&shortfall(
        "syn-up-a",
        Resource::AiRequestsPerMinute,
        144,
        100
    )));

    let seat_addition = accepted.preview(&sale("syn-t10-a-0", Tier::Usd20, 2), &downgraded, None);
    let reasons = held_reasons(&seat_addition);
    assert!(reasons.iter().all(|r| r.code() == "CAPACITY_SHORTFALL"));
    assert!(reasons.contains(&shortfall(
        "syn-up-a",
        Resource::AiRequestsPerMinute,
        139,
        100
    )));
    assert_eq!(accepted.contracts(), &before);
}

#[test]
fn t10_burst_headroom_is_worst_remaining_minus_required() {
    let mut pools = two_group_pools(ai(150, 15_000_000, 60), SYN);
    pools[0].capacity = ai(200, 20_000_000, 80);
    let status = t10_book().status(&world(pools, SYN));
    assert_eq!(status.pause, []);
    assert_eq!(
        status.burst_headroom,
        Quantities([12, 1_250_000, 10, 9_972, 9_977, 9_922, 99_780, 9_995])
    );
}

/// Each model alone must carry the book after losing either pool, so the models share what is
/// left. The pot never lets bursts eat into the base or the 20% reserve.
#[test]
fn t10_models_that_share_pools_share_one_burst_headroom() {
    let capacity = ai(100, 10_000_000, 50);
    let both_models = |id: &str, up: &str| {
        let routes = vec![
            route(&format!("{id}-a"), model(MODEL_A), SYN),
            route(&format!("{id}-b"), model(MODEL_B), SYN),
        ];
        pool(id, up, capacity, routes)
    };
    let mut pools = vec![
        both_models("syn-pool-a", "syn-up-a"),
        both_models("syn-pool-b", "syn-up-b"),
    ];
    pools.extend(compute_pools(SYN));
    let mut shared = world(pools, SYN);
    shared.catalog.insert(ModelId::parse(MODEL_B).unwrap());

    let accepted = book(vec![singles("syn-t10", Tier::Usd20, 10)]);
    let required = accepted.demand().unwrap().required_with_reserve().unwrap();
    let status = accepted.status(&shared);
    assert_eq!(status.pause, []);
    let rpm = Resource::AiRequestsPerMinute;
    assert_eq!(
        (
            accepted.demand().unwrap()[rpm],
            required[rpm],
            status.burst_headroom[rpm]
        ),
        (50, 63, 37)
    );
    for resource in Resource::AI {
        assert_eq!(
            required[resource] + status.burst_headroom[resource],
            capacity[resource],
            "{}",
            resource.name()
        );
    }

    let large = ai(1_000, 100_000_000, 500);
    let mut pools = two_group_pools(capacity, SYN);
    for (id, up) in [("syn-pool-c", "syn-up-c"), ("syn-pool-d", "syn-up-d")] {
        let routes = vec![route(&format!("{id}-b"), model(MODEL_B), SYN)];
        pools.push(pool(id, up, large, routes));
    }
    let mut separate = world(pools, SYN);
    separate.catalog.insert(ModelId::parse(MODEL_B).unwrap());
    assert_eq!(accepted.status(&separate).burst_headroom[rpm], 37);
}

#[test]
fn t10_burst_headroom_is_zero_whenever_sales_pause() {
    let mut pools = two_group_pools(ai(200, 20_000_000, 80), SYN);
    pools[0].capacity[Resource::AiRequestsPerMinute] = 137;
    let status = t10_book().status(&world(pools, SYN));
    assert_eq!(
        status.pause,
        [shortfall(
            "syn-up-b",
            Resource::AiRequestsPerMinute,
            138,
            137
        )]
    );
    assert_eq!(status.burst_headroom, Quantities::ZERO);

    let starved = t10_book().status(&world(two_group_pools(ai(1, 1, 1), SYN), SYN));
    assert!(!starved.pause.is_empty());
    assert_eq!(starved.burst_headroom, Quantities::ZERO);
}

#[test]
fn t10_no_eligible_pool_pauses_even_an_empty_book() {
    let status = SalesBook::default().status(&world(vec![], SYN));
    let services: BTreeSet<&Service> = held_services(&status.pause);
    assert_eq!(
        services,
        BTreeSet::from([&model(MODEL_A), &Service::Compute])
    );
}

fn held_services(reasons: &[Reason]) -> BTreeSet<&Service> {
    reasons
        .iter()
        .filter_map(|r| match r {
            Reason::CapacityShortfall {
                service,
                lost: None,
                ..
            } => Some(service),
            _ => None,
        })
        .collect()
}

#[test]
fn d5_every_offered_model_must_carry_the_whole_ai_demand_alone() {
    let both = |b_capacity| {
        let mut pools = two_group_pools(ai(7, 625_000, 3), SYN);
        for (id, up) in [("syn-pool-ba", "syn-up-a"), ("syn-pool-bb", "syn-up-b")] {
            let routes = vec![route(&format!("{id}-route"), model(MODEL_B), SYN)];
            pools.push(pool(id, up, b_capacity, routes));
        }
        let mut snapshot = world(pools, SYN);
        snapshot.catalog.insert(ModelId::parse(MODEL_B).unwrap());
        snapshot
    };
    let buyer = sale("syn-buyer-1", Tier::Usd20, 1);
    let decision = SalesBook::default().preview(&buyer, &both(ai(7, 625_000, 3)), None);
    assert!(matches!(decision, Decision::Qualified { .. }), "{decision}");

    let decision = SalesBook::default().preview(&buyer, &both(ai(6, 625_000, 3)), None);
    let reasons = held_reasons(&decision);
    assert!(reasons.iter().all(|r| matches!(
        r,
        Reason::CapacityShortfall { service, resource: Resource::AiRequestsPerMinute, .. }
            if *service == model(MODEL_B)
    )));
    assert_eq!(reasons.len(), 2);
}

fn exact_pools(required: Quantities, short: Option<Resource>) -> Vec<Pool> {
    let exact = Quantities(required.0.map(|q| q.max(1)));
    let mut first_model = exact;
    let mut first_compute = exact;
    match short {
        Some(r) if Resource::AI.contains(&r) => first_model[r] -= 1,
        Some(r) => first_compute[r] -= 1,
        None => {}
    }
    vec![
        model_pool("syn-pool-a", "syn-up-a", first_model, SYN),
        model_pool("syn-pool-b", "syn-up-b", exact, SYN),
        pool(
            "syn-pool-c1",
            "syn-up-c1",
            first_compute,
            vec![route("syn-pool-c1-route", Service::Compute, SYN)],
        ),
        pool(
            "syn-pool-c2",
            "syn-up-c2",
            exact,
            vec![route("syn-pool-c2-route", Service::Compute, SYN)],
        ),
    ]
}

#[test]
fn t10_every_tier_fits_exactly_reserved_supply_and_is_held_one_unit_short() {
    for tier in Tier::ALL {
        let required = contract(tier, 1)
            .entitlement()
            .unwrap()
            .required_with_reserve()
            .unwrap();
        let buyer = sale("syn-buyer-1", tier, 1);
        let preview = |short| {
            SalesBook::default().preview(&buyer, &world(exact_pools(required, short), SYN), None)
        };

        assert!(
            matches!(preview(None), Decision::Qualified { .. }),
            "{tier}: {}",
            preview(None)
        );
        for resource in Resource::ALL.into_iter().filter(|r| required[*r] > 0) {
            let (service, lost) = if Resource::AI.contains(&resource) {
                (model(MODEL_A), "syn-up-b")
            } else {
                (Service::Compute, "syn-up-c2")
            };
            let decision = preview(Some(resource));
            assert_eq!(
                held_reasons(&decision),
                [Reason::CapacityShortfall {
                    service,
                    lost: Some(UpstreamId::parse(lost).unwrap()),
                    resource,
                    required: required[resource],
                    available: required[resource] - 1,
                }],
                "{tier} short on {}",
                resource.name()
            );
        }
    }
}
