//! After each upstream loss, the pools that remain must serve the book and the sale together.
//!
//! Expected results are worked out by hand or found by trying every choice, never by the crate.
#![allow(clippy::unwrap_used)]

mod common;

use std::collections::BTreeMap;

use common::{
    MODEL_A, MODEL_B, ai, ample, book, codes, compute_pools, contract, every_customer_fits,
    held_reasons, holds, model, model_pool, pool, route, sale, singles, world,
};
use gannet_eligibility::book::{Decision, Sale, SalesBook, Snapshot, SupplyStatus};
use gannet_eligibility::evidence::Basis;
use gannet_eligibility::money::Overflow;
use gannet_eligibility::quantity::{Quantities, Resource};
use gannet_eligibility::reason::Reason;
use gannet_eligibility::supply::{Assessment, ModelId, Pool, Service, Supply, UpstreamId};
use gannet_eligibility::tier::{Contract, Tier};

const SYN: Basis = Basis::Synthetic;
const RPM: Resource = Resource::AiRequestsPerMinute;
const TPM: Resource = Resource::AiTokensPerMinute;

/// One accepted contract on every plan.
fn one_of_each() -> SalesBook {
    book(
        Tier::ALL
            .into_iter()
            .map(|tier| singles(&format!("syn-base-{tier}"), tier, 1))
            .collect(),
    )
}

/// What `one_of_each` and one new contract on `tier` need, reserve included.
fn needed_with(tier: Tier) -> Quantities {
    let demand = one_of_each().demand().unwrap();
    demand
        .checked_add(&tier.single_seat())
        .unwrap()
        .required_with_reserve()
        .unwrap()
}

/// What `customers` need together, reserve included.
fn required(customers: &[Quantities]) -> Quantities {
    customers
        .iter()
        .fold(Quantities::ZERO, |sum, c| sum.checked_add(c).unwrap())
        .required_with_reserve()
        .unwrap()
}

/// `every_customer_fits` with each pool behind its own upstream.
fn all_fit(
    service: &Service,
    capacities: &[Quantities],
    customers: &[Quantities],
    extra: &Quantities,
) -> bool {
    let pools: Vec<_> = ('a'..)
        .zip(capacities)
        .map(|(x, &capacity)| (x.to_string(), capacity))
        .collect();
    every_customer_fits(service.resources(), &pools, customers, extra)
}

fn compute(machines: u64, minute: u64, hour: u64, day: u64, slots: u64) -> Quantities {
    Quantities([0, 0, 0, machines, minute, hour, day, slots])
}

/// Pools a, b, c and so on, each behind its own upstream, for `service`.
fn pools(service: &Service, capacities: &[Quantities]) -> Vec<Pool> {
    ('a'..)
        .zip(capacities)
        .map(|(x, &capacity)| {
            let id = format!("syn-pool-{x}");
            let routes = vec![route(&format!("{id}-route"), service.clone(), SYN)];
            pool(&id, &format!("syn-up-{x}"), capacity, routes)
        })
        .collect()
}

/// A world where only `service` depends on `capacities` and the other service has plenty.
fn world_of(service: &Service, capacities: &[Quantities]) -> Snapshot {
    let mut all = pools(service, capacities);
    match service {
        Service::Model(_) => all.extend(compute_pools(SYN)),
        Service::Compute => {
            all.push(model_pool("syn-pool-m1", "syn-up-m1", ample(), SYN));
            all.push(model_pool("syn-pool-m2", "syn-up-m2", ample(), SYN));
        }
    }
    world(all, SYN)
}

fn sell(tier: Tier, snapshot: &Snapshot) -> Decision {
    one_of_each().preview(&sale("syn-buyer-1", tier, 1), snapshot, None)
}

fn stranded(service: &Service, customers: u64, placed: u64) -> Reason {
    Reason::CapacityStranded {
        service: service.clone(),
        customers,
        placed,
    }
}

fn assert_qualified(decision: &Decision, case: &str) {
    assert!(
        matches!(decision, Decision::Qualified { .. }),
        "{case}: {decision}"
    );
}

/// Pool a is ample. Without it, b has the requests and c has the tokens, or b has the machines
/// and c has the starts. Neither has room for the largest plan.
fn lopsided() -> [(Service, [Quantities; 3]); 2] {
    [
        (
            model(MODEL_A),
            [ample(), ai(900, 2_000_000, 300), ai(12, 90_000_000, 300)],
        ),
        (
            Service::Compute,
            [
                ample(),
                compute(400, 3, 20, 60, 400),
                compute(5, 200, 1_000, 5_000, 400),
            ],
        ),
    ]
}

#[test]
fn failover_limits_no_remaining_pool_can_use_together_hold_every_tier() {
    for (service, capacities) in lopsided() {
        let snapshot = world_of(&service, &capacities);
        let status = one_of_each().status(&snapshot);
        assert_eq!(status.pause, [stranded(&service, 6, 0)]);
        assert_eq!(status.burst_headroom, Quantities::ZERO, "{service}");
        for tier in Tier::ALL {
            assert_eq!(
                held_reasons(&sell(tier, &snapshot)),
                [stranded(&service, 7, 0)],
                "{service} {tier}"
            );
        }
    }
}

