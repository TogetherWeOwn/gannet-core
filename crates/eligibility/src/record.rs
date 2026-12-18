//! Live authority rests on records held by a trusted registry. Outside tests no registry can be
//! built, so no sale is authorized until M9 supplies a verified record source.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::cash::CashPosition;
use crate::evidence::Basis;
use crate::launch::LaunchCheck;
use crate::projection::Projection;
use crate::quantity::Quantities;
use crate::supply::{ModelId, PoolId, RouteCheck, RouteId, Service, UpstreamId};
use crate::tier::{Feature, Tier};

id!(SourceId);
id!(DecisionId);

/// What a record attests, with the exact values a decision relies on. A route's claims name the
/// pool it reaches and the service it carries, so a record for one route never vouches for it
/// in another pool or for another service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Claim {
    /// The decision opens this tier for sale.
    Tier(Tier),
    Catalog(BTreeSet<ModelId>),
    Launch(LaunchCheck),
    Feature(Feature),
    Route {
        pool: PoolId,
        route: RouteId,
        service: Service,
        check: RouteCheck,
    },
    RouteCost {
        pool: PoolId,
        route: RouteId,
        service: Service,
        cost_bp: u64,
    },
    /// Every route the pool has, with the service each carries.
    PoolRoutes {
        pool: PoolId,
        routes: BTreeMap<RouteId, Service>,
    },
    PoolUpstream {
        pool: PoolId,
        upstream: UpstreamId,
    },
    PoolCapacity {
        pool: PoolId,
        capacity: Quantities,
    },
    Cash(CashPosition),
    Projection(Projection),
}

impl Claim {
    /// The pool and service the claim puts each route it names in.
    fn placements(&self) -> Vec<(&RouteId, (&PoolId, &Service))> {
        match self {
            Claim::Route {
                pool,
                route,
                service,
                ..
            }
            | Claim::RouteCost {
                pool,
                route,
                service,
                ..
            } => vec![(route, (pool, service))],
            Claim::PoolRoutes { pool, routes } => routes
                .iter()
                .map(|(route, service)| (route, (pool, service)))
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// The subject of the claim, without its values.
impl fmt::Display for Claim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Claim::Tier(tier) => write!(f, "tier={tier}"),
            Claim::Catalog(_) => f.write_str("catalog"),
            Claim::Launch(check) => write!(f, "launch={}", check.name()),
            Claim::Feature(feature) => write!(f, "feature={}", feature.name()),
            Claim::Route { route, check, .. } => {
                write!(f, "route={route} check={}", check.name())
            }
            Claim::RouteCost { route, .. } => write!(f, "route_cost={route}"),
            Claim::PoolRoutes { pool, .. } => write!(f, "pool_routes={pool}"),
            Claim::PoolUpstream { pool, .. } => write!(f, "pool_upstream={pool}"),
            Claim::PoolCapacity { pool, .. } => write!(f, "pool_capacity={pool}"),
            Claim::Cash(_) => f.write_str("cash"),
            Claim::Projection(_) => f.write_str("projection"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Supports,
    Refutes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub claim: Claim,
    pub source: SourceId,
    pub decision: DecisionId,
    pub basis: Basis,
    /// Unix seconds. `valid_from` is inclusive and `valid_until` exclusive.
    pub valid_from: u64,
    pub valid_until: u64,
    pub verdict: Verdict,
}

/// Why a consulted claim has no usable record. Up to `WrongDecision`, later variants got further
/// through the checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RecordProblem {
    Absent,
    WrongValue,
    Unverifiable,
    Expired,
    Refuted,
    NotLiveGrade,
    WrongDecision,
    /// A trusted, current record supports another value for the claim's subject.
    Contradicted,
}

impl RecordProblem {
    /// Trusted, current records stand against the claim, so the sale is held, not just withheld.
    pub fn holds(self) -> bool {
        matches!(self, RecordProblem::Refuted | RecordProblem::Contradicted)
    }
}

/// Records from trusted sources, read at one instant. It has no public constructor, so code
/// outside this crate's tests cannot authorize a sale.
///
/// ```compile_fail,E0599
/// gannet_eligibility::record::Registry::new(Default::default(), 0, Vec::new());
/// ```
///
/// ```compile_fail,E0599
/// let _: gannet_eligibility::record::Registry = Default::default();
/// ```
///
/// ```compile_fail,E0451
/// gannet_eligibility::record::Registry {
///     trusted: Default::default(),
///     now: 0,
///     records: Vec::new(),
/// };
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Registry {
    trusted: BTreeSet<SourceId>,
    now: u64,
    records: Vec<Record>,
}

impl Registry {
    #[cfg(test)]
    pub(crate) fn new(trusted: BTreeSet<SourceId>, now: u64, records: Vec<Record>) -> Registry {
        Registry {
            trusted,
            now,
            records,
        }
    }

    /// A claim passes when a trusted, current, live-grade record for `decision` supports its
    /// exact values, and no trusted, current record refutes them, supports other values for the
    /// same subject or places one of its routes elsewhere. Records speak for the world, so those
    /// count whatever their decision or basis.
    pub(crate) fn check(&self, claim: &Claim, decision: &DecisionId) -> Result<(), RecordProblem> {
        let subject = claim.to_string();
        let mut supported = false;
        let mut against = self.misplaces(claim).then_some(RecordProblem::Contradicted);
        let mut closest = RecordProblem::Absent;
        for record in self
            .records
            .iter()
            .filter(|r| r.claim.to_string() == subject)
        {
            match self.judge(record, claim, decision) {
                Ok(()) => supported = true,
                Err(problem) if problem.holds() => against = against.max(Some(problem)),
                Err(problem) => closest = closest.max(problem),
            }
        }
        match against {
            Some(problem) => Err(problem),
            None if supported => Ok(()),
            None => Err(closest),
        }
    }

    /// Trusted, current refutations of any route check the records place in `pool` for `service`,
    /// and of any upstream check there. Each excludes the pool, whatever routes the caller lists.
    pub(crate) fn refuted_routes<'r>(
        &'r self,
        pool: &'r PoolId,
        service: &'r Service,
    ) -> impl Iterator<Item = &'r Claim> {
        self.records
            .iter()
            .filter(|r| r.verdict == Verdict::Refutes && self.speaks(r))
            .map(|r| &r.claim)
            .filter(move |claim| {
                matches!(claim, Claim::Route { pool: p, service: s, check, .. }
                    if p == pool && (s == service || *check == RouteCheck::Upstream))
            })
    }

