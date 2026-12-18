use std::fmt;

use crate::evidence::Gap;
use crate::money::Overflow;
use crate::quantity::Resource;
use crate::supply::{PoolId, RouteCheck, RouteId, Service, UpstreamId};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Reason {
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
    ArithmeticOverflow,
}

impl Reason {
    pub(crate) fn route_gap(route: RouteId, check: RouteCheck, gap: Gap) -> Reason {
        match gap {
            Gap::Missing => Reason::RouteEvidenceMissing { route, check },
            Gap::Refuted => Reason::RouteEvidenceRefuted { route, check },
        }
    }

    /// Stable machine-readable code.
    pub fn code(&self) -> &'static str {
        match self {
            Reason::RouteEvidenceMissing { .. } => "ROUTE_EVIDENCE_MISSING",
            Reason::RouteEvidenceRefuted { .. } => "ROUTE_EVIDENCE_REFUTED",
            Reason::RouteCostUnknown { .. } => "ROUTE_COST_UNKNOWN",
            Reason::RouteCostAboveScreen { .. } => "ROUTE_COST_ABOVE_SCREEN",
            Reason::PoolUpstreamUnknown { .. } => "POOL_UPSTREAM_UNKNOWN",
            Reason::PoolCapacityUnknown { .. } => "POOL_CAPACITY_UNKNOWN",
            Reason::CapacityShortfall { .. } => "CAPACITY_SHORTFALL",
            Reason::ArithmeticOverflow => "ARITHMETIC_OVERFLOW",
        }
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
                let lost = lost.as_ref().map_or("none", |u| u.0.as_str());
                write!(
                    f,
                    " service={service} lost={lost} resource={} required={required} available={available}",
                    resource.name()
                )
            }
            Reason::ArithmeticOverflow => Ok(()),
        }
    }
}