/// Without pool a, pool b is short of one limit and pool c of another. The smallest amount in c
/// that leaves room for every customer and the reserve qualifies, and one less holds the sale.
#[test]
fn failover_different_limits_that_fit_exactly_qualify_and_one_less_holds() {
    let plan = Tier::Usd500.single_seat();
    let accepted = book(vec![
        singles("syn-base-a", Tier::Usd100, 1),
        singles("syn-base-b", Tier::Usd500, 1),
    ]);
    for (service, first, second) in [
        (model(MODEL_A), RPM, TPM),
        (Service::Compute, Resource::StartsPerDay, Resource::Machines),
    ] {
        for tier in Tier::ALL {
            let customers = [Tier::Usd100, Tier::Usd500, tier].map(Tier::single_seat);
            let needed = required(&customers)[second];
            let with = |in_c| {
                let [mut b, mut c] = [ample(), ample()];
                b[first] = plan[first];
                c[second] = in_c;
                [ample(), b, c]
            };
            let fits = |in_c| all_fit(&service, &with(in_c), &customers, &Quantities::ZERO);
            let exact = match service {
                // The requests that b has left carry no more tokens than the $500 plan.
                Service::Model(_) => needed - plan[second],
                Service::Compute => (1..=needed).find(|&n| fits(n)).unwrap(),
            };
            assert!(fits(exact) && !fits(exact - 1), "{service} {tier}");

            let decide = |in_c| {
                let buyer = sale("syn-buyer-1", tier, 1);
                accepted.preview(&buyer, &world_of(&service, &with(in_c)), None)
            };
            assert_qualified(&decide(exact), &format!("{service} {tier}"));
            assert_eq!(
                codes(&decide(exact - 1)),
                ["CAPACITY_STRANDED"].into(),
                "{service} {tier}"
            );
        }
    }
}

#[test]
fn failover_one_limit_split_unevenly_still_counts_in_full() {
    for tier in Tier::ALL {
        let needed = needed_with(tier);
        for (service, resources) in [
            (model(MODEL_A), Resource::AI.as_slice()),
            (Service::Compute, Resource::COMPUTE.as_slice()),
        ] {
            for &split in resources {
                let with = |short| {
                    let [mut b, mut c] = [ample(), ample()];
                    b[split] = needed[split] / 3;
                    c[split] = needed[split] - b[split] - short;
                    world_of(&service, &[ample(), b, c])
                };
                let case = format!("{tier} {}", split.name());
                assert_qualified(&sell(tier, &with(0)), &case);
                assert_eq!(
                    held_reasons(&sell(tier, &with(1))),
                    [Reason::CapacityShortfall {
                        service: service.clone(),
                        lost: UpstreamId::parse("syn-up-a").ok(),
                        resource: split,
                        required: needed[split],
                        available: needed[split] - 1,
                    }],
                    "{case}"
                );
            }
        }
    }
}

/// Any two of three equal suppliers carry the book when each has a little more than half the
/// need. Exact halves can cut through a customer.
#[test]
fn failover_three_even_suppliers_qualify_every_tier_until_one_is_lost_or_downgraded() {
    for tier in Tier::ALL {
        let bit_over_half = Quantities(needed_with(tier).0.map(|q| (q * 53).div_ceil(100)));
        for service in [model(MODEL_A), Service::Compute] {
            let case = format!("{service} {tier}");
            assert_qualified(&sell(tier, &world_of(&service, &[bit_over_half; 3])), &case);

            let after_loss = sell(tier, &world_of(&service, &[bit_over_half; 2]));
            assert!(
                held_reasons(&after_loss)
                    .iter()
                    .all(|r| r.code() == "CAPACITY_SHORTFALL"),
                "{case}: {after_loss}"
            );
        }
    }

    let accepted = one_of_each();
    let service = model(MODEL_A);
    let roomy = ai(210, 21_000_000, 70);
    assert_eq!(accepted.status(&world_of(&service, &[roomy; 3])).pause, []);

    // Two different downgrades leave 354 requests and 36 million tokens after losing a. The book
    // and its reserve need 344 and 34,375,000. But b carries only 144 requests and c the tokens of
    // 150. Beside the reserve of 69, that is the 225 requests of the three largest plans.
    let downgraded = [roomy, ai(144, 21_000_000, 70), ai(210, 15_000_000, 70)];
    let status = accepted.status(&world_of(&service, &downgraded));
    assert_eq!(status.pause, [stranded(&service, 6, 3)]);
    assert_eq!(status.burst_headroom, Quantities::ZERO);
    assert_eq!(accepted.contracts().len(), 6);
}

