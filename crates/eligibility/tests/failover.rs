//! After each upstream loss, the pools that remain must serve the book and the sale together.
mod common;

use common::{ample, book, compute_pools, model_pool, pool, route, sale, singles, world};
use gannet_eligibility::book::{Decision, SalesBook, Snapshot};
use gannet_eligibility::evidence::Basis;
use gannet_eligibility::quantity::Quantities;
use gannet_eligibility::supply::{Pool, Service};
use gannet_eligibility::tier::Tier;

const SYN: Basis = Basis::Synthetic;

/// One accepted contract on every plan.
fn one_of_each() -> SalesBook {
    book(
        Tier::ALL
            .into_iter()
            .map(|tier| singles(&format!("syn-base-{tier}"), tier, 1))
            .collect(),
    )
}

fn compute_pool(id: &str, up: &str, capacity: Quantities) -> Pool {
    let routes = vec![route(&format!("{id}-route"), Service::Compute, SYN)];
    pool(id, up, capacity, routes)
}

/// Pool a is ample. Without it, b has the requests and c has the tokens.
fn lopsided_models() -> Snapshot {
    let mut pools = vec![
        model_pool("syn-pool-a", "syn-up-a", ample(), SYN),
        model_pool(
            "syn-pool-b",
            "syn-up-b",
            common::ai(900, 2_000_000, 300),
            SYN,
        ),
        model_pool(
            "syn-pool-c",
            "syn-up-c",
            common::ai(12, 90_000_000, 300),
            SYN,
        ),
    ];
    pools.extend(compute_pools(SYN));
    world(pools, SYN)
}

/// Pool a is ample. Without it, b has the machines and c has the starts.
fn lopsided_computers() -> Snapshot {
    let model = |id: &str, up: &str| model_pool(id, up, ample(), SYN);
    world(
        vec![
            model("syn-pool-m1", "syn-up-m1"),
            model("syn-pool-m2", "syn-up-m2"),
            compute_pool("syn-pool-a", "syn-up-a", ample()),
            compute_pool(
                "syn-pool-b",
                "syn-up-b",
                Quantities([0, 0, 0, 400, 3, 20, 60, 400]),
            ),
            compute_pool(
                "syn-pool-c",
                "syn-up-c",
                Quantities([0, 0, 0, 5, 200, 1_000, 5_000, 400]),
            ),
        ],
        SYN,
    )
}

#[test]
fn failover_limits_no_remaining_pool_can_use_together_hold_every_tier() {
    let accepted = one_of_each();
    for (name, snapshot) in [
        ("models", lopsided_models()),
        ("computers", lopsided_computers()),
    ] {
        let status = accepted.status(&snapshot);
        assert!(!status.pause.is_empty(), "{name}: sales stay open");
        assert_eq!(status.burst_headroom, Quantities::ZERO, "{name}");
        for tier in Tier::ALL {
            let decision = accepted.preview(&sale("syn-buyer-1", tier, 1), &snapshot, None);
            assert!(
                matches!(decision, Decision::Held { .. }),
                "{name} {tier}: {decision}"
            );
        }
    }
}
