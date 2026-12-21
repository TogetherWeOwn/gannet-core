//! Admission through real commits. Trusted records prove every claim, so only the rules can hold.
use std::collections::BTreeSet;

use super::common::*;
use super::{Live, proven};
use crate::book::{Decision, Sale, SalesBook, Snapshot};
use crate::evidence::Basis;
use crate::quantity::{Quantities, Resource};
use crate::supply::{ModelId, Pool, Service, UpstreamId};
use crate::tier::Tier;

const LIVE: Basis = Basis::Measured;

fn commit(book: &mut SalesBook, sale: &Sale, snapshot: &Snapshot) -> Decision {
    let live = Live::new(proven(book, sale, snapshot));
    book.commit(sale, snapshot, Some(&live.authority()))
}

fn compute_pool(id: &str, up: &str, capacity: Quantities) -> Pool {
    let routes = vec![route(&format!("{id}-route"), Service::Compute, LIVE)];
    pool(id, up, capacity, routes)
}

/// SplitMix64 from a fixed seed, so every run sells the same contracts from the same pools.
struct Rng(u64);

impl Rng {
    fn within(&mut self, low: u64, high: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        low + (z ^ (z >> 31)) % (high - low + 1)
    }
}

/// Three or four upstreams with one or two uneven pools each, for both models and for computers.
fn uneven_pools(rng: &mut Rng) -> Vec<Pool> {
    let mut pools = Vec::new();
    for (kind, groups) in [("ai", rng.within(3, 4)), ("vm", rng.within(3, 4))] {
        for group in 0..groups {
            for n in 0..rng.within(1, 2) {
                let id = format!("syn-{kind}-{group}-{n}");
                let up = format!("syn-up-{kind}-{group}");
                pools.push(if kind == "ai" {
                    let capacity = ai(
                        rng.within(40, 900),
                        rng.within(4, 90) * 1_000_000,
                        rng.within(12, 300),
                    );
                    let routes = [MODEL_A, MODEL_B]
                        .map(|m| route(&format!("{id}-{m}"), model(m), LIVE))
                        .into();
                    pool(&id, &up, capacity, routes)
                } else {
                    let capacity = Quantities([
                        0,
                        0,
                        0,
                        rng.within(10, 200),
                        rng.within(5, 90),
                        rng.within(30, 500),
                        rng.within(100, 1_900),
                        rng.within(5, 120),
                    ]);
                    compute_pool(&id, &up, capacity)
                });
            }
        }
    }
    pools
}

fn snapshot_of(pools: &[Pool]) -> Snapshot {
    let mut snapshot = world(pools.to_vec(), LIVE);
    snapshot.catalog.insert(ModelId::parse(MODEL_B).unwrap());
    snapshot
}

/// How many of `parts` equal parts of `work` the pools take without `lost`. No part is cut when
/// `parts` is the number of calls, and nothing is rounded when it is the product of all limits.
fn served(
    pools: &[Pool],
    lost: &UpstreamId,
    kind: &[Resource],
    work: &Quantities,
    parts: u128,
) -> u128 {
    pools
        .iter()
        .filter(|p| p.upstream.as_ref() != Some(lost) && p.capacity[kind[0]] > 0)
        .map(|p| {
            kind.iter()
                .map(|&r| u128::from(p.capacity[r]) * parts / u128::from(work[r].max(1)))
                .min()
                .unwrap()
        })
        .sum()
}

/// Whether the pools serve `demand` with its reserve, and `extra` on top, after any one loss.
fn survives_any_loss(pools: &[Pool], demand: &Quantities, extra: &Quantities) -> bool {
    let required = demand
        .required_with_reserve()
        .unwrap()
        .checked_add(extra)
        .unwrap();
    let upstreams: BTreeSet<_> = pools.iter().filter_map(|p| p.upstream.clone()).collect();
    upstreams.iter().all(|lost| {
        [
            (Resource::AI.as_slice(), Resource::AiRequestsPerMinute),
            (Resource::COMPUTE.as_slice(), Resource::StartsPerDay),
        ]
        .into_iter()
        .all(|(kind, unit)| {
            let parts = kind
                .iter()
                .map(|&r| u128::from(required[r].max(1)))
                .product();
            let calls = demand[unit].into();
            served(pools, lost, kind, &required, parts) >= parts
                && served(pools, lost, kind, demand, calls) >= calls
        })
    })
}