/// Two contracts of one plan on four equal suppliers. One supplier is lost, then one limit of
/// another is cut to about a third. The sale of a third contract, the pause, the reserve and the
/// burst must match a search through every choice at each step, on every plan and limit.
#[test]
fn failover_every_tier_and_limit_matches_every_choice_after_a_loss_and_a_downgrade() {
    let mut outcomes: BTreeMap<&str, u32> = BTreeMap::new();
    for tier in Tier::ALL {
        let plan = tier.single_seat();
        let accepted = book(vec![singles("syn-base", tier, 2)]);
        let each = Quantities(plan.0.map(|q| (q * 19).div_ceil(10).max(1)));
        for service in [model(MODEL_A), Service::Compute] {
            for &limit in service.resources() {
                let mut cut = each;
                cut[limit] = (each[limit] * 7 / 19).max(1);
                for (step, capacities) in [
                    ("before", vec![each; 4]),
                    ("lost", vec![each; 3]),
                    ("cut", vec![each, each, cut]),
                ] {
                    let case = format!("{service} {tier} {} {step}", limit.name());
                    let snapshot = world_of(&service, &capacities);
                    let fits = |customers: &[_], extra: &_| {
                        all_fit(&service, &capacities, customers, extra)
                    };

                    let buyer = sale("syn-buyer-1", tier, 1);
                    let sold = match accepted.preview(&buyer, &snapshot, None) {
                        Decision::Held { .. } => "held",
                        _ => "sold",
                    };
                    let expected = fits(&[plan; 3], &Quantities::ZERO);
                    assert_eq!(sold == "sold", expected, "{case}");

                    let status = accepted.status(&snapshot);
                    let paused = !status.pause.is_empty();
                    assert_eq!(paused, !fits(&[plan; 2], &Quantities::ZERO), "{case}");
                    let burst = status.burst_headroom;
                    let mut one_service = Quantities::ZERO;
                    for &r in service.resources() {
                        one_service[r] = burst[r];
                    }
                    if paused {
                        assert_eq!(burst, Quantities::ZERO, "{case}");
                    } else {
                        assert!(fits(&[plan; 2], &one_service), "{case}: {burst:?}");
                    }
                    for outcome in [
                        sold,
                        if paused { "paused" } else { "open" },
                        if one_service == Quantities::ZERO {
                            "no burst"
                        } else {
                            "burst"
                        },
                    ] {
                        *outcomes.entry(outcome).or_default() += 1;
                    }
                }
            }
        }
    }
    // Every outcome was reached.
    assert!(
        outcomes.len() == 6 && outcomes.values().all(|&n| n > 40),
        "{outcomes:?}"
    );
}

#[test]
fn failover_pools_behind_one_upstream_are_lost_as_one_group() {
    let service = model(MODEL_A);
    let sold = |ups: [&str; 4], capacities: [Quantities; 4]| {
        let mut all = pools(&service, &capacities);
        for (pool, up) in all.iter_mut().zip(ups) {
            pool.upstream = UpstreamId::parse(up).ok();
        }
        all.extend(compute_pools(SYN));
        let buyer = sale("syn-buyer-1", Tier::Usd20, 1);
        SalesBook::default().preview(&buyer, &world(all, SYN), None)
    };
    let two_groups = ["syn-up-a", "syn-up-a", "syn-up-b", "syn-up-b"];
    let [whole, half] = [ai(7, 625_000, 3), ai(4, 400_000, 2)];
    assert_qualified(
        &sold(two_groups, [whole, half, half, whole]),
        "one whole pool each",
    );
    assert_qualified(
        &sold(
            ["syn-up-a", "syn-up-b", "syn-up-c", "syn-up-d"],
            [whole, whole, half, half],
        ),
        "two whole pools behind different upstreams",
    );
    // Both whole pools go at once, and neither half takes a call of the whole plan.
    assert_eq!(
        held_reasons(&sold(two_groups, [whole, whole, half, half])),
        [stranded(&service, 1, 0)]
    );
    assert!(matches!(
        held_reasons(&sold(two_groups, [whole, whole, ai(1, 1, 1), ai(5, 624_998, 1)])),
        [
            Reason::CapacityShortfall { resource: RPM, required: 7, available: 6, lost: Some(up), .. },
            Reason::CapacityShortfall { resource: TPM, required: 625_000, available: 624_999, .. },
            Reason::CapacityShortfall { resource: Resource::AiStreams, required: 3, available: 2, .. },
        ] if up.as_str() == "syn-up-a"
    ));
}

#[test]
fn failover_every_model_needs_pools_that_work_together() {
    let [(_, capacities), _] = lopsided();
    let mut snapshot = world_of(&model(MODEL_A), &[ample(), ample()]);
    let mut all: Vec<Pool> = pools(&model(MODEL_A), &[ample(), ample()]);
    all.extend(compute_pools(SYN));
    for (x, capacity) in ('x'..).zip(capacities) {
        let routes = vec![route(&format!("syn-route-{x}"), model(MODEL_B), SYN)];
        all.push(pool(
            &format!("syn-pool-{x}"),
            &format!("syn-up-{x}"),
            capacity,
            routes,
        ));
    }
    snapshot.supply = Supply::new(all).unwrap();
    assert_qualified(&sell(Tier::Usd20, &snapshot), "model b is not offered");
    snapshot.catalog.insert(ModelId::parse(MODEL_B).unwrap());
    assert_eq!(
        held_reasons(&sell(Tier::Usd20, &snapshot)),
        [stranded(&model(MODEL_B), 7, 0)]
    );
}

/// Once pool z is lost, pool a takes only customer x, for model a, and pool b takes only customer
/// y, for model b. The pool that serves both models must then take x for model b, so y has no pool
/// for model a. Each model has room on its own.
#[test]
fn failover_two_models_cannot_both_count_on_one_shared_pool() {
    let [x, y] = [ai(10, 1_000_000, 2), ai(5, 500_000, 6)];
    let assessed = |services: &[Service], shared: Quantities| {
        let pool_for = |name: &str, capacity, models: &[&str]| {
            let routes = models
                .iter()
                .map(|m| route(&format!("syn-route-{name}-{m}"), model(m), SYN))
                .collect();
            pool(
                &format!("syn-pool-{name}"),
                &format!("syn-up-{name}"),
                capacity,
                routes,
            )
        };
        Supply::new(vec![
            pool_for("a", ai(14, 1_375_000, 4), &[MODEL_A]),
            pool_for("b", ai(9, 875_000, 8), &[MODEL_B]),
            pool_for("shared", shared, &[MODEL_A, MODEL_B]),
            pool_for("z", ample(), &[MODEL_A, MODEL_B]),
        ])
        .unwrap()
        .assess(services, &[x, y])
        .unwrap()
        .reasons
    };
    let either = ai(10, 1_000_000, 6);
    let both = ai(15, 1_500_000, 8);
    let models = [model(MODEL_A), model(MODEL_B)];
    assert_eq!(assessed(&models[..1], either), []);
    assert_eq!(assessed(&models[1..], either), []);
    assert_eq!(assessed(&models, either), [stranded(&models[0], 2, 1)]);
    assert_eq!(assessed(&models, both), []);
}

