use std::collections::BTreeSet;

use gannet_eligibility::book::{ContractId, Decision};
use gannet_eligibility::evidence::Basis;
use gannet_eligibility::launch::LaunchCheck;
use gannet_eligibility::money::Usd;
use gannet_eligibility::quantity::Resource;
use gannet_eligibility::reason::Reason;
use gannet_eligibility::record::RecordProblem;
use gannet_eligibility::supply::{ModelId, PoolId, RouteCheck, RouteId, Service, UpstreamId};
use gannet_eligibility::tier::{Feature, Tier};

fn exhaustive_index(reason: &Reason) -> usize {
    match reason {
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
    }
}

fn samples() -> Vec<(Reason, &'static str)> {
    let route = || RouteId::parse("syn-route-b").unwrap();
    let pool = || PoolId::parse("syn-pool-b").unwrap();
    let cents = |c| Usd::from_cents(c).unwrap();
    vec![
        (
            Reason::LaunchCheckMissing {
                check: LaunchCheck::AmbiguousChargePolicy,
            },
            "LAUNCH_CHECK_MISSING check=ambiguous_charge_policy",
        ),
        (
            Reason::LaunchCheckRefuted {
                check: LaunchCheck::Reliability,
            },
            "LAUNCH_CHECK_REFUTED check=reliability",
        ),
        (
            Reason::FeatureEvidenceMissing {
                feature: Feature::UsageExport,
            },
            "FEATURE_EVIDENCE_MISSING feature=usage_export",
        ),
        (
            Reason::FeatureEvidenceRefuted {
                feature: Feature::PrioritySupport,
            },
            "FEATURE_EVIDENCE_REFUTED feature=priority_support",
        ),
        (
            Reason::RouteEvidenceMissing {
                route: route(),
                check: RouteCheck::Context,
            },
            "ROUTE_EVIDENCE_MISSING route=syn-route-b check=context",
        ),
        (
            Reason::RouteEvidenceRefuted {
                route: route(),
                check: RouteCheck::Funding,
            },
            "ROUTE_EVIDENCE_REFUTED route=syn-route-b check=funding",
        ),
        (
            Reason::RouteCostUnknown { route: route() },
            "ROUTE_COST_UNKNOWN route=syn-route-b",
        ),
        (
            Reason::RouteCostAboveScreen {
                route: route(),
                cost_bp: 6_001,
            },
            "ROUTE_COST_ABOVE_SCREEN route=syn-route-b cost_bp=6001",
        ),
        (
            Reason::PoolUpstreamUnknown { pool: pool() },
            "POOL_UPSTREAM_UNKNOWN pool=syn-pool-b",
        ),
        (
            Reason::PoolCapacityUnknown {
                pool: pool(),
                resource: Resource::AiStreams,
            },
            "POOL_CAPACITY_UNKNOWN pool=syn-pool-b resource=ai_streams",
        ),
        (
            Reason::CapacityShortfall {
                service: Service::Model(ModelId::parse("syn-model-a").unwrap()),
                lost: Some(UpstreamId::parse("syn-up-a").unwrap()),
                resource: Resource::AiRequestsPerMinute,
                required: 144,
                available: 138,
            },
            "CAPACITY_SHORTFALL service=model:syn-model-a lost=syn-up-a resource=ai_requests_per_minute required=144 available=138",
        ),
        (
            Reason::CapacityStranded {
                service: Service::Compute,
                lost: UpstreamId::parse("syn-up-a").unwrap(),
                resource: Resource::StartsPerDay,
                required: 715,
                usable: 38,
            },
            "CAPACITY_STRANDED service=compute lost=syn-up-a resource=starts_per_day required=715 usable=38",
        ),
        (Reason::CatalogEmpty, "CATALOG_EMPTY"),
        (
            Reason::CashShortfall {
                shortfall: cents(1_200),
            },
            "CASH_SHORTFALL shortfall=$12.000000000000",
        ),
        (
            Reason::StressMarginInsufficient {
                deficit: cents(4_106),
            },
            "STRESS_MARGIN_INSUFFICIENT deficit=$41.060000000000",
        ),
        (
            Reason::ProjectionShortOfBook {
                tier: Tier::Usd250,
                booked: 3,
                projected: 2,
            },
            "PROJECTION_SHORT_OF_BOOK tier=usd250 booked=3 projected=2",
        ),
        (
            Reason::NotAnIncrease {
                contract: ContractId::parse("syn-contract-1").unwrap(),
            },
            "NOT_AN_INCREASE contract=syn-contract-1",
        ),
        (Reason::ArithmeticOverflow, "ARITHMETIC_OVERFLOW"),
        (
            Reason::EvidenceNotLiveGrade {
                weakest: Basis::Research,
            },
            "EVIDENCE_NOT_LIVE_GRADE weakest=research",
        ),
        (Reason::LiveAuthorityAbsent, "LIVE_AUTHORITY_ABSENT"),
        (
            record("tier=usd250", RecordProblem::Absent),
            "RECORD_ABSENT tier=usd250",
        ),
        (
            record("pool_upstream=syn-pool-b", RecordProblem::WrongValue),
            "RECORD_WRONG_VALUE pool_upstream=syn-pool-b",
        ),
        (
            record("cash", RecordProblem::Unverifiable),
            "RECORD_UNVERIFIABLE cash",
        ),
        (
            record("pool_capacity=syn-pool-a", RecordProblem::Expired),
            "RECORD_EXPIRED pool_capacity=syn-pool-a",
        ),
        (
            record("route=syn-route-b check=funding", RecordProblem::Refuted),
            "RECORD_REFUTED route=syn-route-b check=funding",
        ),
        (
            record("projection", RecordProblem::NotLiveGrade),
            "RECORD_NOT_LIVE_GRADE projection",
        ),
        (
            record("route_cost=syn-route-b", RecordProblem::WrongDecision),
            "RECORD_WRONG_DECISION route_cost=syn-route-b",
        ),
        (
            record("pool_routes=syn-pool-b", RecordProblem::Contradicted),
            "RECORD_CONTRADICTED pool_routes=syn-pool-b",
        ),
    ]
}

