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

// Approved pricing pages 1 to 3: rpm, tpm, streams, machines, starts/min, /hour, /day, saved slots.
const APPROVED_SINGLE_SEAT: [(Tier, [u64; 8]); 6] = [
    (Tier::Usd20, [5, 500_000, 2, 1, 1, 3, 8, 0]),
    (Tier::Usd100, [15, 1_500_000, 5, 3, 2, 8, 24, 1]),
    (Tier::Usd250, [30, 3_000_000, 10, 6, 3, 15, 50, 2]),
    (Tier::Usd500, [50, 5_000_000, 16, 10, 4, 25, 90, 4]),
    (Tier::Usd1000, [75, 7_500_000, 24, 16, 6, 40, 160, 8]),
    (Tier::Usd2000, [100, 10_000_000, 32, 24, 8, 60, 240, 16]),
];

#[test]
fn tiers_single_seat_entitlements_match_the_approved_table() {
    assert_eq!(Tier::ALL.len(), APPROVED_SINGLE_SEAT.len());
    for (tier, row) in APPROVED_SINGLE_SEAT {
        assert_eq!(entitlement(tier, 1), Quantities(row), "{tier}");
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
    // Columns: large machines, named snapshots, extra large machines, event notifications,
    // usage export, network controls, scoped credentials, priority support.
    let approved: [(Tier, [bool; 8]); 6] = [
        (Tier::Usd20, [false; 8]),
        (
            Tier::Usd100,
            [true, true, false, false, false, false, false, false],
        ),
        (
            Tier::Usd250,
            [true, true, true, true, true, false, false, false],
        ),
        (
            Tier::Usd500,
            [true, true, true, true, true, true, true, false],
        ),
        (Tier::Usd1000, [true; 8]),
        (Tier::Usd2000, [true; 8]),
    ];
    for (tier, row) in approved {
        for (feature, unlocked) in Feature::ALL.into_iter().zip(row) {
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
