#![allow(clippy::unwrap_used)]

use gannet_eligibility::quantity::{Quantities, Resource};
use gannet_eligibility::tier::{Contract, Feature, InvalidQuantity, Phase, Seats, Tier};

fn contract(tier: Tier, seats: u32) -> Contract {
    Contract {
        tier,
        seats: Seats::new(seats).unwrap(),
    }
}

fn entitlement(tier: Tier, seats: u32) -> Quantities {
    contract(tier, seats).entitlement().unwrap()
}

const APPROVED_SINGLE_SEAT: [(Resource, [u64; 6]); 8] = [
    (Resource::AiRequestsPerMinute, [5, 15, 30, 50, 75, 100]),
    (
        Resource::AiTokensPerMinute,
        [
            500_000, 1_500_000, 3_000_000, 5_000_000, 7_500_000, 10_000_000,
        ],
    ),
    (Resource::AiStreams, [2, 5, 10, 16, 24, 32]),
    (Resource::Machines, [1, 3, 6, 10, 16, 24]),
    (Resource::StartsPerMinute, [1, 2, 3, 4, 6, 8]),
    (Resource::StartsPerHour, [3, 8, 15, 25, 40, 60]),
    (Resource::StartsPerDay, [8, 24, 50, 90, 160, 240]),
    (Resource::SavedSlots, [0, 1, 2, 4, 8, 16]),
];

#[test]
fn tiers_single_seat_entitlements_match_the_approved_table() {
    for (resource, by_tier) in APPROVED_SINGLE_SEAT {
        for (tier, approved) in Tier::ALL.into_iter().zip(by_tier) {
            assert_eq!(
                entitlement(tier, 1)[resource],
                approved,
                "{tier} {}",
                resource.name()
            );
        }
    }
}

#[test]
fn tiers_single_seat_price_and_credit_match_the_approved_table() {
    let approved = [
        (Tier::Usd20, 2_000, 2_000),
        (Tier::Usd100, 10_000, 10_500),
        (Tier::Usd250, 25_000, 26_800),
        (Tier::Usd500, 50_000, 54_500),
        (Tier::Usd1000, 100_000, 111_000),
        (Tier::Usd2000, 200_000, 225_000),
    ];
    for (tier, price_cents, credit_cents) in approved {
        let one = contract(tier, 1);
        assert_eq!(one.price().unwrap().pico(), price_cents * 10_000_000_000);
        assert_eq!(one.credit().unwrap().pico(), credit_cents * 10_000_000_000);
    }
}

#[test]
fn tiers_five_usd20_seats_pool_per_the_seats_sheet() {
    assert_eq!(
        entitlement(Tier::Usd20, 5),
        Quantities([9, 900_000, 3, 1, 1, 5, 14, 0])
    );
}

#[test]
fn tiers_twenty_usd20_seats_cap_at_the_usd100_single_seat_row() {
    let twenty = entitlement(Tier::Usd20, 20);
    let usd100 = Quantities([15, 1_500_000, 5, 3, 2, 8, 24, 1]);
    for r in Resource::ALL {
        if r == Resource::SavedSlots {
            assert_eq!(
                twenty[r], 0,
                "saved slots scale with seats from a base of 0"
            );
        } else {
            assert_eq!(twenty[r], usd100[r], "{}", r.name());
        }
    }
}

#[test]
fn tiers_three_usd2000_seats_are_three_times_one() {
    assert_eq!(
        entitlement(Tier::Usd2000, 3),
        Quantities([300, 30_000_000, 96, 72, 24, 180, 720, 48])
    );
    assert_eq!(
        contract(Tier::Usd2000, 3).price().unwrap().pico(),
        6_000 * 1_000_000_000_000
    );
}

#[test]
fn tiers_feature_matrix_matches_the_unlock_list() {
    let first_tier = [
        (Feature::LargeMachines, Tier::Usd100),
        (Feature::NamedSnapshots, Tier::Usd100),
        (Feature::ExtraLargeMachines, Tier::Usd250),
        (Feature::EventNotifications, Tier::Usd250),
        (Feature::UsageExport, Tier::Usd250),
        (Feature::NetworkControls, Tier::Usd500),
        (Feature::ScopedCredentials, Tier::Usd500),
        (Feature::PrioritySupport, Tier::Usd1000),
    ];
    assert_eq!(first_tier.map(|(f, _)| f), Feature::ALL);
    for tier in Tier::ALL {
        for (feature, unlocks_at) in first_tier {
            let unlocked = tier >= unlocks_at;
            assert_eq!(
                tier.includes(feature),
                unlocked,
                "{tier} {}",
                feature.name()
            );
            assert_eq!(tier.features().contains(&feature), unlocked);
            if !unlocked {
                assert!(feature.min_tier() > tier, "remedy is a higher tier");
            }
        }
    }
}

#[test]
fn tiers_phases_split_initial_from_expansion() {
    let initial: Vec<Tier> = Tier::ALL
        .into_iter()
        .filter(|t| t.phase() == Phase::Initial)
        .collect();
    assert_eq!(initial, [Tier::Usd20, Tier::Usd100]);
}

#[test]
fn tiers_zero_seats_are_rejected() {
    assert_eq!(Seats::new(0), Err(InvalidQuantity));
    assert_eq!(Seats::new(1).unwrap().get(), 1);
}
