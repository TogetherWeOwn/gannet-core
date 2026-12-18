//! Seat pooling, the rolling 60-second window and burst bands. Pure: no storage, no clock.

use gannet_core::catalog::{Catalog, Item, Line, PriceError, Tier, Usage};
use gannet_core::money::{Amount, Overflow};
use serde::{Deserialize, Serialize};

pub const WINDOW_MS: i64 = 60_000;

/// A start at `at` still counts at `now` while `now - at < WINDOW_MS`.
pub fn in_window(at: i64, now: i64) -> bool {
    now - at < WINDOW_MS
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Band {
    #[serde(rename = "1.00")]
    Base,
    #[serde(rename = "1.10")]
    X110,
    #[serde(rename = "1.25")]
    X125,
    #[serde(rename = "1.50")]
    X150,
}

impl Band {
    pub const fn ratio(self) -> (u128, u128) {
        match self {
            Band::Base => (1, 1),
            Band::X110 => (11, 10),
            Band::X125 => (5, 4),
            Band::X150 => (3, 2),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Band::Base => "1.00",
            Band::X110 => "1.10",
            Band::X125 => "1.25",
            Band::X150 => "1.50",
        }
    }

    pub fn parse(s: &str) -> Option<Band> {
        [Band::Base, Band::X110, Band::X125, Band::X150]
            .into_iter()
            .find(|b| b.as_str() == s)
    }

    /// The band multiplies the unit price. Every catalog price is a whole number of
    /// microdollars, so each banded unit price is exact; anything else is refused.
    pub fn unit_price(self, unit: Amount) -> Result<Amount, PriceError> {
        let (num, den) = self.ratio();
        let scaled = u128::from(unit.pico()) * num;
        if scaled % den != 0 {
            return Err(PriceError::Overflow(Overflow));
        }
        let pico = u64::try_from(scaled / den).map_err(|_| PriceError::Overflow(Overflow))?;
        Ok(Amount::from_pico(pico)?)
    }
}

/// Per-minute limits for the whole account after seat pooling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    pub calls_per_minute: u64,
    pub tokens_per_minute: u64,
    pub streams: u64,
}

/// Workbook "Seats": below the top tier every billed seat past the first adds 20% of the
/// base, rounded down and capped at the next tier. At the top tier every seat adds the
/// full limit.
pub fn limits(tiers: &[Tier], seat_price: Amount, billed_seats: u64) -> Option<Limits> {
    let i = tiers.iter().position(|t| t.seat_price == seat_price)?;
    if billed_seats == 0 {
        return None;
    }
    let next = tiers.get(i + 1);
    let pool = |base: u64, next: Option<u64>| match next {
        None => base.checked_mul(billed_seats),
        Some(cap) => Some(cap.min(base.checked_mul(billed_seats.checked_add(4)?)? / 5)),
    };
    let t = &tiers[i];
    Some(Limits {
        calls_per_minute: pool(
            t.calls_per_minute.get(),
            next.map(|n| n.calls_per_minute.get()),
        )?,
        tokens_per_minute: pool(
            t.tokens_per_minute.get(),
            next.map(|n| n.tokens_per_minute.get()),
        )?,
        streams: pool(t.streams.get(), next.map(|n| n.streams.get()))?,
    })
}

/// `calls` and `tokens` include the new request. `None` means wait: past 3x.
pub fn band(limits: &Limits, calls: u64, tokens: u64) -> Option<Band> {
    let one = |used: u64, limit: u64| {
        let (u, l) = (u128::from(used), u128::from(limit));
        if u <= l {
            Some(Band::Base)
        } else if 2 * u <= 3 * l {
            Some(Band::X110)
        } else if u <= 2 * l {
            Some(Band::X125)
        } else if u <= 3 * l {
            Some(Band::X150)
        } else {
            None
        }
    };
    Some(one(calls, limits.calls_per_minute)?.max(one(tokens, limits.tokens_per_minute)?))
}

/// Lines at the banded unit price, each floored as in receipt v1, plus the base total
/// the same usage costs at catalog prices. The difference is the burst surcharge.
pub fn price(
    catalog: &Catalog,
    item: &Item,
    usage: &Usage,
    band: Band,
) -> Result<(Vec<Line>, Amount), PriceError> {
    let base = catalog.price(item, usage)?;
    let base_total = total(&base)?;
    if band == Band::Base {
        return Ok((base, base_total));
    }
    let lines = base
        .into_iter()
        .map(|l| {
            Line::price(
                l.meter,
                l.quantity.get(),
                band.unit_price(l.unit_price)?,
                l.per,
            )
        })
        .collect::<Result<Vec<_>, PriceError>>()?;
    Ok((lines, base_total))
}

