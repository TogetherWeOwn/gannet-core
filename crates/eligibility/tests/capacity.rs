mod common;

use std::collections::BTreeSet;

use common::{
    MODEL_A, MODEL_B, ai, authority, book, compute_pools, contract, held_reasons, model,
    model_pool, pool, route, sale, singles, two_group_pools, world,
};
use gannet_eligibility::book::{Decision, SalesBook};
use gannet_eligibility::evidence::Basis;
use gannet_eligibility::quantity::{Quantities, Resource};
use gannet_eligibility::reason::Reason;
use gannet_eligibility::supply::{ModelId, Pool, Service, UpstreamId};
use gannet_eligibility::tier::Tier;

const SYN: Basis = Basis::Synthetic;
const AI: [Resource; 3] = Resource::AI;

/// T10: 10 x $20 and 4 x $100 single seats.
fn t10_book() -> SalesBook {
    book(vec![
        singles("syn-t10-a", Tier::Usd20, 10),
        singles("syn-t10-b", Tier::Usd100, 4),
    ])
}

fn shortfall(lost: &str, resource: Resource, required: u64, available: u64) -> Reason {
    Reason::CapacityShortfall {
        service: model(MODEL_A),
        lost: Some(UpstreamId::new(lost)),
        resource,
        required,
        available,
    }
}

fn ai_of(q: Quantities) -> [u64; 3] {
    AI.map(|r| q[r])
}

#[test]
fn t10_t10_book_demand_and_reserved_requirement() {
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
            let short = pools.iter_mut().find(|p| p.id.0 == short_pool).unwrap();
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

#[test]
fn t10_three_groups_with_room_for_any_loss_qualify() {
    let mut pools: Vec<_> = (1..=3)
        .map(|n| {
            model_pool(
                &format!("syn-pool-{n}"),
                &format!("syn-up-{n}"),
                ai(4, 400_000, 2),
                SYN,
            )
        })
        .collect();
    pools.extend(compute_pools(SYN));
    let decision = SalesBook::default().preview(
        &sale("syn-buyer-1", Tier::Usd20, 1),
        &world(pools, SYN),
        None,
    );
    assert!(matches!(decision, Decision::Qualified { .. }), "{decision}");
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
    assert_eq!(
        status.burst_headroom.keys().cloned().collect::<Vec<_>>(),
        [model(MODEL_A), Service::Compute]
    );
    assert!(
        status
            .burst_headroom
            .values()
            .all(|q| *q == Quantities::ZERO)
    );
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
    // Losing syn-up-a leaves 150 / 15_000_000 / 60 against 138 / 13_750_000 / 50.
    assert_eq!(
        status.burst_headroom[&model(MODEL_A)],
        ai(12, 1_250_000, 10)
    );
    // Compute: 10_000 / 10_000 / 10_000 / 100_000 / 10_000 left against 28 / 23 / 78 / 220 / 5.
    assert_eq!(
        status.burst_headroom[&Service::Compute],
        Quantities([0, 0, 0, 9_972, 9_977, 9_922, 99_780, 9_995])
    );
}

#[test]
fn t10_accepting_a_base_sale_lowers_burst_headroom() {
    let live = Basis::Measured;
    let snapshot = world(two_group_pools(ai(150, 15_000_000, 60), live), live);
    let mut accepted = t10_book();
    let before = accepted.status(&snapshot).burst_headroom[&model(MODEL_A)];
    assert_eq!(before, ai(12, 1_250_000, 10));

    let decision = accepted.commit(
        &sale("syn-buyer-1", Tier::Usd20, 1),
        &snapshot,
        Some(&authority(&[Tier::Usd20])),
    );
    assert_eq!(decision, Decision::Authorized);
    // 115 / 11_500_000 / 42 requires 144 / 14_375_000 / 53.
    assert_eq!(
        accepted.status(&snapshot).burst_headroom[&model(MODEL_A)],
        ai(6, 625_000, 7)
    );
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
    assert!(
        status
            .burst_headroom
            .values()
            .all(|q| *q == Quantities::ZERO)
    );

    let starved = t10_book().status(&world(two_group_pools(ai(1, 1, 1), SYN), SYN));
    assert!(!starved.pause.is_empty());
    assert!(
        starved
            .burst_headroom
            .values()
            .all(|q| *q == Quantities::ZERO)
    );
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
        snapshot.catalog.insert(ModelId::new(MODEL_B));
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

/// Two model groups and two compute groups, each sized exactly at the tier's reserved
/// requirement. `short` takes one unit from the first pool that carries that resource.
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
                    lost: Some(UpstreamId::new(lost)),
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
