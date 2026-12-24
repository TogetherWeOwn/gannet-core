#![allow(dead_code, clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet};

use gannet_eligibility::book::{ContractId, Decision, Sale, SalesBook, Snapshot};
use gannet_eligibility::cash::{CashPosition, CloseId};
use gannet_eligibility::evidence::{Basis, Evidence};
use gannet_eligibility::launch::LaunchCheck;
use gannet_eligibility::money::Usd;
use gannet_eligibility::projection::Projection;
use gannet_eligibility::quantity::{Quantities, Resource};
use gannet_eligibility::reason::Reason;
use gannet_eligibility::supply::{
    ModelId, Pool, PoolId, Route, RouteCheck, RouteId, Service, Supply, UpstreamId,
};
use gannet_eligibility::tier::{Contract, Feature, Seats, Tier};

pub const MODEL_A: &str = "syn-model-a";
pub const MODEL_B: &str = "syn-model-b";

pub fn model(id: &str) -> Service {
    Service::Model(ModelId::parse(id).unwrap())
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

pub fn route(id: &str, service: Service, basis: Basis) -> Route {
    let evidence = RouteCheck::required(&service)
        .iter()
        .map(|&check| (check, Evidence::Verified(basis)))
        .collect();
    Route {
        id: RouteId::parse(id).unwrap(),
        service,
        cost_bp: Some(5_000),
        evidence,
    }
}

pub fn upstream(id: &str) -> Option<UpstreamId> {
    UpstreamId::parse(id).ok()
}

pub fn pool(id: &str, up: &str, capacity: Quantities, routes: Vec<Route>) -> Pool {
    Pool {
        id: PoolId::parse(id).unwrap(),
        upstream: upstream(up),
        capacity,
        routes,
    }
}

pub fn model_pool(id: &str, up: &str, capacity: Quantities, basis: Basis) -> Pool {
    let routes = vec![route(&format!("{id}-route"), model(MODEL_A), basis)];
    pool(id, up, capacity, routes)
}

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

pub fn cash(basis: Basis) -> CashPosition {
    CashPosition {
        close: CloseId::parse("syn-close-2026-12").unwrap(),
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

pub fn projection(basis: Basis) -> Projection {
    Projection {
        basis,
        mix: Tier::ALL.into_iter().map(|t| contract(t, 1_000)).collect(),
        other_variable_cost: Usd::ZERO,
        fixed_cost: Usd::ZERO,
    }
}

pub fn world(pools: Vec<Pool>, basis: Basis) -> Snapshot {
    Snapshot {
        catalog: BTreeSet::from([ModelId::parse(MODEL_A).unwrap()]),
        supply: Supply::new(pools).unwrap(),
        launch: launch(basis),
        features: features(basis),
        cash: cash(basis),
        projection: projection(basis),
    }
}

pub fn two_route_world(basis: Basis) -> Snapshot {
    world(two_group_pools(ai(100, 10_000_000, 50), basis), basis)
}

pub fn sale(id: &str, tier: Tier, seats: u32) -> Sale {
    Sale {
        contract: ContractId::parse(id).unwrap(),
        tier,
        seats: Seats::new(seats).unwrap(),
    }
}

pub fn singles(prefix: &str, tier: Tier, count: usize) -> Vec<(ContractId, Contract)> {
    (0..count)
        .map(|n| {
            (
                ContractId::parse(format!("{prefix}-{n}")).unwrap(),
                contract(tier, 1),
            )
        })
        .collect()
}

pub fn book(groups: Vec<Vec<(ContractId, Contract)>>) -> SalesBook {
    SalesBook::new(groups.into_iter().flatten().collect())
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

/// Finds out by trying every choice whether each customer can have a home pool and a backup pool
/// behind another upstream, with room for all of its limits whichever upstream is lost. `extra` is
/// one more customer. The reserve on `customers` must then fit in the room left, by amount.
pub fn every_customer_fits(
    limits: &[Resource],
    pools: &[(String, Quantities)],
    customers: &[Quantities],
    extra: &Quantities,
) -> bool {
    let mut all = customers.to_vec();
    if limits.iter().any(|&r| extra[r] > 0) {
        all.push(*extra);
    }
    let booked = customers
        .iter()
        .fold(Quantities::ZERO, |sum, c| sum.checked_add(c).unwrap());
    let mut reserve = booked.required_with_reserve().unwrap();
    for r in Resource::ALL {
        reserve[r] -= booked[r];
    }
    let lost: BTreeSet<&String> = pools.iter().map(|(up, _)| up).collect();
    let left = lost
        .into_iter()
        .map(|gone| {
            let room = |(up, capacity): &(String, Quantities)| (up != gone).then_some(*capacity);
            pools.iter().map(room).collect()
        })
        .collect();
    place_all(limits, pools, &all, &reserve, left)
}

/// `left` is the room in each pool after each loss, or nothing where that loss takes the pool.
fn place_all(
    limits: &[Resource],
    pools: &[(String, Quantities)],
    customers: &[Quantities],
    reserve: &Quantities,
    left: Vec<Vec<Option<Quantities>>>,
) -> bool {
    let Some((customer, others)) = customers.split_first() else {
        return left.iter().all(|room| holds(limits, room, reserve));
    };
    // No choice below this one can work when a limit already lacks room in total.
    let short = |room: &Vec<Option<Quantities>>| {
        limits.iter().any(|&r| {
            let needed = reserve[r] + customers.iter().map(|c| c[r]).sum::<u64>();
            room.iter().flatten().map(|room| room[r]).sum::<u64>() < needed
        })
    };
    if left.iter().any(short) {
        return false;
    }
    for home in 0..pools.len() {
        for backup in (0..pools.len()).filter(|&b| pools[b].0 != pools[home].0) {
            let mut after = left.clone();
            let fits = after.iter_mut().all(|room| {
                let used = if room[home].is_some() { home } else { backup };
                let room = room[used].as_mut().unwrap();
                limits.iter().all(|&r| {
                    let enough = room[r] >= customer[r];
                    room[r] = room[r].saturating_sub(customer[r]);
                    enough
                })
            });
            if fits && place_all(limits, pools, others, reserve, after) {
                return true;
            }
        }
    }
    false
}

/// Whether parts of `reserve` that keep its proportions fill it. The product of its amounts is a
/// number of parts that cuts each of them without a remainder.
pub fn holds(limits: &[Resource], room: &[Option<Quantities>], reserve: &Quantities) -> bool {
    let used: Vec<_> = limits.iter().filter(|&&r| reserve[r] > 0).collect();
    let parts: u128 = used.iter().map(|&&r| u128::from(reserve[r])).product();
    let part = |room: &Quantities| {
        let each = used
            .iter()
            .map(|&&r| u128::from(room[r]) * parts / u128::from(reserve[r]));
        each.min().unwrap()
    };
    used.is_empty() || room.iter().flatten().map(part).sum::<u128>() >= parts
}