/// The assessment of a book with these customers.
fn assess_book(
    service: &Service,
    capacities: &[Quantities],
    customers: &[Quantities],
) -> Assessment {
    Supply::new(pools(service, capacities))
        .unwrap()
        .assess(std::slice::from_ref(service), customers)
        .unwrap()
}

/// The assessment of a book with one customer.
fn assess(service: &Service, capacities: &[Quantities], customer: &Quantities) -> Assessment {
    assess_book(service, capacities, &[*customer])
}

/// A $20 customer needs 5 requests, 500,000 tokens and 2 streams. Its reserve is 2, 125,000 and 1.
/// After losing pool a, only pool b has room for the customer.
#[test]
fn failover_burst_room_is_one_pool_beside_the_customer_and_the_reserve_it_must_keep() {
    let plan = Tier::Usd20.single_seat();
    for (left, burst) in [
        // Pool c keeps the reserve, so b offers all it has left.
        (
            vec![ai(20, 900_000, 8), ai(20, 190_000, 8)],
            ai(15, 400_000, 6),
        ),
        // Pool c keeps half of the reserve. Half a request and half a stream in b count as one.
        (
            vec![ai(20, 900_000, 8), ai(20, 62_500, 8)],
            ai(14, 337_500, 5),
        ),
        // The reserve takes the last request, so tokens alone are no room for a call.
        (vec![ai(7, 9_000_000, 9)], Quantities::ZERO),
    ] {
        let capacities = [&[ample()], left.as_slice()].concat();
        let assessment = assess(&model(MODEL_A), &capacities, &plan);
        assert_eq!(assessment.reasons, [], "{left:?}");
        assert_eq!(assessment.burst_headroom, burst, "{left:?}");
        assert!(all_fit(&model(MODEL_A), &capacities, &[plan], &burst));
    }
}

/// The whole burst fits in one pool as a seventh customer does, beside one contract on every plan
/// and their reserve.
#[test]
fn failover_the_whole_burst_fits_beside_a_book_split_between_pools() {
    let plans = Tier::ALL.map(Tier::single_seat);
    let needed = required(&plans);
    for (service, capacities) in [
        (
            model(MODEL_A),
            [ample(), ai(300, 30_000_000, 200), ai(250, 45_000_000, 90)],
        ),
        (model(MODEL_A), [ai(300, 30_000_000, 100); 3]),
        (
            Service::Compute,
            [
                ample(),
                compute(90, 20, 150, 500, 60),
                compute(40, 35, 120, 700, 25),
            ],
        ),
    ] {
        let limits = service.resources();
        let covers = |pool: &Quantities| limits.iter().all(|&r| pool[r] >= needed[r]);
        assert!(
            !capacities[1..].iter().any(covers),
            "no pool left has it all"
        );
        let assessment = assess_book(&service, &capacities, &plans);
        assert_eq!(assessment.reasons, [], "{service}");
        let burst = assessment.burst_headroom;
        assert!(limits.iter().all(|&r| burst[r] > 0), "{service} {burst:?}");
        assert!(all_fit(&service, &capacities, &plans, &burst), "{service}");
    }
}

/// Every mix of whole calls that uses up `tokens` steps in at most `calls` calls, largest first.
fn mixes(tokens: u64, calls: u64, largest: u64) -> Vec<Vec<u64>> {
    if tokens == 0 {
        return vec![vec![]];
    }
    if calls == 0 {
        return vec![];
    }
    let mut all = Vec::new();
    for first in 1..=largest.min(tokens) {
        for rest in mixes(tokens - first, calls - 1, first) {
            all.push([vec![first], rest].concat());
        }
    }
    all
}

/// Whether each call can go whole to one of the pools `left` with room for `reserve` to spare.
fn mix_fits(calls: &[u64], left: &mut [Quantities], reserve: &Quantities) -> bool {
    let Some((&tokens, rest)) = calls.split_first() else {
        let room: Vec<_> = left.iter().copied().map(Some).collect();
        return holds(&Resource::AI, &room, reserve);
    };
    (0..left.len()).any(|i| {
        if left[i][RPM] == 0 || left[i][TPM] < tokens {
            return false;
        }
        left[i][RPM] -= 1;
        left[i][TPM] -= tokens;
        let fits = mix_fits(rest, left, reserve);
        left[i][RPM] += 1;
        left[i][TPM] += tokens;
        fits
    })
}