fn record(claim: &str, problem: RecordProblem) -> Reason {
    Reason::Record {
        claim: claim.to_owned(),
        problem,
    }
}

#[test]
fn reason_codes_are_unique_and_every_variant_maps_to_one() {
    let unique: BTreeSet<&str> = Reason::CODES.into_iter().collect();
    assert_eq!(unique.len(), Reason::CODES.len());

    let samples = samples();
    let ordinals: BTreeSet<usize> = samples.iter().map(|(r, _)| exhaustive_index(r)).collect();
    assert_eq!(ordinals, (0..Reason::CODES.len()).collect());

    let codes: BTreeSet<&str> = samples.iter().map(|(r, _)| r.code()).collect();
    assert_eq!(codes, unique);
}

#[test]
fn reason_display_is_the_code_then_ordered_fields() {
    for (reason, text) in samples() {
        assert_eq!(reason.to_string(), text);
        assert!(text.starts_with(reason.code()));
    }
}

#[test]
fn decision_display_prints_the_outcome_then_one_reason_per_line() {
    let held = Decision::Held {
        reasons: vec![
            Reason::CatalogEmpty,
            Reason::CashShortfall {
                shortfall: Usd::from_cents(1_200).unwrap(),
            },
        ],
    };
    assert_eq!(
        held.to_string(),
        "HELD\nCATALOG_EMPTY\nCASH_SHORTFALL shortfall=$12.000000000000"
    );
    let qualified = Decision::Qualified {
        weakest: Basis::Synthetic,
        withheld: vec![
            Reason::EvidenceNotLiveGrade {
                weakest: Basis::Synthetic,
            },
            Reason::LiveAuthorityAbsent,
        ],
    };
    assert_eq!(
        qualified.to_string(),
        "QUALIFIED\nEVIDENCE_NOT_LIVE_GRADE weakest=synthetic\nLIVE_AUTHORITY_ABSENT"
    );
    assert_eq!(Decision::Authorized.to_string(), "AUTHORIZED");
}
