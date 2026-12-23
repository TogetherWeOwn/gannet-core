use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::MAX_COST_SHARE_BP;
use crate::evidence::{self, Basis, Evidence};
use crate::failover::{self, Failover};
use crate::money::Overflow;
use crate::quantity::{Quantities, Resource};
use crate::reason::Reason;
use crate::record::Claim;

id!(ModelId);
id!(UpstreamId);
id!(PoolId);
id!(RouteId);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Service {
    Model(ModelId),
    Compute,
}

impl Service {
    pub fn resources(&self) -> &'static [Resource] {
        match self {
            Service::Model(_) => &Resource::AI,
            Service::Compute => &Resource::COMPUTE,
        }
    }
}

impl fmt::Display for Service {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Service::Model(model) => write!(f, "model:{model}"),
            Service::Compute => f.write_str("compute"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RouteCheck {
    GatewayRights,
    ExactVersion,
    Capabilities,
    Context,
    /// Verified by evidence that the published text describes what this route does with data, that
    /// promised deletion works on it and that the supplier's terms are met. No named person has to
    /// pass it. The same evidence serves every sale that counts this route for this pool and
    /// service, and never another route.
    Privacy,
    Isolation,
    Region,
    Funding,
    QuotaTerms,
    DowngradeTerms,
    Upstream,
}

impl RouteCheck {
    pub const ALL: [RouteCheck; 11] = [
        RouteCheck::GatewayRights,
        RouteCheck::ExactVersion,
        RouteCheck::Capabilities,
        RouteCheck::Context,
        RouteCheck::Privacy,
        RouteCheck::Isolation,
        RouteCheck::Region,
        RouteCheck::Funding,
        RouteCheck::QuotaTerms,
        RouteCheck::DowngradeTerms,
        RouteCheck::Upstream,
    ];
    const COMPUTE: [RouteCheck; 8] = [
        RouteCheck::GatewayRights,
        RouteCheck::Privacy,
        RouteCheck::Isolation,
        RouteCheck::Region,
        RouteCheck::Funding,
        RouteCheck::QuotaTerms,
        RouteCheck::DowngradeTerms,
        RouteCheck::Upstream,
    ];

    pub fn required(service: &Service) -> &'static [RouteCheck] {
        match service {
            Service::Model(_) => &RouteCheck::ALL,
            Service::Compute => &RouteCheck::COMPUTE,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            RouteCheck::GatewayRights => "gateway_rights",
            RouteCheck::ExactVersion => "exact_version",
            RouteCheck::Capabilities => "capabilities",
            RouteCheck::Context => "context",
            RouteCheck::Privacy => "privacy",
            RouteCheck::Isolation => "isolation",
            RouteCheck::Region => "region",
            RouteCheck::Funding => "funding",
            RouteCheck::QuotaTerms => "quota_terms",
            RouteCheck::DowngradeTerms => "downgrade_terms",
            RouteCheck::Upstream => "upstream",
        }
    }
}

/// One way (a key or a name) to reach a pool for one service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub id: RouteId,
    pub service: Service,
    pub cost_bp: Option<u64>,
    pub evidence: BTreeMap<RouteCheck, Evidence>,
}

impl Route {
    fn verify(&self) -> Result<Vec<Basis>, Vec<Reason>> {
        let mut bases = Vec::new();
        let mut gaps = Vec::new();
        for &check in RouteCheck::required(&self.service) {
            match evidence::verify(self.evidence.get(&check)) {
                Ok(basis) => bases.push(basis),
                Err(gap) => gaps.push(Reason::route_gap(self.id.clone(), check, gap)),
            }
        }
        match self.cost_bp {
            None => gaps.push(Reason::RouteCostUnknown {
                route: self.id.clone(),
            }),
            Some(cost_bp) if cost_bp > MAX_COST_SHARE_BP => {
                gaps.push(Reason::RouteCostAboveScreen {
                    route: self.id.clone(),
                    cost_bp,
                })
            }
            Some(_) => {}
        }
        if gaps.is_empty() {
            Ok(bases)
        } else {
            Err(gaps)
        }
    }

    fn claims<'a>(&'a self, pool: &'a PoolId) -> impl Iterator<Item = Claim> + 'a {
        let checks = RouteCheck::required(&self.service)
            .iter()
            .map(|&check| Claim::Route {
                pool: pool.clone(),
                route: self.id.clone(),
                service: self.service.clone(),
                check,
            });
        let cost = self.cost_bp.map(|cost_bp| Claim::RouteCost {
            pool: pool.clone(),
            route: self.id.clone(),
            service: self.service.clone(),
            cost_bp,
        });
        checks.chain(cost)
    }
}

