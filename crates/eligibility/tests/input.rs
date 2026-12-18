mod common;

use common::{ai, book, contract, held_reasons, sale, two_group_pools, two_route_world, world};
use gannet_eligibility::InvalidId;
use gannet_eligibility::book::{ContractId, Decision, SalesBook};
use gannet_eligibility::evidence::Basis;
use gannet_eligibility::money::{Overflow, Usd};
use gannet_eligibility::reason::Reason;
use gannet_eligibility::record::{DecisionId, SourceId};
use gannet_eligibility::supply::UpstreamId;
use gannet_eligibility::tier::Tier;

#[test]
fn input_usd_beyond_the_i64_cap_is_rejected() {
    assert_eq!(
        Usd::from_cents(922_337_203).unwrap().pico(),
        9_223_372_030_000_000_000
    );
    assert_eq!(Usd::from_cents(922_337_204), Err(Overflow));
    assert_eq!(Usd::from_cents(u64::MAX), Err(Overflow));
    assert_eq!(Usd::from_pico(i64::MAX as u64 + 1), Err(Overflow));
    assert_eq!(Usd::MAX.checked_add(Usd::from_pico(1).unwrap()), None);
    assert_eq!(Usd::ZERO.checked_sub(Usd::from_pico(1).unwrap()), None);
}

#[test]
fn input_usd_displays_twelve_decimal_places() {
    assert_eq!(
        Usd::from_cents(4_106).unwrap().to_string(),
        "$41.060000000000"
    );
    assert_eq!(Usd::from_pico(1).unwrap().to_string(), "$0.000000000001");
}

#[test]
fn input_u32_max_seats_of_usd2000_hold_on_overflow_without_panic() {
    let huge = sale("syn-buyer-1", Tier::Usd2000, u32::MAX);
    let snapshot = two_route_world(Basis::Synthetic);
    let mut book = SalesBook::default();
    let decision = book.preview(&huge, &snapshot, None);
    assert!(held_reasons(&decision).contains(&Reason::ArithmeticOverflow));
    assert_eq!(book.commit(&huge, &snapshot, None), decision);
    assert!(book.contracts().is_empty());
}

#[test]
fn input_a_sale_under_an_existing_id_must_increase_it() {
    let id = ContractId::parse("syn-contract-1").unwrap();
    let existing = book(vec![vec![(id.clone(), contract(Tier::Usd100, 2))]]);
    let snapshot = world(
        two_group_pools(ai(1_000, 100_000_000, 500), Basis::Synthetic),
        Basis::Synthetic,
    );
    let not_an_increase = [Reason::NotAnIncrease {
        contract: id.clone(),
    }];
    for (tier, seats) in [
        (Tier::Usd100, 1),
        (Tier::Usd100, 2),
        (Tier::Usd20, 10),
        (Tier::Usd250, 1),
    ] {
        let decision = existing.preview(&sale("syn-contract-1", tier, seats), &snapshot, None);
        assert_eq!(held_reasons(&decision), not_an_increase, "{tier} x {seats}");
    }
    for (tier, seats) in [(Tier::Usd100, 3), (Tier::Usd250, 2), (Tier::Usd2000, 2)] {
        let decision = existing.preview(&sale("syn-contract-1", tier, seats), &snapshot, None);
        assert!(
            matches!(decision, Decision::Qualified { .. }),
            "{tier} x {seats}: {decision}"
        );
    }
}

#[test]
fn input_ids_parse_only_in_canonical_form() {
    for id in [
        "syn-up-a",
        "syn-up-b",
        "a1",
        "syn-model-v3-1",
        "nonexistent-pool",
    ] {
        assert!(UpstreamId::parse(id).is_ok(), "{id:?}");
    }
    for text in [
        "",
        " ",
        "\u{200b}",
        "syn-up-a ",
        " syn-up-a",
        "SYN-UP-A",
        "Syn-up-a",
        "syn-up-a\u{200b}",
        "syn\u{00a0}up",
        "syn_up_a",
        "syn.up.a",
        "syn/up/a",
        "syn--up-a",
        "-syn-up-a",
        "syn-up-a-",
        "TBD",
        "tbd",
        "syn-up-tbd",
        "todo",
        "unknown",
        "pending",
        "na",
        "n-a",
        "n/a",
        "not verified",
        "not-verified",
    ] {
        assert_eq!(
            UpstreamId::parse(text),
            Err(InvalidId {
                text: text.to_owned()
            }),
            "{text:?}"
        );
        assert!(DecisionId::parse(text).is_err(), "{text:?}");
        assert!(SourceId::parse(text).is_err(), "{text:?}");
    }
}
