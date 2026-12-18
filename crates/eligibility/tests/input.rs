use gannet_eligibility::money::{Overflow, Usd};

#[test]
fn t16_usd_beyond_the_i64_cap_is_rejected() {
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
fn t16_usd_displays_twelve_decimal_places() {
    assert_eq!(
        Usd::from_cents(4_106).unwrap().to_string(),
        "$41.060000000000"
    );
    assert_eq!(Usd::from_pico(1).unwrap().to_string(), "$0.000000000001");
}