/// One shared quota. Its capacity counts once however many routes reach it, and every
/// pool behind the same upstream is lost together. A refuted check on any route to it
/// excludes it for that service, because contradictory evidence about one quota fails closed.
/// An upstream that any route's `Upstream` check refutes counts as unknown for every service.
/// Each route's `Upstream` check carries the basis for the pool's failure group, and an id
/// that does not parse is unknown, so a variant spelling never makes a second group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pool {
    pub id: PoolId,
    pub upstream: Option<UpstreamId>,
    pub capacity: Quantities,
    pub routes: Vec<Route>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputError {
    DuplicatePool(PoolId),
    DuplicateRoute(RouteId),
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InputError::DuplicatePool(pool) => write!(f, "duplicate pool id {pool}"),
            InputError::DuplicateRoute(route) => write!(f, "duplicate route id {route}"),
        }
    }
}

impl std::error::Error for InputError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Supply {
    pools: BTreeMap<PoolId, Pool>,
}

/// How services that share the customers' limits fare when any one failure group is lost.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assessment {
    /// Capacity that a loss leaves short or stranded, followed by every exclusion cause of the
    /// services concerned.
    pub reasons: Vec<Reason>,
    /// The basis of every check on every route counted in an eligible pool.
    pub consulted: Vec<Basis>,
    /// Every fact that counting those pools relied on, each pool's full route list included.
    pub claims: Vec<Claim>,
    /// The pools counted for each service. A trusted refutation of any route in one holds the sale.
    pub pools: Vec<(PoolId, Service)>,
    /// One pot for all of the services. After any one loss its whole amount fits in one pool of
    /// each service, beside every customer and the reserve. Zero when there is any reason, or no
    /// room for one more call or machine start.
    pub burst_headroom: Quantities,
}

/// What `Supply::count` found for one service.
struct Counted<'a> {
    pools: Vec<(&'a UpstreamId, &'a Pool)>,
    excluded: Vec<Reason>,
}

impl Supply {
    pub fn new(pools: Vec<Pool>) -> Result<Supply, InputError> {
        let mut by_id = BTreeMap::new();
        let mut route_ids = BTreeSet::new();
        for mut pool in pools {
            let contradicted = pool
                .routes
                .iter()
                .any(|r| r.evidence.get(&RouteCheck::Upstream) == Some(&Evidence::Refuted));
            pool.upstream = pool.upstream.filter(|_| !contradicted);
            for route in &pool.routes {
                if !route_ids.insert(route.id.clone()) {
                    return Err(InputError::DuplicateRoute(route.id.clone()));
                }
            }
            pool.routes.sort_by(|a, b| a.id.cmp(&b.id));
            match by_id.entry(pool.id.clone()) {
                Entry::Occupied(_) => return Err(InputError::DuplicatePool(pool.id)),
                Entry::Vacant(slot) => {
                    slot.insert(pool);
                }
            }
        }
        Ok(Supply { pools: by_id })
    }

    /// Assesses `services` together. They must all be models, or all be compute, because each of
    /// the `customers` may use any of them within one set of limits.
    pub fn assess(
        &self,
        services: &[Service],
        customers: &[Quantities],
    ) -> Result<Assessment, Overflow> {
        let demand = customers
            .iter()
            .try_fold(Quantities::ZERO, |sum, customer| sum.checked_add(customer))?;
        let required = demand.required_with_reserve()?;
        let mut assessment = Assessment {
            reasons: Vec::new(),
            consulted: Vec::new(),
            claims: Vec::new(),
            pools: Vec::new(),
            burst_headroom: Quantities::ZERO,
        };
        let mut excluded = Vec::new();
        let mut together: BTreeMap<&PoolId, failover::Pool> = BTreeMap::new();
        for (index, service) in services.iter().enumerate() {
            let counted = self.count(service, &mut assessment);
            let short = shortfalls(service, &counted.pools, &required)?;
            if !short.is_empty() {
                assessment.reasons.extend(short);
                assessment.reasons.extend_from_slice(&counted.excluded);
            }
            excluded.push(counted.excluded);
            for (upstream, pool) in counted.pools {
                let entry = together.entry(&pool.id).or_insert_with(|| failover::Pool {
                    upstream,
                    capacity: pool.capacity,
                    serves: vec![false; services.len()],
                });
                entry.serves[index] = true;
            }
        }
        let (true, Some(first)) = (assessment.reasons.is_empty(), services.first()) else {
            return Ok(assessment);
        };
        let pools: Vec<_> = together.into_values().collect();
        let mut reserve = required;
        for r in Resource::ALL {
            reserve[r] -= demand[r];
        }
        match failover::assess(first.resources(), customers, &pools, &reserve, &required) {
            Failover::Covered { burst } => assessment.burst_headroom = burst,
            Failover::Stranded { service, placed } => {
                assessment.reasons.push(Reason::CapacityStranded {
                    service: services[service].clone(),
                    customers: customers.len() as u64,
                    placed: placed as u64,
                });
                assessment.reasons.append(&mut excluded[service]);
            }
        }
        Ok(assessment)
    }

