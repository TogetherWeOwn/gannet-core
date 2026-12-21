use std::fmt;

use crate::book::ContractId;
use crate::evidence::{Basis, Gap};
use crate::launch::LaunchCheck;
use crate::money::{Overflow, Usd};
use crate::quantity::Resource;
use crate::record::RecordProblem;
use crate::supply::{PoolId, RouteCheck, RouteId, Service, UpstreamId};
use crate::tier::{Feature, Tier};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Reason {
    LaunchCheckMissing {
        check: LaunchCheck,
    },
    LaunchCheckRefuted {
        check: LaunchCheck,
    },
    FeatureEvidenceMissing {
        feature: Feature,
    },
    FeatureEvidenceRefuted {
        feature: Feature,
    },
    RouteEvidenceMissing {
        route: RouteId,
        check: RouteCheck,
    },
    RouteEvidenceRefuted {
        route: RouteId,
        check: RouteCheck,
    },
    RouteCostUnknown {
        route: RouteId,
    },
    RouteCostAboveScreen {
        route: RouteId,
        cost_bp: u64,
    },
    PoolUpstreamUnknown {
        pool: PoolId,
    },
    PoolCapacityUnknown {
        pool: PoolId,
        resource: Resource,
    },
    /// Losing `lost` leaves `available` of `resource` against `required`.
    /// `lost` is `None` when no eligible pool exists.
    CapacityShortfall {
        service: Service,
        lost: Option<UpstreamId>,
        resource: Resource,
        required: u64,
        available: u64,
    },
    /// Losing `lost` leaves enough of every resource in total, but the pools that remain can serve
    /// only `usable` of `required` equal calls or starts, counted whole in `resource`.
    CapacityStranded {
        service: Service,
        lost: UpstreamId,
        resource: Resource,
        required: u64,
        usable: u64,
    },
    CatalogEmpty,
    CashShortfall {
        shortfall: Usd,
    },
    StressMarginInsufficient {
        deficit: Usd,
    },
    /// The book after the sale holds `booked` seats of `tier` against `projected`.
    ProjectionShortOfBook {
        tier: Tier,
        booked: u64,
        projected: u64,
    },
    NotAnIncrease {
        contract: ContractId,
    },
    ArithmeticOverflow,
    EvidenceNotLiveGrade {
        weakest: Basis,
    },
    LiveAuthorityAbsent,
    /// No trusted record proves `claim`, named by its subject, or trusted records stand against it.
    Record {
        claim: String,
        problem: RecordProblem,
    },
}

impl Reason {
    pub const CODES: [&'static str; 28] = [
        "LAUNCH_CHECK_MISSING",
        "LAUNCH_CHECK_REFUTED",
        "FEATURE_EVIDENCE_MISSING",
        "FEATURE_EVIDENCE_REFUTED",
        "ROUTE_EVIDENCE_MISSING",
        "ROUTE_EVIDENCE_REFUTED",
        "ROUTE_COST_UNKNOWN",
        "ROUTE_COST_ABOVE_SCREEN",
        "POOL_UPSTREAM_UNKNOWN",
        "POOL_CAPACITY_UNKNOWN",
        "CAPACITY_SHORTFALL",
        "CAPACITY_STRANDED",
        "CATALOG_EMPTY",
        "CASH_SHORTFALL",
        "STRESS_MARGIN_INSUFFICIENT",
        "PROJECTION_SHORT_OF_BOOK",
        "NOT_AN_INCREASE",
        "ARITHMETIC_OVERFLOW",
        "EVIDENCE_NOT_LIVE_GRADE",
        "LIVE_AUTHORITY_ABSENT",
        "RECORD_ABSENT",
        "RECORD_WRONG_VALUE",
        "RECORD_UNVERIFIABLE",
        "RECORD_EXPIRED",
        "RECORD_REFUTED",
        "RECORD_NOT_LIVE_GRADE",
        "RECORD_WRONG_DECISION",
        "RECORD_CONTRADICTED",
    ];

    pub(crate) fn launch_gap(check: LaunchCheck, gap: Gap) -> Reason {
        match gap {
            Gap::Missing => Reason::LaunchCheckMissing { check },
            Gap::Refuted => Reason::LaunchCheckRefuted { check },
        }
    }

