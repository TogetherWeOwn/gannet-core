//! After each upstream loss, the pools that remain must serve the book and the sale together.
//!
//! Expected amounts are worked out by hand or found by trying every split, never by the crate.
mod common;

use common::{
    MODEL_A, MODEL_B, ai, ample, book, codes, compute_pools, contract, held_reasons, model,
    model_pool, pool, route, sale, singles, world,
};
use gannet_eligibility::book::{Decision, SalesBook, Snapshot, SupplyStatus};
use gannet_eligibility::evidence::Basis;
use gannet_eligibility::money::Overflow;
use gannet_eligibility::quantity::{Quantities, Resource};
use gannet_eligibility::reason::Reason;
use gannet_eligibility::supply::{Assessment, ModelId, Pool, Service, Supply, UpstreamId};
use gannet_eligibility::tier::Tier;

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

fn stranded(service: &Service, lost: &str, required: u64, usable: u64) -> Reason {
    Reason::CapacityStranded {
        service: service.clone(),
        lost: UpstreamId::parse(lost).unwrap(),
        resource: match service {
            Service::Model(_) => RPM,
            Service::Compute => Resource::StartsPerDay,
        },
        required,
        usable,
    }
}

fn assert_qualified(decision: &Decision, case: &str) {
    assert!(
        matches!(decision, Decision::Qualified { .. }),
        "{case}: {decision}"
    );
}

/// Pool a is ample. Without it, b has the requests and c has the tokens, or b has the machines
/// and c has the starts.
fn lopsided() -> [(Service, [Quantities; 3], [u64; 6]); 2] {
    [
        (
            model(MODEL_A),
            [ample(), ai(900, 2_000_000, 300), ai(12, 90_000_000, 300)],
            [32; 6],
        ),
        (
            Service::Compute,
            [
                ample(),
                compute(400, 3, 20, 60, 400),
                compute(5, 200, 1_000, 5_000, 400),
            ],
            [107, 107, 106, 107, 108, 108],
        ),
    ]
}

#[test]
fn failover_limits_no_remaining_pool_can_use_together_hold_every_tier() {
    for (service, capacities, usable) in lopsided() {
        let snapshot = world_of(&service, &capacities);
        let status = one_of_each().status(&snapshot);
        assert_eq!(status.pause.len(), 1, "{service}: {:?}", status.pause);
        assert_eq!(status.burst_headroom, Quantities::ZERO, "{service}");

        let calls = match service {
            Service::Model(_) => [350, 363, 382, 407, 438, 469],
            Service::Compute => [725, 745, 778, 828, 915, 1_015],
        };
        for (tier, (required, usable)) in Tier::ALL.into_iter().zip(calls.into_iter().zip(usable)) {
            assert_eq!(
                held_reasons(&sell(tier, &snapshot)),
                [stranded(&service, "syn-up-a", required, usable)],
                "{service} {tier}"
            );
        }
    }
}

