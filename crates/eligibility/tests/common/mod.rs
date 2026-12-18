//! Synthetic fixtures only. Every id is `syn-…` and no value describes a real supplier.
//! A fixture built on `Basis::SupplierWritten` or `Basis::Measured` is shape-only: it tests
//! how live-grade evidence flows through a decision and is not evidence about anyone.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};

use gannet_eligibility::book::{ContractId, Decision, LiveAuthority, Sale, SalesBook, Snapshot};
use gannet_eligibility::cash::{CashPosition, CloseId};
use gannet_eligibility::evidence::{Basis, Evidence};
use gannet_eligibility::launch::LaunchCheck;
use gannet_eligibility::money::Usd;
use gannet_eligibility::projection::Projection;
use gannet_eligibility::quantity::Quantities;
use gannet_eligibility::reason::Reason;
use gannet_eligibility::supply::{
    ModelId, Pool, PoolId, Route, RouteCheck, RouteId, Service, Supply, UpstreamId,
};
use gannet_eligibility::tier::{Contract, Feature, Seats, Tier};

pub const MODEL_A: &str = "syn-model-a";
pub const MODEL_B: &str = "syn-model-b";

pub fn model(id: &str) -> Service {
    Service::Model(ModelId::new(id))
}

pub fn ai(rpm: u64, tpm: u64, streams: u64) -> Quantities {
    Quantities([rpm, tpm, streams, 0, 0, 0, 0, 0])
}

pub fn ample() -> Quantities {
    Quantities([
        10_000,
        1_000_000_000,
        10_000,
        10_000,
        10_000,
        10_000,
        100_000,
        10_000,
    ])
}

pub fn dollars(d: u64) -> Usd {
    Usd::from_cents(d * 100).unwrap()
}

/// A route with every required check verified on `basis` and a cost inside the screen.
pub fn route(id: &str, service: Service, basis: Basis) -> Route {
    let evidence = RouteCheck::required(&service)
        .iter()
        .map(|&check| (check, Evidence::Verified(basis)))
        .collect();
    Route {
        id: RouteId::new(id),
        service,
        cost_bp: Some(5_000),
        evidence,
    }
}

pub fn upstream(id: &str) -> Option<UpstreamId> {
    Some(UpstreamId::new(id))
}

pub fn pool(id: &str, up: &str, capacity: Quantities, routes: Vec<Route>) -> Pool {
    Pool {
        id: PoolId::new(id),
        upstream: upstream(up),
        capacity,
        routes,
    }
}

/// A pool reached by one `MODEL_A` route named `<id>-route`.
pub fn model_pool(id: &str, up: &str, capacity: Quantities, basis: Basis) -> Pool {
    let routes = vec![route(&format!("{id}-route"), model(MODEL_A), basis)];
    pool(id, up, capacity, routes)
}

/// Two compute pools in their own upstreams, each ample.
pub fn compute_pools(basis: Basis) -> Vec<Pool> {
    ["syn-pool-c1", "syn-pool-c2"]
        .into_iter()
        .zip(["syn-up-c1", "syn-up-c2"])
        .map(|(id, up)| {
            let routes = vec![route(&format!("{id}-route"), Service::Compute, basis)];
            pool(id, up, ample(), routes)
        })
        .collect()
}

/// Two `MODEL_A` pools in different upstreams with the given AI capacity, plus ample compute.
pub fn two_group_pools(capacity: Quantities, basis: Basis) -> Vec<Pool> {
    let mut pools = vec![
        model_pool("syn-pool-a", "syn-up-a", capacity, basis),
        model_pool("syn-pool-b", "syn-up-b", capacity, basis),
    ];
    pools.extend(compute_pools(basis));
    pools
}

pub fn launch(basis: Basis) -> BTreeMap<LaunchCheck, Evidence> {
    LaunchCheck::ALL
        .into_iter()
        .map(|c| (c, Evidence::Verified(basis)))
        .collect()
}

pub fn features(basis: Basis) -> BTreeMap<Feature, Evidence> {
    Feature::ALL
        .into_iter()
        .map(|f| (f, Evidence::Verified(basis)))
        .collect()
}

/// $100,000 on hand and nothing owed.
pub fn cash(basis: Basis) -> CashPosition {
    CashPosition {
        close: CloseId::new("syn-close-2026-12"),
        basis,
        available: dollars(100_000),
        pending_settlement: Usd::ZERO,
        eligible_supplier_balances: Usd::ZERO,
        open_credit_face: Usd::ZERO,
        near_term_bills: Usd::ZERO,
        refunds_due: Usd::ZERO,
    }
}

pub fn contract(tier: Tier, seats: u32) -> Contract {
    Contract {
        tier,
        seats: Seats::new(seats).unwrap(),
    }
}

/// One single seat of every tier with no other cost: a positive stressed net.
pub fn projection(basis: Basis) -> Projection {
    Projection {
        basis,
        mix: Tier::ALL.into_iter().map(|t| contract(t, 1)).collect(),
        other_variable_cost: Usd::ZERO,
        fixed_cost: Usd::ZERO,
    }
}

pub fn world(pools: Vec<Pool>, basis: Basis) -> Snapshot {
    Snapshot {
        catalog: BTreeSet::from([ModelId::new(MODEL_A)]),
        supply: Supply::new(pools).unwrap(),
        launch: launch(basis),
        features: features(basis),
        cash: cash(basis),
        projection: projection(basis),
    }
}

/// The M9R world: two `MODEL_A` pools of 100 rpm, 10_000_000 tpm, 50 streams in
/// different upstreams, routes at 5_000 bp, ample compute.
pub fn m9r_world(basis: Basis) -> Snapshot {
    world(two_group_pools(ai(100, 10_000_000, 50), basis), basis)
}

pub fn sale(id: &str, tier: Tier, seats: u32) -> Sale {
    Sale {
        contract: ContractId::new(id),
        tier,
        seats: Seats::new(seats).unwrap(),
    }
}

/// `count` single-seat contracts of `tier`, ids `<prefix>-<n>`.
pub fn singles(prefix: &str, tier: Tier, count: usize) -> Vec<(ContractId, Contract)> {
    (0..count)
        .map(|n| (ContractId::new(format!("{prefix}-{n}")), contract(tier, 1)))
        .collect()
}

pub fn book(groups: Vec<Vec<(ContractId, Contract)>>) -> SalesBook {
    SalesBook::new(groups.into_iter().flatten().collect())
}

pub fn authority(tiers: &[Tier]) -> LiveAuthority {
    LiveAuthority {
        decision: "syn-decision-1".to_string(),
        tiers: tiers.iter().copied().collect(),
    }
}

pub fn held_reasons(decision: &Decision) -> &[Reason] {
    match decision {
        Decision::Held { reasons } => reasons,
        other => panic!("expected HELD, got {other}"),
    }
}

pub fn codes(decision: &Decision) -> BTreeSet<&'static str> {
    held_reasons(decision).iter().map(Reason::code).collect()
}