#[test]
fn failover_commits_never_sell_what_the_remaining_pools_cannot_serve_together() {
    let mut rng = Rng(35);
    let (mut sold, mut stranded, mut closed, mut open) = (0, 0, 0, 0);
    for _ in 0..16 {
        let pools = uneven_pools(&mut rng);
        let snapshot = snapshot_of(&pools);
        let mut book = SalesBook::default();
        for n in 0..25 {
            // One attempt in four raises an earlier contract instead of adding one.
            let raise = n > 0 && rng.within(0, 3) == 0;
            let id = if raise { rng.within(0, n - 1) } else { n };
            let tier = Tier::ALL[rng.within(0, 5) as usize];
            let buyer = sale(&format!("syn-buyer-{id}"), tier, rng.within(1, 3) as u32);
            let mut after = book.contracts().clone();
            after.insert(buyer.contract.clone(), contract(tier, buyer.seats.get()));
            let demand = SalesBook::new(after.clone()).demand().unwrap();
            let fits = survives_any_loss(&pools, &demand, &Quantities::ZERO);

            match book.preview(&buyer, &snapshot, None) {
                Decision::Held { reasons } => {
                    let has = |code| reasons.iter().any(|r| r.code() == code);
                    let refused = has("CAPACITY_STRANDED");
                    assert_eq!(!fits, refused || has("CAPACITY_SHORTFALL"), "{reasons:?}");
                    stranded += u32::from(refused);
                }
                _ => {
                    assert!(fits, "{buyer:?} is beyond {pools:?}");
                    let decision = commit(&mut book, &buyer, &snapshot);
                    assert_eq!(decision, Decision::Authorized);
                    assert_eq!(book.contracts(), &after);
                    sold += 1;
                }
            }
        }

        let demand = book.demand().unwrap();
        let status = book.status(&snapshot);
        assert_eq!(status.pause, []);
        assert!(survives_any_loss(&pools, &demand, &status.burst_headroom));

        // Lose each pool's upstream for good, then cut one limit of each pool to a third.
        let losses = pools.iter().map(|gone| {
            let left = pools.iter().filter(|p| p.upstream != gone.upstream);
            left.cloned().collect::<Vec<_>>()
        });
        let downgrades = (0..pools.len()).map(|i| {
            let mut left = pools.clone();
            let limits = left[i].routes[0].service.resources();
            left[i].capacity[limits[i % limits.len()]] /= 3;
            left
        });
        for left in losses.chain(downgrades) {
            let status = book.status(&snapshot_of(&left));
            let fits = survives_any_loss(&left, &demand, &Quantities::ZERO);
            assert_eq!(status.pause.is_empty(), fits, "{:?}", status.pause);
            if fits {
                assert!(survives_any_loss(&left, &demand, &status.burst_headroom));
                open += 1;
            } else {
                assert_eq!(status.burst_headroom, Quantities::ZERO);
                closed += 1;
            }
        }
    }
    // Every outcome was reached often enough to mean something.
    assert!([sold, stranded, closed, open].iter().all(|&n| n > 100));
}

/// Two uneven pools remain after losing a. They carry one $2,000 contract, then nothing more.
#[test]
fn failover_a_stranded_sale_is_not_committed_and_a_downgrade_keeps_every_contract() {
    let with = |tokens| {
        let mut pools = vec![
            model_pool("syn-pool-a", "syn-up-a", ample(), LIVE),
            model_pool("syn-pool-b", "syn-up-b", ai(65, 90_000_000, 90), LIVE),
            model_pool("syn-pool-c", "syn-up-c", ai(900, tokens, 90), LIVE),
        ];
        pools.extend(compute_pools(LIVE));
        world(pools, LIVE)
    };
    let snapshot = with(6_000_000);
    let mut book = SalesBook::default();
    let first = sale("syn-buyer-1", Tier::Usd2000, 1);
    assert_eq!(commit(&mut book, &first, &snapshot), Decision::Authorized);

    let accepted = book.clone();
    for tier in Tier::ALL {
        let held = commit(&mut book, &sale("syn-buyer-2", tier, 1), &snapshot);
        assert_eq!(
            codes(&held),
            BTreeSet::from(["CAPACITY_STRANDED"]),
            "{tier}"
        );
        assert_eq!(book, accepted, "{tier}");
    }

    assert_eq!(book.status(&snapshot).pause, []);
    let status = book.status(&with(5_900_000));
    assert_eq!(status.pause.len(), 1);
    assert_eq!(status.pause[0].code(), "CAPACITY_STRANDED");
    assert_eq!(status.burst_headroom, Quantities::ZERO);
    assert_eq!(book, accepted);
}
