//! Admission through real commits. Trusted records prove every claim, so only the rules can hold.
use std::collections::BTreeSet;

use super::common::*;
use super::{Live, proven};
use crate::book::{Decision, Sale, SalesBook, Snapshot};
use crate::evidence::Basis;
use crate::quantity::{Quantities, Resource};
use crate::supply::{ModelId, Pool, Service};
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

/// Three or four uneven pools for both models, and as many for computers. Sometimes the first two
/// share an upstream.
fn uneven_pools(rng: &mut Rng) -> Vec<Pool> {
    let mut pools = Vec::new();
    for (kind, count) in [("ai", rng.within(3, 4)), ("vm", rng.within(3, 4))] {
        let paired = rng.within(0, 2) == 0;
        for n in 0..count {
            let id = format!("syn-{kind}-{n}");
            let group = if paired && n == 1 { 0 } else { n };
            let up = format!("syn-up-{kind}-{group}");
            pools.push(if kind == "ai" {
                let capacity = ai(
                    rng.within(20, 400),
                    rng.within(2, 40) * 1_000_000,
                    rng.within(6, 130),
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
                    rng.within(5, 90),
                    rng.within(3, 40),
                    rng.within(15, 230),
                    rng.within(50, 900),
                    rng.within(3, 60),
                ]);
                compute_pool(&id, &up, capacity)
            });
        }
    }
    pools
}

fn snapshot_of(pools: &[Pool]) -> Snapshot {
    let mut snapshot = world(pools.to_vec(), LIVE);
    snapshot.catalog.insert(ModelId::parse(MODEL_B).unwrap());
    snapshot
}

/// Whether every contract in `book` keeps a pool after any one loss, with `extra` on top. Every
/// pool of a kind serves the same services, so both models can use one choice.
fn survives_any_loss(pools: &[Pool], book: &SalesBook, extra: &Quantities) -> bool {
    let mut customers: Vec<_> = book
        .contracts()
        .values()
        .map(|c| c.entitlement().unwrap())
        .collect();
    // The largest have the fewest choices, so the search ends sooner.
    customers.sort_by_key(|c| std::cmp::Reverse(c.0));
    [Resource::AI.as_slice(), Resource::COMPUTE.as_slice()]
        .into_iter()
        .all(|limits| {
            let of_kind: Vec<_> = pools
                .iter()
                .filter(|p| p.capacity[limits[0]] > 0)
                .map(|p| (p.upstream.as_ref().unwrap().to_string(), p.capacity))
                .collect();
            every_customer_fits(limits, &of_kind, &customers, extra)
        })
}

#[test]
fn failover_commits_never_sell_what_the_remaining_pools_cannot_serve_together() {
    let mut rng = Rng(35);
    let (mut sold, mut stranded, mut closed, mut open) = (0, 0, 0, 0);
    for _ in 0..100 {
        let pools = uneven_pools(&mut rng);
        let snapshot = snapshot_of(&pools);
        let mut book = SalesBook::default();
        for n in 0..6 {
            // One attempt in four raises an earlier contract instead of adding one.
            let raise = n > 0 && rng.within(0, 3) == 0;
            let id = if raise { rng.within(0, n - 1) } else { n };
            let tier = Tier::ALL[rng.within(0, 5) as usize];
            let buyer = sale(&format!("syn-buyer-{id}"), tier, rng.within(1, 3) as u32);
            let mut after = book.contracts().clone();
            after.insert(buyer.contract.clone(), contract(tier, buyer.seats.get()));
            let after = SalesBook::new(after);
            let fits = survives_any_loss(&pools, &after, &Quantities::ZERO);

            match book.preview(&buyer, &snapshot, None) {
                Decision::Held { reasons } => {
                    let has = |code| reasons.iter().any(|r| r.code() == code);
                    let refused = has("CAPACITY_STRANDED");
                    assert_eq!(!fits, refused || has("CAPACITY_SHORTFALL"), "{reasons:?}");
                    let only_not_an_increase =
                        reasons.iter().all(|r| r.code() == "NOT_AN_INCREASE");
                    assert!(!fits || only_not_an_increase, "{reasons:?}");
                    stranded += u32::from(refused);
                }
                _ => {
                    assert!(fits, "{buyer:?} is beyond {pools:?}");
                    let decision = commit(&mut book, &buyer, &snapshot);
                    assert_eq!(decision, Decision::Authorized);
                    assert_eq!(book.contracts(), after.contracts());
                    sold += 1;
                }
            }
        }

        let status = book.status(&snapshot);
        assert_eq!(status.pause, []);
        assert!(survives_any_loss(&pools, &book, &status.burst_headroom));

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
            let fits = survives_any_loss(&left, &book, &Quantities::ZERO);
            assert_eq!(status.pause.is_empty(), fits, "{:?}", status.pause);
            if fits {
                assert!(survives_any_loss(&left, &book, &status.burst_headroom));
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

/// Two uneven pools remain after losing a. Pool b takes one $2,000 contract and pool c its reserve,
/// then nothing more.
#[test]
fn failover_a_stranded_sale_is_not_committed_and_a_downgrade_keeps_every_contract() {
    let with = |tokens| {
        let mut pools = vec![
            model_pool("syn-pool-a", "syn-up-a", ample(), LIVE),
            model_pool("syn-pool-b", "syn-up-b", ai(100, 90_000_000, 90), LIVE),
            model_pool("syn-pool-c", "syn-up-c", ai(900, tokens, 90), LIVE),
        ];
        pools.extend(compute_pools(LIVE));
        world(pools, LIVE)
    };
    let snapshot = with(2_500_000);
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
    let status = book.status(&with(2_499_999));
    assert_eq!(status.pause.len(), 1);
    assert_eq!(status.pause[0].code(), "CAPACITY_STRANDED");
    assert_eq!(status.burst_headroom, Quantities::ZERO);
    assert_eq!(book, accepted);
}
