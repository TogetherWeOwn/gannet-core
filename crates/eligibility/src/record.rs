//! Live authority rests on records held by a trusted registry. Outside tests no registry can be
//! built, so no sale is authorized until M9 supplies a verified record source.
use std::collections::BTreeSet;
use std::fmt;

use crate::cash::CashPosition;
use crate::evidence::Basis;
use crate::launch::LaunchCheck;
use crate::projection::Projection;
use crate::quantity::Quantities;
use crate::supply::{ModelId, PoolId, RouteCheck, RouteId, UpstreamId};
use crate::tier::{Feature, Tier};

id!(SourceId);
id!(DecisionId);

/// What a record attests, with the exact values a decision relies on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Claim {
    /// The decision opens this tier for sale.
    Tier(Tier),
    Catalog(BTreeSet<ModelId>),
    Launch(LaunchCheck),
    Feature(Feature),
    Route {
        route: RouteId,
        check: RouteCheck,
    },
    RouteCost {
        route: RouteId,
        cost_bp: u64,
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

/// The subject of the claim, without its values.
impl fmt::Display for Claim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Claim::Tier(tier) => write!(f, "tier={tier}"),
            Claim::Catalog(_) => f.write_str("catalog"),
            Claim::Launch(check) => write!(f, "launch={}", check.name()),
            Claim::Feature(feature) => write!(f, "feature={}", feature.name()),
            Claim::Route { route, check } => write!(f, "route={route} check={}", check.name()),
            Claim::RouteCost { route, .. } => write!(f, "route_cost={route}"),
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

/// Why a consulted claim has no usable record. Later variants got further through the checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RecordProblem {
    Absent,
    WrongValue,
    Unverifiable,
    Expired,
    Refuted,
    NotLiveGrade,
    WrongDecision,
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
    /// exact values and no trusted, current record refutes them.
    pub(crate) fn check(&self, claim: &Claim, decision: &DecisionId) -> Result<(), RecordProblem> {
        let subject = claim.to_string();
        let mut supported = false;
        let mut closest = RecordProblem::Absent;
        for record in self
            .records
            .iter()
            .filter(|r| r.claim.to_string() == subject)
        {
            match self.judge(record, claim, decision) {
                Ok(()) => supported = true,
                Err(RecordProblem::Refuted) => return Err(RecordProblem::Refuted),
                Err(problem) => closest = closest.max(problem),
            }
        }
        if supported { Ok(()) } else { Err(closest) }
    }

    fn judge(
        &self,
        record: &Record,
        claim: &Claim,
        decision: &DecisionId,
    ) -> Result<(), RecordProblem> {
        if record.claim != *claim {
            Err(RecordProblem::WrongValue)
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