    /// Finds the pools that may serve `service`, and adds to `assessment` what counting them
    /// relies on.
    fn count(&self, service: &Service, assessment: &mut Assessment) -> Counted<'_> {
        let mut excluded = Vec::new();
        let mut eligible = Vec::new();
        for pool in self.pools.values() {
            let mut serving = pool
                .routes
                .iter()
                .filter(|r| r.service == *service)
                .peekable();
            if serving.peek().is_none() {
                continue;
            }
            let mut eligible_routes = 0;
            let mut refuted = false;
            let mut bases = Vec::new();
            let mut pool_claims = Vec::new();
            for route in serving {
                match route.verify() {
                    Ok(route_bases) => {
                        eligible_routes += 1;
                        bases.extend(route_bases);
                        pool_claims.extend(route.claims(&pool.id));
                    }
                    Err(reasons) => {
                        refuted |= reasons
                            .iter()
                            .any(|r| matches!(r, Reason::RouteEvidenceRefuted { .. }));
                        excluded.extend(reasons);
                    }
                }
            }
            let mut capacity_known = true;
            for &resource in service.resources() {
                if pool.capacity[resource] == 0 {
                    capacity_known = false;
                    excluded.push(Reason::PoolCapacityUnknown {
                        pool: pool.id.clone(),
                        resource,
                    });
                }
            }
            match &pool.upstream {
                None => excluded.push(Reason::PoolUpstreamUnknown {
                    pool: pool.id.clone(),
                }),
                Some(upstream) if capacity_known && eligible_routes > 0 && !refuted => {
                    eligible.push((upstream, pool));
                    assessment.pools.push((pool.id.clone(), service.clone()));
                    assessment.consulted.extend(bases);
                    let claims = &mut assessment.claims;
                    claims.extend(pool_claims);
                    claims.push(Claim::PoolRoutes {
                        pool: pool.id.clone(),
                        routes: pool
                            .routes
                            .iter()
                            .map(|r| (r.id.clone(), r.service.clone()))
                            .collect(),
                    });
                    claims.push(Claim::PoolUpstream {
                        pool: pool.id.clone(),
                        upstream: upstream.clone(),
                    });
                    claims.push(Claim::PoolCapacity {
                        pool: pool.id.clone(),
                        capacity: pool.capacity,
                    });
                }
                Some(_) => {}
            }
        }
        Counted {
            pools: eligible,
            excluded,
        }
    }
}

/// What each limit lacks in total after each loss.
fn shortfalls(
    service: &Service,
    pools: &[(&UpstreamId, &Pool)],
    required: &Quantities,
) -> Result<Vec<Reason>, Overflow> {
    let groups: BTreeSet<&UpstreamId> = pools.iter().map(|(upstream, _)| *upstream).collect();
    let mut losses: Vec<_> = groups.into_iter().map(Some).collect();
    if losses.is_empty() {
        losses.push(None);
    }
    let mut reasons = Vec::new();
    for lost in losses {
        let mut remaining = Quantities::ZERO;
        for &(upstream, pool) in pools {
            if Some(upstream) != lost {
                remaining = remaining.checked_add(&pool.capacity)?;
            }
        }
        for &resource in service.resources() {
            if remaining[resource] < required[resource] || lost.is_none() {
                reasons.push(Reason::CapacityShortfall {
                    service: service.clone(),
                    lost: lost.cloned(),
                    resource,
                    required: required[resource],
                    available: remaining[resource],
                });
            }
        }
    }
    Ok(reasons)
}