/// Four rules on every two or three small pools that can remain for one $20 contract. A world can
/// serve the contract when every mix of its calls has a pool for each whole call and room for the
/// reserve, chosen with every size known in advance. Only the rule of this crate never sells a
/// world that cannot. Tokens count in steps of 50,000.
#[test]
fn failover_only_whole_customers_never_oversell_small_pools() {
    const STEP: u64 = 50_000;
    let service = model(MODEL_A);
    let booked = Tier::Usd20.single_seat();
    let required = required(&[booked]);
    let reserve = Quantities(std::array::from_fn(|r| required.0[r] - booked.0[r]));
    assert_eq!(Resource::AI.map(|r| reserve[r]), [2, 125_000, 1]);
    let peaks = mixes(booked[TPM] / STEP, booked[RPM], booked[TPM] / STEP);
    assert_eq!(peaks.len(), 30);
    let serves = |left: &[Quantities], burst: &[u64]| {
        peaks.iter().all(|mix| {
            let calls: Vec<u64> = mix
                .iter()
                .map(|steps| steps * STEP)
                .chain(burst.iter().copied())
                .collect();
            mix_fits(&calls, &mut left.to_vec(), &reserve)
        })
    };

    let mut sizes = Vec::new();
    for requests in [2, 3, 5, 7] {
        sizes.extend([3, 5, 6, 8, 10, 13, 20].map(|steps| ai(requests, steps * STEP, 3)));
    }
    let mut pairs = Vec::new();
    let mut triples = Vec::new();
    for (i, &b) in sizes.iter().enumerate() {
        for (j, &c) in sizes.iter().enumerate().skip(i) {
            pairs.push(vec![b, c]);
            triples.extend(sizes[j..].iter().map(|&d| vec![b, c, d]));
        }
    }

    for (worlds, expected) in [
        (
            pairs,
            Counts {
                worlds: 406,
                good: 159,
                totals_oversell: 73,
                shares_oversell: 17,
                one_pool: 55,
                sold: 153,
                burst: 125,
            },
        ),
        (
            triples,
            Counts {
                worlds: 4_060,
                good: 3_042,
                totals_oversell: 837,
                shares_oversell: 584,
                one_pool: 784,
                sold: 2_036,
                burst: 2_036,
            },
        ),
    ] {
        let mut counts = Counts::default();
        for left in worlds {
            let good = serves(&left, &[]);
            let sum = left
                .iter()
                .fold(Quantities::ZERO, |sum, p| sum.checked_add(p).unwrap());
            let covers = |pool: &Quantities| Resource::AI.iter().all(|&r| pool[r] >= required[r]);
            let room: Vec<_> = left.iter().copied().map(Some).collect();
            let equal_calls: u64 = left.iter().map(|p| p[RPM].min(p[TPM] / 100_000)).sum();
            let shares = holds(&Resource::AI, &room, &required) && equal_calls >= booked[RPM];

            let capacities = [&[ample()], left.as_slice()].concat();
            let assessment = assess(&service, &capacities, &booked);
            let sold = assessment.reasons.is_empty();
            assert!(good || !sold, "{left:?}");
            assert_eq!(
                sold,
                all_fit(&service, &capacities, &[booked], &Quantities::ZERO),
                "{left:?}"
            );
            let burst = assessment.burst_headroom;
            if burst[TPM] > 0 {
                assert!(sold && serves(&left, &[burst[TPM]]), "{burst:?} {left:?}");
                assert!(
                    all_fit(&service, &capacities, &[booked], &burst),
                    "{burst:?} {left:?}"
                );
            }

            counts.worlds += 1;
            counts.good += u32::from(good);
            counts.totals_oversell += u32::from(covers(&sum) && !good);
            counts.shares_oversell += u32::from(shares && !good);
            counts.one_pool += u32::from(left.iter().any(covers));
            counts.sold += u32::from(sold);
            counts.burst += u32::from(burst[TPM] > 0);
        }
        assert_eq!(counts, expected);
    }
}

#[derive(Debug, Default, PartialEq)]
struct Counts {
    worlds: u32,
    /// Worlds that can serve the contract.
    good: u32,
    /// Worlds that cannot, but have enough of each limit in total.
    totals_oversell: u32,
    /// Worlds that cannot, but whose shares and equal calls add up.
    shares_oversell: u32,
    /// Worlds with one pool that has everything, reserve included.
    one_pool: u32,
    /// Worlds that this crate sells.
    sold: u32,
    /// Worlds that this crate sells and offers a burst in.
    burst: u32,
}

#[test]
fn failover_huge_amounts_and_large_books_are_decided_exactly_or_held() {
    let service = model(MODEL_A);
    let supply = |capacities: &[Quantities], customers: &[Quantities]| {
        Supply::new(pools(&service, capacities))
            .unwrap()
            .assess(std::slice::from_ref(&service), customers)
    };
    // Requirements near 2^62 with no common factor.
    let huge = ai((1 << 61) + 1, (1 << 61) + 3, (1 << 61) + 9);
    let whole = required(&[huge]);
    let mut short = whole;
    short[TPM] -= 1;
    assert_eq!(supply(&[whole; 2], &[huge]).unwrap().reasons, []);
    assert_eq!(
        supply(&[whole, short], &[huge]).unwrap().reasons.len(),
        1,
        "one token short"
    );
    // The reserve has more streams than tokens. The same part of it as one token takes two streams.
    for (streams, reasons) in [(1, vec![stranded(&service, 1, 0)]), (2, vec![])] {
        let pools = [whole, short, ai(1, 1, streams)];
        assert_eq!(supply(&pools, &[huge]).unwrap().reasons, reasons);
    }
    assert_eq!(supply(&[whole; 2], &[huge; 8]), Err(Overflow));
    assert_eq!(
        supply(&[Quantities([u64::MAX; 8]); 3], &[huge]),
        Err(Overflow)
    );

    // Five limits near 10^8 with no common factor. Two of the three pools carry two customers.
    let each = compute(
        100_000_007,
        100_000_037,
        100_000_039,
        100_000_049,
        100_000_073,
    );
    let roomy = Quantities(each.0.map(|q| q + q / 4 + 1));
    let large = assess_book(&Service::Compute, &[roomy; 3], &[each; 2]);
    assert_eq!(large.reasons, []);

    // 5,000 contracts on every plan, with every pool short of a different limit.
    let customers = Tier::ALL.map(Tier::single_seat).repeat(5_000);
    let needed = required(&customers);
    let short_of = |limit: Resource| {
        let mut capacity = Quantities(needed.0.map(|q| q * 2));
        capacity[limit] = needed[limit] / 2 + needed[limit] / 1_000;
        capacity
    };
    let [rpm, tpm, streams] = Resource::AI.map(short_of);
    let large = supply(&[ample(), rpm, tpm, streams, rpm, tpm], &customers).unwrap();
    assert_eq!(large.reasons, []);
}

