//! Synthetic fixtures only. Every id is `syn-…` and no value describes a real supplier.
#![allow(dead_code)]

use gannet_eligibility::evidence::{Basis, Evidence};
use gannet_eligibility::quantity::Quantities;
use gannet_eligibility::supply::{
    ModelId, Pool, PoolId, Route, RouteCheck, RouteId, Service, UpstreamId,
};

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

pub fn pool(id: &str, upstream: &str, capacity: Quantities, routes: Vec<Route>) -> Pool {
    Pool {
        id: PoolId::new(id),
        upstream: Some(UpstreamId::new(upstream)),
        capacity,
        routes,
    }
}

pub fn upstream(id: &str) -> Option<UpstreamId> {
    Some(UpstreamId::new(id))
}