    pub(crate) fn feature_gap(feature: Feature, gap: Gap) -> Reason {
        match gap {
            Gap::Missing => Reason::FeatureEvidenceMissing { feature },
            Gap::Refuted => Reason::FeatureEvidenceRefuted { feature },
        }
    }

    pub(crate) fn route_gap(route: RouteId, check: RouteCheck, gap: Gap) -> Reason {
        match gap {
            Gap::Missing => Reason::RouteEvidenceMissing { route, check },
            Gap::Refuted => Reason::RouteEvidenceRefuted { route, check },
        }
    }

    /// Stable machine-readable code, one of `Reason::CODES`.
    pub fn code(&self) -> &'static str {
        Reason::CODES[match self {
            Reason::LaunchCheckMissing { .. } => 0,
            Reason::LaunchCheckRefuted { .. } => 1,
            Reason::FeatureEvidenceMissing { .. } => 2,
            Reason::FeatureEvidenceRefuted { .. } => 3,
            Reason::RouteEvidenceMissing { .. } => 4,
            Reason::RouteEvidenceRefuted { .. } => 5,
            Reason::RouteCostUnknown { .. } => 6,
            Reason::RouteCostAboveScreen { .. } => 7,
            Reason::PoolUpstreamUnknown { .. } => 8,
            Reason::PoolCapacityUnknown { .. } => 9,
            Reason::CapacityShortfall { .. } => 10,
            Reason::CapacityStranded { .. } => 11,
            Reason::CatalogEmpty => 12,
            Reason::CashShortfall { .. } => 13,
            Reason::StressMarginInsufficient { .. } => 14,
            Reason::ProjectionShortOfBook { .. } => 15,
            Reason::NotAnIncrease { .. } => 16,
            Reason::ArithmeticOverflow => 17,
            Reason::EvidenceNotLiveGrade { .. } => 18,
            Reason::LiveAuthorityAbsent => 19,
            Reason::Record { problem, .. } => 20 + *problem as usize,
        }]
    }
}

impl From<Overflow> for Reason {
    fn from(_: Overflow) -> Reason {
        Reason::ArithmeticOverflow
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())?;
        match self {
            Reason::LaunchCheckMissing { check } | Reason::LaunchCheckRefuted { check } => {
                write!(f, " check={}", check.name())
            }
            Reason::FeatureEvidenceMissing { feature }
            | Reason::FeatureEvidenceRefuted { feature } => {
                write!(f, " feature={}", feature.name())
            }
            Reason::RouteEvidenceMissing { route, check }
            | Reason::RouteEvidenceRefuted { route, check } => {
                write!(f, " route={route} check={}", check.name())
            }
            Reason::RouteCostUnknown { route } => write!(f, " route={route}"),
            Reason::RouteCostAboveScreen { route, cost_bp } => {
                write!(f, " route={route} cost_bp={cost_bp}")
            }
            Reason::PoolUpstreamUnknown { pool } => write!(f, " pool={pool}"),
            Reason::PoolCapacityUnknown { pool, resource } => {
                write!(f, " pool={pool} resource={}", resource.name())
            }
            Reason::CapacityShortfall {
                service,
                lost,
                resource,
                required,
                available,
            } => {
                let lost = lost.as_ref().map_or("none", |u| u.as_str());
                write!(
                    f,
                    " service={service} lost={lost} resource={} required={required} available={available}",
                    resource.name()
                )
            }
            Reason::CapacityStranded {
                service,
                lost,
                resource,
                required,
                usable,
            } => write!(
                f,
                " service={service} lost={lost} resource={} required={required} usable={usable}",
                resource.name()
            ),
            Reason::CashShortfall { shortfall } => write!(f, " shortfall={shortfall}"),
            Reason::StressMarginInsufficient { deficit } => write!(f, " deficit={deficit}"),
            Reason::ProjectionShortOfBook {
                tier,
                booked,
                projected,
            } => write!(f, " tier={tier} booked={booked} projected={projected}"),
            Reason::Record { claim, .. } => write!(f, " {claim}"),
            Reason::NotAnIncrease { contract } => write!(f, " contract={contract}"),
            Reason::EvidenceNotLiveGrade { weakest } => write!(f, " weakest={}", weakest.name()),
            Reason::CatalogEmpty | Reason::ArithmeticOverflow | Reason::LiveAuthorityAbsent => {
                Ok(())
            }
        }
    }
}