fn reserve(customers: &[Quantities]) -> Quantities {
    let needed = required(customers);
    let booked = customers
        .iter()
        .fold(Quantities::ZERO, |sum, c| sum.checked_add(c).unwrap());
    Quantities(std::array::from_fn(|r| needed.0[r] - booked.0[r]))
}

/// A pool that can hold `amount` of the reserve in `limit` and all of it in every other limit, so
/// its part of the reserve is `amount / reserve[limit]`.
fn holder(reserve: &Quantities, limit: Resource, amount: u64) -> Quantities {
    let mut capacity = Quantities(reserve.0.map(|q| q.max(1)));
    capacity[limit] = amount;
    capacity
}

/// Once one of the first two pools is lost, the other one has room for the customers alone and 11
/// pools share the reserve. Requests are scarcest in the first of these and tokens in the others.
/// Their parts add up to `(tokens + over) / tokens`, where `tokens` is the reserve of tokens.
fn shared_by_eleven(customers: &[Quantities], over: i64) -> Vec<Quantities> {
    let reserve = reserve(customers);
    let booked = Quantities(std::array::from_fn(|r| {
        customers.iter().map(|c| c.0[r]).sum()
    }));
    let requests = reserve[RPM] / 2;
    let equal = u128::from(requests) * u128::from(reserve[TPM]) / u128::from(reserve[RPM]);
    let tokens = (reserve[TPM] - equal as u64 - 9)
        .checked_add_signed(over)
        .unwrap();
    let mut pools = vec![
        booked,
        booked,
        holder(&reserve, RPM, requests),
        holder(&reserve, TPM, tokens),
    ];
    pools.extend([ai(1, 1, 1); 9]);
    pools
}

#[test]
fn failover_a_shared_reserve_one_unit_short_holds_at_every_size() {
    let service = model(MODEL_A);
    for size in [
        100,
        125_000,
        1_000_000_000_000,
        1_000_000_000_000_000_000,
        u64::MAX / 10,
    ] {
        let customer = ai(4 * size, 4 * size, 4);
        for (over, reasons) in [
            (-1, vec![stranded(&service, 1, 0)]),
            (0, vec![]),
            (1, vec![]),
        ] {
            let capacities = shared_by_eleven(&[customer], over);
            let assessment = assess(&service, &capacities, &customer);
            assert_eq!(assessment.reasons, reasons, "reserve {size}, {over} over");
        }
    }
}

/// 170 contracts on the largest plan with the most seats reserve 1.8 * 10^18 tokens.
#[test]
fn failover_the_largest_book_is_paused_when_its_reserve_is_one_token_short() {
    let service = model(MODEL_A);
    let contracts: Vec<_> = (0..170)
        .map(|n| {
            let id = format!("syn-large-{n}");
            (
                sale(&id, Tier::Usd2000, u32::MAX),
                contract(Tier::Usd2000, u32::MAX),
            )
        })
        .collect();
    let customers = vec![contracts[0].1.entitlement().unwrap(); contracts.len()];
    let snapshot_of = |capacities: &[Quantities]| {
        let mut all = pools(&service, capacities);
        for id in ["vm1", "vm2"] {
            let routes = vec![route(&format!("syn-route-{id}"), Service::Compute, SYN)];
            let room = Quantities([1 << 60; 8]);
            all.push(pool(
                &format!("syn-pool-{id}"),
                &format!("syn-up-{id}"),
                room,
                routes,
            ));
        }
        world(all, SYN)
    };
    let of = |contracts: &[(Sale, Contract)]| {
        let accepted = contracts.iter().map(|(s, c)| (s.contract.clone(), *c));
        book(vec![accepted.collect()])
    };
    let full = of(&contracts);
    let (last, earlier) = contracts.split_last().unwrap();

    let exact = shared_by_eleven(&customers, 0);
    let one_token_less = shared_by_eleven(&customers, -1);
    let one_pool_less = &exact[..exact.len() - 1];
    for (case, capacities, short, burst) in [
        ("exact", exact.as_slice(), false, 0),
        ("downgraded by one token", &one_token_less, true, 0),
        ("one small pool lost for good", one_pool_less, true, 0),
        ("one token over", &shared_by_eleven(&customers, 1), false, 1),
    ] {
        let snapshot = snapshot_of(capacities);
        let status = full.status(&snapshot);
        let reasons = [stranded(&service, 170, 169)];
        assert_eq!(status.pause, reasons[..usize::from(short)], "{case}");
        assert_eq!(status.burst_headroom[TPM], burst, "{case}");

        // No cash covers this sale, so it is held either way. The reasons tell the supply apart.
        let decision = of(earlier).preview(&last.0, &snapshot, None);
        let held = codes(&decision).contains("CAPACITY_STRANDED");
        assert_eq!(held, short, "{case}: {decision}");
    }
}