    /// Whether a trusted, current record of either verdict puts a route the claim places in
    /// another pool or service. Route ids are unique across pools, so such a record contradicts
    /// the claim whatever pool it names, counted or not.
    fn misplaces(&self, claim: &Claim) -> bool {
        let placed = claim.placements();
        self.records
            .iter()
            .filter(|r| self.speaks(r))
            .flat_map(|r| r.claim.placements())
            .any(|(route, at)| {
                placed
                    .iter()
                    .any(|&(ours, here)| route == ours && at != here)
            })
    }

    fn speaks(&self, record: &Record) -> bool {
        self.trusted.contains(&record.source)
            && (record.valid_from..record.valid_until).contains(&self.now)
    }

    fn judge(
        &self,
        record: &Record,
        claim: &Claim,
        decision: &DecisionId,
    ) -> Result<(), RecordProblem> {
        if record.claim != *claim {
            if record.verdict == Verdict::Supports && self.speaks(record) {
                Err(RecordProblem::Contradicted)
            } else {
                Err(RecordProblem::WrongValue)
            }
        } else if !self.trusted.contains(&record.source) {
            Err(RecordProblem::Unverifiable)
        } else if !(record.valid_from..record.valid_until).contains(&self.now) {
            Err(RecordProblem::Expired)
        } else if record.verdict == Verdict::Refutes {
            Err(RecordProblem::Refuted)
        } else if !record.basis.is_live_grade() {
            Err(RecordProblem::NotLiveGrade)
        } else if record.decision != *decision {
            Err(RecordProblem::WrongDecision)
        } else {
            Ok(())
        }
    }
}

/// A decision and the registry that holds its records.
#[derive(Clone, Copy, Debug)]
pub struct Authority<'a> {
    pub decision: &'a DecisionId,
    pub registry: &'a Registry,
}