/// Without pool a, pool b is short of one limit and pool c of another. Together they serve exactly
/// the reserved work, so one token or one machine less leaves work without a pool.
#[test]
fn failover_different_limits_that_fit_exactly_qualify_and_one_less_holds() {
    for (service, first, second) in [
        (model(MODEL_A), (RPM, 200), TPM),
        (
            Service::Compute,
            (Resource::StartsPerDay, 300),
            Resource::Machines,
        ),
    ] {
        for tier in Tier::ALL {
            let needed = needed_with(tier);
            let (unit, in_b) = first;
            let exact = ((needed[unit] - in_b) * needed[second]).div_ceil(needed[unit]);
            let with = |in_c| {
                let [mut b, mut c] = [ample(), ample()];
                b[unit] = in_b;
                c[second] = in_c;
                world_of(&service, &[ample(), b, c])
            };
            let usable = in_b + (exact - 1) * needed[unit] / needed[second];
            assert!(usable < needed[unit]);
            assert_qualified(&sell(tier, &with(exact)), &format!("{service} {tier}"));
            assert_eq!(
                held_reasons(&sell(tier, &with(exact - 1))),
                [stranded(&service, "syn-up-a", needed[unit], usable)],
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

/// Three suppliers of half the need each are valid: any two carry all of it.
#[test]
fn failover_three_even_suppliers_qualify_every_tier_until_one_is_lost_or_downgraded() {
    for tier in Tier::ALL {
        let half = Quantities(needed_with(tier).0.map(|q| q.div_ceil(2)));
        for service in [model(MODEL_A), Service::Compute] {
            let case = format!("{service} {tier}");
            assert_qualified(&sell(tier, &world_of(&service, &[half; 3])), &case);

            let after_loss = sell(tier, &world_of(&service, &[half; 2]));
            assert!(
                held_reasons(&after_loss)
                    .iter()
                    .all(|r| r.code() == "CAPACITY_SHORTFALL"),
                "{case}: {after_loss}"
            );
        }
    }

    let accepted = one_of_each();
    let roomy = ai(210, 21_000_000, 70);
    let status = accepted.status(&world_of(&model(MODEL_A), &[roomy; 3]));
    assert_eq!(status.pause, []);
    assert_eq!(status.burst_headroom[RPM], 2 * 210 - 344);

    // Two different downgrades leave 354 requests and 36 million tokens after losing a.
    let downgraded = [roomy, ai(144, 21_000_000, 70), ai(210, 15_000_000, 70)];
    let status = accepted.status(&world_of(&model(MODEL_A), &downgraded));
    assert_eq!(
        status.pause,
        [stranded(&model(MODEL_A), "syn-up-a", 344, 144 + 150)]
    );
    assert_eq!(status.burst_headroom, Quantities::ZERO);
    assert_eq!(accepted.contracts().len(), 6);
}

#[test]
fn failover_pools_behind_one_upstream_are_lost_and_split_as_one_group() {
    let service = model(MODEL_A);
    let whole = Quantities(needed_with(Tier::Usd2000).0);
    let behind_b = |b1, b2, c| {
        let mut all = pools(&service, &[b1, b2, c]);
        all[1].upstream = all[0].upstream.clone();
        all.extend(compute_pools(SYN));
        world(all, SYN)
    };
    let half = Quantities(whole.0.map(|q| q.div_ceil(2)));
    assert_qualified(
        &sell(Tier::Usd2000, &behind_b(half, half, whole)),
        "one quota in two even pools",
    );

    // Losing c leaves both pools of the first upstream. One has the requests, one the tokens.
    let decision = sell(
        Tier::Usd2000,
        &behind_b(ai(469, 1_000_000, 152), ai(19, 46_875_000, 152), whole),
    );
    assert_eq!(
        held_reasons(&decision),
        [stranded(&service, "syn-up-c", 469, 10 + 19)]
    );

    // Losing the first upstream takes both of its pools, so c alone must carry everything.
    let mut short = whole;
    short[RPM] -= 1;
    let decision = sell(Tier::Usd2000, &behind_b(whole, whole, short));
    assert!(matches!(
        held_reasons(&decision),
        [Reason::CapacityShortfall { resource: RPM, required: 469, available: 468, lost: Some(up), .. }]
            if up.as_str() == "syn-up-a"
    ));
}

#[test]
fn failover_every_model_needs_pools_that_work_together() {
    let [(_, capacities, _), _] = lopsided();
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
        [stranded(&model(MODEL_B), "syn-up-x", 350, 32)]
    );
}

/// One $20 contract makes five calls of 100,000 tokens a minute. The three pools left hold the
/// reserved 625,000 tokens either way, but a call cannot be cut in two.
#[test]
fn failover_booked_calls_are_never_cut_between_pools() {
    let with = |tokens: [u64; 3]| {
        let left = tokens.map(|t| ai(900, t, 300));
        let snapshot = world_of(&model(MODEL_A), &[ample(), left[0], left[1], left[2]]);
        SalesBook::default().preview(&sale("syn-buyer-1", Tier::Usd20, 1), &snapshot, None)
    };
    assert_qualified(&with([200_000, 200_000, 225_000]), "2 + 2 + 2 calls");
    assert_eq!(
        held_reasons(&with([190_000, 190_000, 245_000])),
        [stranded(&model(MODEL_A), "syn-up-a", 5, 1 + 1 + 2)]
    );
}

fn assess(service: &Service, capacities: &[Quantities], demand: &Quantities) -> Assessment {
    Supply::new(pools(service, capacities))
        .unwrap()
        .assess(service, demand)
        .unwrap()
}

/// The most of `parts` equal parts of `work` that `pool` can take, found by adding one at a time.
fn most(service: &Service, pool: &Quantities, work: &Quantities, parts: u64) -> u64 {
    let fits = |n: &u64| {
        service.resources().iter().all(|&r| {
            u128::from(*n) * u128::from(work[r]) <= u128::from(pool[r]) * u128::from(parts)
        })
    };
    (1..=parts).take_while(fits).last().unwrap_or(0)
}

fn split(service: &Service, left: &[Quantities], work: &Quantities, parts: u64) -> u64 {
    left.iter().map(|p| most(service, p, work, parts)).sum()
}

#[test]
fn failover_burst_room_is_room_the_remaining_pools_can_use_together() {
    let booked = one_of_each().demand().unwrap();
    let required = booked.required_with_reserve().unwrap();
    for (service, left, burst, unusable) in [
        (
            model(MODEL_A),
            [ai(700, 30_000_000, 200), ai(250, 45_000_000, 90)],
            ai(206, 20_606_831, 86),
            RPM,
        ),
        (
            Service::Compute,
            [compute(90, 20, 150, 500, 60), compute(40, 35, 120, 700, 25)],
            compute(15, 6, 81, 185, 17),
            Resource::Machines,
        ),
    ] {
        let assessment = assess(&service, &[ample(), left[0], left[1]], &booked);
        assert_eq!(assessment.reasons, [], "{service}");
        assert_eq!(assessment.burst_headroom, burst, "{service}");

        let parts = 100_000;
        let with_burst = required.checked_add(&burst).unwrap();
        assert!(split(&service, &left, &with_burst, parts) + 2 >= parts);
        // The totals promise room for a burst that these pools could never serve.
        let mut totals = left[0].checked_add(&left[1]).unwrap();
        assert!(totals[unusable] - required[unusable] > 2 * burst[unusable]);
        for r in Resource::ALL {
            totals[r] = totals[r].max(required[r]);
        }
        assert!(split(&service, &left, &totals, parts) < parts * 9 / 10);
    }

    let even = assess(&model(MODEL_A), &[ai(300, 30_000_000, 100); 3], &booked);
    assert_eq!(even.burst_headroom, ai(256, 25_625_000, 88));

    // No burst room at all while a loss leaves less than the base and its reserve.
    let [(service, capacities, _), _] = lopsided();
    let held = assess(&service, &capacities, &booked);
    assert_eq!(held.burst_headroom, Quantities::ZERO);
}

/// A peak may mix short and long calls. Every whole call must have a pool after the loss.
#[test]
fn failover_a_peak_of_short_and_long_calls_fits_what_qualifies() {
    /// Calls of one kind: how many, the tokens of each, and thousandths of a stream of each.
    type Calls = (u64, u64, u64);
    fn fits(left: &[Quantities; 2], short: Calls, long: Calls) -> bool {
        let within = |pool: &Quantities, s: u64, l: u64| {
            s + l <= pool[RPM]
                && s * short.1 + l * long.1 <= pool[TPM]
                && s * short.2 + l * long.2 <= pool[Resource::AiStreams] * 1_000
        };
        (0..=short.0).any(|s| {
            (0..=long.0)
                .any(|l| within(&left[0], s, l) && within(&left[1], short.0 - s, long.0 - l))
        })
    }
    // 275 calls, 27.5 million tokens and at most 89 streams: the full booked limits of six plans.
    let peaks: [(Calls, Calls); 3] = [
        ((200, 5_000, 100), (75, 353_000, 900)),
        ((140, 20_000, 200), (135, 182_000, 450)),
        ((275, 100_000, 323), (0, 0, 0)),
    ];
    let booked = one_of_each().demand().unwrap();
    let enough = [ai(200, 90_000_000, 66), ai(900, 14_500_000, 100)];
    assert_eq!(
        assess(&model(MODEL_A), &[ample(), enough[0], enough[1]], &booked).reasons,
        []
    );
    let [(_, [_, b, c], _), _] = lopsided();
    for (short, long) in peaks {
        assert_eq!(short.0 + long.0, booked[RPM]);
        assert!(short.0 * short.1 + long.0 * long.1 <= booked[TPM]);
        assert!(fits(&enough, short, long), "{short:?} {long:?}");
        assert!(!fits(&[b, c], short, long), "{short:?} {long:?}");
    }
}

/// Every two or three small pools that can remain for one $20 contract. The decision must agree
/// with trying every split: the five booked calls whole, and the reserved work in 525 parts, which
/// cut its 7 requests, 25 token steps and 3 streams without a remainder.
#[test]
fn failover_the_decision_matches_every_split_of_small_pools() {
    const STEP: u64 = 25_000;
    let service = model(MODEL_A);
    let booked = Tier::Usd20.single_seat();
    let required = booked.required_with_reserve().unwrap();
    assert_eq!(Resource::AI.map(|r| required[r]), [7, 25 * STEP, 3]);
    let in_steps = |q: &Quantities| ai(q[RPM], q[TPM] / STEP, q[Resource::AiStreams]);
    let covers = |pool: &Quantities| Resource::AI.iter().all(|&r| pool[r] >= required[r]);

    let sizes = |requests: &[u64], steps: &[u64], streams: &[u64]| -> Vec<Quantities> {
        let mut sizes = Vec::new();
        for &rpm in requests {
            for &tokens in steps {
                sizes.extend(streams.iter().map(|&s| ai(rpm, tokens * STEP, s)));
            }
        }
        sizes
    };
    let two = sizes(&[1, 2, 3, 4, 7], &[4, 7, 8, 11, 12, 13, 17, 25], &[1, 2, 3]);
    let three = sizes(&[1, 2, 7], &[4, 7, 8, 11, 13], &[1, 3]);
    let mut pairs = Vec::new();
    for (i, &b) in two.iter().enumerate() {
        pairs.extend(two[i..].iter().map(|&c| vec![b, c]));
    }
    let mut triples = Vec::new();
    for (i, &b) in three.iter().enumerate() {
        for (j, &c) in three.iter().enumerate().skip(i) {
            triples.extend(three[j..].iter().map(|&d| vec![b, c, d]));
        }
    }

    // How many worlds there are, how many can serve the book, how many of the others adding up
    // each limit would oversell, and how many good ones asking for one full pool would refuse.
    for (worlds, expected) in [
        (pairs, [7_260, 382, 920, 262]),
        (triples, [4_960, 308, 1_708, 308]),
    ] {
        let mut counts = [0; 4];
        for left in worlds {
            let steps: Vec<Quantities> = left.iter().map(in_steps).collect();
            let serves = split(&service, &steps, &in_steps(&required), 525) >= 525
                && split(&service, &steps, &in_steps(&booked), 5) >= 5;

            let decided = assess(&service, &[&[ample()], left.as_slice()].concat(), &booked);
            assert_eq!(decided.reasons.is_empty(), serves, "{left:?}");

            let total = left
                .iter()
                .fold(Quantities::ZERO, |sum, pool| sum.checked_add(pool).unwrap());
            for (count, hit) in counts.iter_mut().zip([
                true,
                serves,
                covers(&total) && !serves,
                !left.iter().any(covers) && serves,
            ]) {
                *count += u32::from(hit);
            }
        }
        assert_eq!(counts, expected);
    }
}

#[test]
fn failover_amounts_too_large_to_compare_hold_and_one_large_pool_still_counts() {
    // Three requirements near 2^62 with no common factor.
    let demand = ai((1 << 61) + 1, (1 << 61) + 3, (1 << 61) + 9);
    let required = demand.required_with_reserve().unwrap();
    let service = model(MODEL_A);
    let supply = |capacities: &[Quantities]| {
        Supply::new(pools(&service, capacities))
            .unwrap()
            .assess(&service, &demand)
    };
    let half = Quantities(required.0.map(|q| q.div_ceil(2)));
    assert_eq!(supply(&[half; 3]), Err(Overflow));
    assert_eq!(supply(&[required; 2]).unwrap().reasons, []);

    // 65,536 contracts on every plan, with every pool short of a different limit.
    let demand = Quantities(one_of_each().demand().unwrap().0.map(|q| q * 65_537))
        .checked_add(&contract(Tier::Usd20, 8).entitlement().unwrap())
        .unwrap();
    let required = demand.required_with_reserve().unwrap();
    let short_of = |limit: Resource| {
        let mut capacity = Quantities(required.0.map(|q| q * 2));
        capacity[limit] = required[limit] / 2 + 7;
        capacity
    };
    let [rpm, tpm, streams] = Resource::AI.map(short_of);
    let large = assess(&service, &[ample(), rpm, tpm, streams, rpm, tpm], &demand);
    assert_eq!(large.reasons, []);
    assert_eq!(
        large.burst_headroom,
        ai(22_538_372, 2_253_837_175_002, 7_294_241)
    );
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
        ([190_000, 190_000, 390_000], &[250_000, 250_000]),
        ([400_000; 3], &[500_000]),
    ] {
        let left = tokens.map(|t| ai(20, t, 8));
        let plan = Tier::Usd20.single_seat();
        assert!(calls.len() as u64 <= plan[RPM] && calls.iter().sum::<u64>() <= plan[TPM]);
        assert_eq!(whole_splits(calls, &left), 0, "{calls:?} in {tokens:?}");

        let (decision, status) = one_customer(&left);
        assert_eq!(codes(&decision), ["CAPACITY_STRANDED"].into(), "{tokens:?}");
        assert_eq!(status.pause.len(), 1, "{tokens:?}");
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