pub fn total(lines: &[Line]) -> Result<Amount, Overflow> {
    lines
        .iter()
        .try_fold(Amount::ZERO, |sum, l| sum.checked_add(l.amount))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiers() -> &'static [Tier] {
        &Catalog::current().tiers
    }

    fn usd(s: &str) -> Amount {
        Amount::parse(s).unwrap()
    }

    /// The workbook formula, written out independently: Seats!G4 and Seats!G9.
    fn workbook(base: u64, next: Option<u64>, billed: u64) -> u64 {
        match next {
            Some(next) => next.min(((base as f64) * ((billed + 4) as f64) / 5.0).floor() as u64),
            None => base * billed,
        }
    }

    #[test]
    fn every_tier_and_seat_count_matches_the_workbook() {
        let t = tiers();
        for (i, tier) in t.iter().enumerate() {
            for billed in 1..=12 {
                let next = t.get(i + 1);
                let got = limits(t, tier.seat_price, billed).unwrap();
                assert_eq!(
                    got,
                    Limits {
                        calls_per_minute: workbook(
                            tier.calls_per_minute.get(),
                            next.map(|n| n.calls_per_minute.get()),
                            billed
                        ),
                        tokens_per_minute: workbook(
                            tier.tokens_per_minute.get(),
                            next.map(|n| n.tokens_per_minute.get()),
                            billed
                        ),
                        streams: workbook(
                            tier.streams.get(),
                            next.map(|n| n.streams.get()),
                            billed
                        ),
                    },
                    "tier {} seats {billed}",
                    tier.seat_price
                );
            }
        }
    }

    #[test]
    fn roadmap_examples() {
        let five_twenty = limits(tiers(), usd("20.000000000000"), 5).unwrap();
        assert_eq!((five_twenty.calls_per_minute, five_twenty.streams), (9, 3));
        assert_eq!(five_twenty.tokens_per_minute, 900_000);
        let hundred = limits(tiers(), usd("100.000000000000"), 1).unwrap();
        assert_eq!((hundred.calls_per_minute, hundred.streams), (15, 5));
        let top = limits(tiers(), usd("2000.000000000000"), 3).unwrap();
        assert_eq!(
            top,
            Limits {
                calls_per_minute: 300,
                tokens_per_minute: 30_000_000,
                streams: 96
            }
        );
        assert_eq!(limits(tiers(), usd("30.000000000000"), 1), None);
        assert_eq!(limits(tiers(), usd("20.000000000000"), 0), None);
    }

    #[test]
    fn twenty_dollar_calls_follow_t7() {
        let l = limits(tiers(), usd("20.000000000000"), 1).unwrap();
        let bands: Vec<_> = (1..=16).map(|call| band(&l, call, call * 100)).collect();
        use Band::*;
        let expected = [
            Some(Base),
            Some(Base),
            Some(Base),
            Some(Base),
            Some(Base),
            Some(X110),
            Some(X110),
            Some(X125),
            Some(X125),
            Some(X125),
            Some(X150),
            Some(X150),
            Some(X150),
            Some(X150),
            Some(X150),
            None,
        ];
        assert_eq!(bands, expected);
    }

    #[test]
    fn the_higher_dimension_sets_the_band_once() {
        let l = limits(tiers(), usd("20.000000000000"), 1).unwrap();
        assert_eq!(band(&l, 1, 500_000), Some(Band::Base));
        assert_eq!(band(&l, 1, 500_001), Some(Band::X110));
        assert_eq!(band(&l, 1, 1_000_001), Some(Band::X150));
        assert_eq!(band(&l, 1, 1_500_001), None);
        assert_eq!(band(&l, 7, 1_000_000), Some(Band::X125));
        assert_eq!(band(&l, 8, 750_001), Some(Band::X125));
        assert_eq!(band(&l, 6, 1_000_001), Some(Band::X150));
    }

    #[test]
    fn the_window_ends_exactly_at_sixty_seconds() {
        assert!(in_window(1_000, 60_999));
        assert!(!in_window(1_000, 61_000));
        assert!(!in_window(1_000, 61_001));
    }

    #[test]
    fn every_catalog_price_scales_exactly_in_every_band() {
        let c = Catalog::current();
        for m in &c.models {
            for unit in [m.input, m.output, m.cached] {
                for b in [Band::X110, Band::X125, Band::X150] {
                    let (n, d) = b.ratio();
                    let scaled = b.unit_price(unit).unwrap();
                    assert_eq!(
                        u128::from(scaled.pico()) * d,
                        u128::from(unit.pico()) * n,
                        "{} {unit}",
                        m.id
                    );
                }
            }
        }
        assert!(
            Band::X110
                .unit_price(Amount::from_pico(1).unwrap())
                .is_err()
        );
    }

    #[test]
    fn surcharge_is_the_difference_of_floored_lines() {
        let c = Catalog::current();
        let item = Item::Model {
            model: "deepseek-v4.1-flash-1214".into(),
        };
        let usage = Usage::Tokens {
            input: 4_000,
            output: 1_000,
            cached: 0,
        };
        let (base, base_total) = price(c, &item, &usage, Band::Base).unwrap();
        assert_eq!(total(&base).unwrap(), usd("0.000760000000"));
        assert_eq!(base_total, usd("0.000760000000"));
        for (b, expected) in [
            (Band::X110, "0.000836000000"),
            (Band::X125, "0.000950000000"),
            (Band::X150, "0.001140000000"),
        ] {
            let (lines, base_total) = price(c, &item, &usage, b).unwrap();
            assert_eq!(base_total, usd("0.000760000000"));
            assert_eq!(total(&lines).unwrap(), usd(expected), "{b:?}");
        }
    }
}
