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

    /// What one pool takes whole: a call or a machine start.
    pub(crate) fn unit(&self) -> Resource {
        match self {
            Service::Model(_) => Resource::AiRequestsPerMinute,
            Service::Compute => Resource::StartsPerDay,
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

/// How one service fares against a demand when any one failure group is lost.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assessment {
    /// Capacity that a loss leaves short or stranded, followed by every exclusion cause when there
    /// is any.
    pub reasons: Vec<Reason>,
    /// The basis of every check on every route counted in an eligible pool.
    pub consulted: Vec<Basis>,
    /// Every fact that counting those pools relied on, each pool's full route list included.
    pub claims: Vec<Claim>,
    /// The pools counted. A trusted refutation of any route in one holds the sale.
    pub pools: Vec<PoolId>,
    /// What the pools left after any one loss can serve together above the reserved base. Zero
    /// when a loss leaves less than that base.
    pub burst_headroom: Quantities,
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

    pub fn assess(&self, service: &Service, demand: &Quantities) -> Result<Assessment, Overflow> {
        let resources = service.resources();
        let required = demand.required_with_reserve()?;
        let mut excluded = Vec::new();
        let mut consulted = Vec::new();
        let mut claims = Vec::new();
        let mut pools = Vec::new();
        let mut eligible: Vec<(&UpstreamId, &Quantities)> = Vec::new();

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
            for &resource in resources {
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
                    eligible.push((upstream, &pool.capacity));
                    pools.push(pool.id.clone());
                    consulted.extend(bases);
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

        let groups: BTreeSet<&UpstreamId> =
            eligible.iter().map(|(upstream, _)| *upstream).collect();
        let mut reasons = Vec::new();
        if groups.is_empty() {
            for &resource in resources {
                reasons.push(Reason::CapacityShortfall {
                    service: service.clone(),
                    lost: None,
                    resource,
                    required: required[resource],
                    available: 0,
                });
            }
        }
        let mut worst: Option<Quantities> = None;
        for &lost in &groups {
            let mut left = Vec::new();
            let mut remaining = Quantities::ZERO;
            for &(upstream, capacity) in &eligible {
                if upstream != lost {
                    left.push(capacity);
                    remaining = remaining.checked_add(capacity)?;
                }
            }
            let short: Vec<Reason> = resources
                .iter()
                .filter(|&&resource| remaining[resource] < required[resource])
                .map(|&resource| Reason::CapacityShortfall {
                    service: service.clone(),
                    lost: Some(lost.clone()),
                    resource,
                    required: required[resource],
                    available: remaining[resource],
                })
                .collect();
            let mut limits = Quantities::ZERO;
            if short.is_empty() {
                match failover::assess(service, &left, remaining, demand, &required)? {
                    Failover::Serves(together) => limits = together,
                    Failover::Stranded { required, usable } => {
                        reasons.push(Reason::CapacityStranded {
                            service: service.clone(),
                            lost: lost.clone(),
                            resource: service.unit(),
                            required,
                            usable,
                        })
                    }
                }
            }
            reasons.extend(short);
            let worst = worst.get_or_insert(limits);
            for r in Resource::ALL {
                worst[r] = worst[r].min(limits[r]);
            }
        }

        let worst = worst.unwrap_or(Quantities::ZERO);
        let mut burst_headroom = Quantities::ZERO;
        for &resource in resources {
            burst_headroom[resource] = worst[resource].saturating_sub(required[resource]);
        }
        if !reasons.is_empty() {
            reasons.extend(excluded);
        }
        Ok(Assessment {
            reasons,
            consulted,
            claims,
            pools,
            burst_headroom,
        })
    }
}