/// Three pools share the reserve and each has a different scarcest limit. The amounts have no common
/// factor, so the parts miss a whole by only `1 / (m * (m + 1) * (m + 2))` for an odd `m`.
#[test]
fn failover_parts_of_three_limits_are_added_up_exactly() {
    let service = model(MODEL_A);
    let decide = |[requests, tokens, streams]: [(u64, u64); 3]| {
        let customer = ai(4 * requests.1, 4 * tokens.1, 4 * streams.1);
        let reserve = reserve(&[customer]);
        let left = [
            holder(&reserve, RPM, requests.0),
            holder(&reserve, TPM, tokens.0),
            holder(&reserve, Resource::AiStreams, streams.0),
        ];
        let capacities = [[customer; 2].as_slice(), &left].concat();
        assess(&service, &capacities, &customer).reasons
    };
    for m in [5, 1_001, 10_000_001, 1_500_000_000_000_000_001_u64] {
        let [half, other_half] = [((m - 1) / 2, m), (m.div_ceil(2), m + 2)];
        let short = [stranded(&service, 1, 0)];
        assert_eq!(decide([half, (1, m + 1), other_half]), short, "{m}");
        assert_eq!(decide([half, (2, m + 1), other_half]), [], "{m}");

        // A half, a third and a sixth.
        let k = m / 6 + 1;
        let [half, third, sixth] = [(3 * k, 6 * k), (2 * k + 2, 6 * k + 6), (k + 2, 6 * k + 12)];
        assert_eq!(decide([half, third, sixth]), [], "{m}");
        assert_eq!(decide([half, (third.0 - 1, third.1), sixth]), short, "{m}");
    }
}

/// Twenty seats on each plan. After either large pool is lost, one pool keeps one unit of a limit
/// and another keeps the rest of the reserve in a second limit, rounded up to a whole unit.
#[test]
fn failover_every_plan_keeps_a_reserve_shared_between_any_two_limits() {
    for tier in Tier::ALL {
        let customer = contract(tier, 20).entitlement().unwrap();
        let reserve = reserve(&[customer]);
        let accepted = book(vec![vec![(
            sale("syn-base-1", tier, 20).contract,
            contract(tier, 20),
        )]]);
        for service in [model(MODEL_A), Service::Compute] {
            let mut cases = 0;
            for &first in service.resources() {
                for &second in service.resources() {
                    if first == second || reserve[first] < 2 {
                        continue;
                    }
                    let rest = reserve[second] * (reserve[first] - 1);
                    let rest = rest.div_ceil(reserve[first]);
                    if rest < 2 {
                        continue;
                    }
                    cases += 1;
                    for (amount, fits) in [(rest - 1, false), (rest, true), (rest + 1, true)] {
                        let whole = Quantities(customer.0.map(|q| q.max(1)));
                        let capacities = [
                            whole,
                            whole,
                            holder(&reserve, first, 1),
                            holder(&reserve, second, amount),
                        ];
                        let snapshot = world_of(&service, &capacities);
                        let case = format!("{service} {tier} {first:?} {second:?} {amount}");
                        let reasons = [stranded(&service, 1, 0)];
                        let reasons = &reasons[..usize::from(!fits)];

                        let buyer = sale("syn-buyer-1", tier, 20);
                        match SalesBook::default().preview(&buyer, &snapshot, None) {
                            Decision::Held { reasons: held } => assert_eq!(held, reasons, "{case}"),
                            _ => assert!(fits, "{case}"),
                        }
                        let status = accepted.status(&snapshot);
                        assert_eq!(status.pause, reasons, "{case}");
                        let mut burst = Quantities::ZERO;
                        for &r in service.resources() {
                            burst[r] = status.burst_headroom[r];
                        }
                        if fits {
                            let fit = all_fit(&service, &capacities, &[customer], &burst);
                            assert!(fit, "{case} {burst:?}");
                        } else {
                            assert_eq!(burst, Quantities::ZERO, "{case}");
                        }
                    }
                }
            }
            assert!(cases > 1, "{service} {tier}");
        }
    }
}

