mod common;

use common::{ample, held_reasons, sale, two_group_pools, world};
use gannet_eligibility::book::{Decision, SalesBook, Snapshot};
use gannet_eligibility::evidence::{Basis, Evidence};
use gannet_eligibility::launch::LaunchCheck;
use gannet_eligibility::reason::Reason;
use gannet_eligibility::tier::{Feature, Phase, Tier};

const SYN: Basis = Basis::Synthetic;

fn full_world() -> Snapshot {
    world(two_group_pools(ample(), SYN), SYN)
}

fn preview(tier: Tier, snapshot: &Snapshot) -> Decision {
    SalesBook::default().preview(&sale("syn-buyer-1", tier, 1), snapshot, None)
}

fn qualified(decision: &Decision) -> bool {
    matches!(decision, Decision::Qualified { .. })
}

fn unlocked_above_usd100(tier: Tier) -> Vec<Feature> {
    let usd250 = [
        Feature::ExtraLargeMachines,
        Feature::EventNotifications,
        Feature::UsageExport,
    ];
    let usd500 = [Feature::NetworkControls, Feature::ScopedCredentials];
    match tier {
        Tier::Usd20 | Tier::Usd100 => vec![],
        Tier::Usd250 => usd250.to_vec(),
        Tier::Usd500 => [usd250.as_slice(), &usd500].concat(),
        Tier::Usd1000 | Tier::Usd2000 => {
            [usd250.as_slice(), &usd500, &[Feature::PrioritySupport]].concat()
        }
    }
}

#[test]
fn t13_every_tier_qualifies_in_a_fully_verified_world() {
    for tier in Tier::ALL {
        let decision = preview(tier, &full_world());
        assert!(qualified(&decision), "{tier}: {decision}");
    }
}

#[test]
fn t13_initial_tiers_qualify_without_pilot_results() {
    let mut snapshot = full_world();
    snapshot.launch.remove(&LaunchCheck::PilotResults);
    snapshot
        .features
        .retain(|f, _| f.min_tier() <= Tier::Usd100);
    for tier in [Tier::Usd20, Tier::Usd100] {
        assert_eq!(tier.phase(), Phase::Initial);
        let decision = preview(tier, &snapshot);
        assert!(qualified(&decision), "{tier}: {decision}");
    }
}

#[test]
fn t13_expansion_tiers_are_held_on_pilot_results_and_features_until_verified() {
    for tier in [Tier::Usd250, Tier::Usd500, Tier::Usd1000, Tier::Usd2000] {
        assert_eq!(tier.phase(), Phase::Expansion);
        let mut snapshot = full_world();
        snapshot.launch.remove(&LaunchCheck::PilotResults);
        snapshot
            .features
            .retain(|f, _| f.min_tier() <= Tier::Usd100);

        let mut expected = vec![Reason::LaunchCheckMissing {
            check: LaunchCheck::PilotResults,
        }];
        expected.extend(
            unlocked_above_usd100(tier)
                .into_iter()
                .map(|feature| Reason::FeatureEvidenceMissing { feature }),
        );
        assert_eq!(held_reasons(&preview(tier, &snapshot)), expected, "{tier}");

        snapshot
            .launch
            .insert(LaunchCheck::PilotResults, Evidence::Verified(SYN));
        for feature in unlocked_above_usd100(tier) {
            snapshot.features.insert(feature, Evidence::Verified(SYN));
        }
        let decision = preview(tier, &snapshot);
        assert!(qualified(&decision), "{tier}: {decision}");
    }
}

#[test]
fn t13_usd100_needs_its_own_features() {
    let mut snapshot = full_world();
    snapshot.features.clear();
    assert!(qualified(&preview(Tier::Usd20, &snapshot)));
    assert_eq!(
        held_reasons(&preview(Tier::Usd100, &snapshot)),
        [
            Reason::FeatureEvidenceMissing {
                feature: Feature::LargeMachines
            },
            Reason::FeatureEvidenceMissing {
                feature: Feature::NamedSnapshots
            },
        ]
    );
}

#[test]
fn t13_a_missing_ambiguous_charge_policy_holds_every_tier() {
    let mut snapshot = full_world();
    snapshot.launch.remove(&LaunchCheck::AmbiguousChargePolicy);
    for tier in Tier::ALL {
        assert_eq!(
            held_reasons(&preview(tier, &snapshot)),
            [Reason::LaunchCheckMissing {
                check: LaunchCheck::AmbiguousChargePolicy
            }],
            "{tier}"
        );
    }
}

#[test]
fn t13_a_refuted_reliability_check_holds_every_tier() {
    let mut snapshot = full_world();
    snapshot
        .launch
        .insert(LaunchCheck::Reliability, Evidence::Refuted);
    for tier in Tier::ALL {
        assert_eq!(
            held_reasons(&preview(tier, &snapshot)),
            [Reason::LaunchCheckRefuted {
                check: LaunchCheck::Reliability
            }],
            "{tier}"
        );
    }
}

#[test]
fn t13_every_required_launch_check_holds_when_missing() {
    let initial = [
        LaunchCheck::AdvertisedModels,
        LaunchCheck::PriceDisclosure,
        LaunchCheck::ProcessingApproval,
        LaunchCheck::SalesTerms,
        LaunchCheck::Privacy,
        LaunchCheck::Support,
        LaunchCheck::Rollback,
        LaunchCheck::Reliability,
        LaunchCheck::AmbiguousChargePolicy,
    ];
    for tier in Tier::ALL {
        let mut required = initial.to_vec();
        if tier >= Tier::Usd250 {
            required.push(LaunchCheck::PilotResults);
        }
        for check in required {
            let mut snapshot = full_world();
            snapshot.launch.remove(&check);
            assert_eq!(
                held_reasons(&preview(tier, &snapshot)),
                [Reason::LaunchCheckMissing { check }],
                "{tier} {}",
                check.name()
            );
        }
    }
}

#[test]
fn t13_the_same_privacy_evidence_serves_every_tier_and_a_gap_in_it_holds_every_tier() {
    let verified = full_world();
    let mut missing = verified.clone();
    missing.launch.remove(&LaunchCheck::Privacy);
    let mut refuted = verified.clone();
    refuted
        .launch
        .insert(LaunchCheck::Privacy, Evidence::Refuted);
    let check = LaunchCheck::Privacy;
    for tier in Tier::ALL {
        let decision = preview(tier, &verified);
        assert!(qualified(&decision), "{tier}: {decision}");
        assert_eq!(
            held_reasons(&preview(tier, &missing)),
            [Reason::LaunchCheckMissing { check }],
            "{tier}"
        );
        assert_eq!(
            held_reasons(&preview(tier, &refuted)),
            [Reason::LaunchCheckRefuted { check }],
            "{tier}"
        );
    }
}