/// Two large pools and up to two that each keep a few units of one limit. After a large pool is
/// lost, the other one keeps the rest of the reserve, rounded up to whole units, and offers all else.
#[test]
fn failover_burst_leaves_exactly_the_rest_of_the_reserve_on_every_plan() {
    for (tier, service) in Tier::ALL
        .into_iter()
        .flat_map(|tier| [(tier, model(MODEL_A)), (tier, Service::Compute)])
    {
        let customer = contract(tier, 20).entitlement().unwrap();
        let reserve = reserve(&[customer]);
        let accepted = book(vec![vec![(
            sale("syn-base-1", tier, 20).contract,
            contract(tier, 20),
        )]]);
        let limits = service.resources();
        let large = Quantities(required(&[customer]).0.map(|q| 2 * q.max(1)));
        let check = |[(first, a), (second, b)]: [(Resource, u64); 2]| {
            let mut capacities = vec![large, large];
            for (limit, kept) in [(first, a), (second, b)] {
                if kept > 0 {
                    capacities.push(holder(&reserve, limit, kept));
                }
            }
            let case = format!("{service} {tier} {a} {first:?} {b} {second:?}");
            let status = accepted.status(&world_of(&service, &capacities));
            assert_eq!(status.pause, [], "{case}");

            let [of_a, of_b] = [first, second].map(|r| u128::from(reserve[r].max(1)));
            let held = u128::from(a) * of_b + u128::from(b) * of_a;
            let missing = (of_a * of_b).saturating_sub(held);
            for &r in limits {
                let rest = (u128::from(reserve[r]) * missing).div_ceil(of_a * of_b);
                let burst = large[r] - customer[r] - rest as u64;
                assert_eq!(status.burst_headroom[r], burst, "{case} {r:?}");
            }
        };
        for (i, &first) in limits.iter().enumerate() {
            for &second in &limits[i + 1..] {
                // Downgraded one unit at a time, and in the end lost for good.
                for a in (0..=reserve[first].clamp(1, 9)).rev() {
                    for b in (0..=reserve[second].clamp(1, 3)).rev() {
                        check([(first, a), (second, b)]);
                    }
                }
            }
        }
    }
}

/// How many ways there are to give each call, by its tokens, to one of the pools `left` without
/// passing a request or token limit. Calls may run one after another, so streams never bind.
fn whole_splits(calls: &[u64], left: &[Quantities]) -> usize {
    let Some((&tokens, rest)) = calls.split_first() else {
        return 1;
    };
    (0..left.len())
        .filter(|&i| left[i][RPM] > 0 && left[i][TPM] >= tokens)
        .map(|i| {
            let mut after = left.to_vec();
            after[i][RPM] -= 1;
            after[i][TPM] -= tokens;
            whole_splits(rest, &after)
        })
        .sum()
}

/// A $20 customer alone, with one ample pool to lose and pools of these tokens left.
fn one_customer(left: &[Quantities]) -> (Decision, SupplyStatus) {
    let snapshot = world_of(&model(MODEL_A), &[&[ample()], left].concat());
    let buyer = sale("syn-buyer-1", Tier::Usd20, 1);
    (
        SalesBook::default().preview(&buyer, &snapshot, None),
        book(vec![singles("syn-buyer", Tier::Usd20, 1)]).status(&snapshot),
    )
}

/// Every total is large enough and every call fits a pool alone, but no split serves the calls
/// that the plan allows. A plan sets no limit on one call, so its whole minute may be one call.
#[test]
fn failover_booked_calls_with_no_whole_split_hold_the_sale() {
    for (tokens, calls) in [
        (
            [215_000; 3],
            [120_000, 120_000, 120_000, 120_000, 20_000].as_slice(),
        ),
        ([200_000, 200_000, 225_000], &[250_000, 250_000]),
        ([190_000, 190_000, 390_000], &[250_000, 250_000]),
        ([400_000; 3], &[500_000]),
    ] {
        let left = tokens.map(|t| ai(20, t, 8));
        let plan = Tier::Usd20.single_seat();
        assert!(calls.len() as u64 <= plan[RPM] && calls.iter().sum::<u64>() <= plan[TPM]);
        assert_eq!(whole_splits(calls, &left), 0, "{calls:?} in {tokens:?}");

        let (decision, status) = one_customer(&left);
        let reasons = [stranded(&model(MODEL_A), 1, 0)];
        assert_eq!(held_reasons(&decision), reasons, "{tokens:?}");
        assert_eq!(status.pause, reasons, "{tokens:?}");
        assert_eq!(status.burst_headroom, Quantities::ZERO, "{tokens:?}");
    }
}

/// The last pool holds the customer. An extra call as large as the whole headroom still has a
/// pool, whichever way the customer spends the plan.
#[test]
fn failover_a_burst_call_as_large_as_the_headroom_has_a_pool() {
    let left = [190_000, 190_000, 500_000].map(|t| ai(20, t, 8));
    let (decision, status) = one_customer(&left);
    assert_qualified(&decision, "one pool holds the whole plan");
    let burst = status.burst_headroom[TPM];
    assert!(status.burst_headroom[RPM] > 0 && burst > 0);
    for booked in [
        [500_000].as_slice(),
        &[250_000, 250_000],
        &[120_000, 120_000, 120_000, 120_000, 20_000],
        &[100_000; 5],
    ] {
        let calls = [&[burst], booked].concat();
        assert!(whole_splits(&calls, &left) > 0, "{burst} beside {booked:?}");
    }
}

/// A $2,000 customer stops every computer in pool b at once and keeps every computer in pool c
/// running. Then c stops taking starts when its machines are full, and b when its day is used up,
/// whichever pool each start goes to. Two halves of the reserved plan end far below its 240 starts.
#[test]
fn failover_starts_in_a_pool_without_a_free_machine_do_not_count() {
    let half = compute(15, 5, 38, 150, 10);
    let snapshot = world_of(&Service::Compute, &[ample(), half, half]);
    let most = half[Resource::StartsPerDay] + half[Resource::Machines];
    assert!(most < Tier::Usd2000.single_seat()[Resource::StartsPerDay]);
    let decision =
        SalesBook::default().preview(&sale("syn-buyer-1", Tier::Usd2000, 1), &snapshot, None);
    assert_eq!(codes(&decision), ["CAPACITY_STRANDED"].into());
}
