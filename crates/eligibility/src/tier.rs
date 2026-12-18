use std::fmt;
use std::num::NonZeroU32;

use crate::money::{Overflow, Usd};
use crate::quantity::{Quantities, Resource};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tier {
    Usd20,
    Usd100,
    Usd250,
    Usd500,
    Usd1000,
    Usd2000,
}

struct Terms {
    price: Usd,
    credit: Usd,
    base: Quantities,
}

const fn terms(price: u64, credit: u64, base: [u64; 8]) -> Terms {
    Terms {
        price: Usd::from_dollars(price),
        credit: Usd::from_dollars(credit),
        base: Quantities(base),
    }
}

/// Approved pricing pages 1 to 3 and the Seats sheet, one row per `Tier`.
/// Columns follow `Resource::ALL`.
const TERMS: [Terms; 6] = [
    terms(20, 20, [5, 500_000, 2, 1, 1, 3, 8, 0]),
    terms(100, 105, [15, 1_500_000, 5, 3, 2, 8, 24, 1]),
    terms(250, 268, [30, 3_000_000, 10, 6, 3, 15, 50, 2]),
    terms(500, 545, [50, 5_000_000, 16, 10, 4, 25, 90, 4]),
    terms(1000, 1110, [75, 7_500_000, 24, 16, 6, 40, 160, 8]),
    terms(2000, 2250, [100, 10_000_000, 32, 24, 8, 60, 240, 16]),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Phase {
    Initial,
    Expansion,
}

impl Tier {
    pub const ALL: [Tier; 6] = [
        Tier::Usd20,
        Tier::Usd100,
        Tier::Usd250,
        Tier::Usd500,
        Tier::Usd1000,
        Tier::Usd2000,
    ];

    fn terms(self) -> &'static Terms {
        &TERMS[self as usize]
    }

    fn above(self) -> Option<Tier> {
        Tier::ALL.get(self as usize + 1).copied()
    }

    pub fn seat_price(self) -> Usd {
        self.terms().price
    }

    pub fn seat_credit(self) -> Usd {
        self.terms().credit
    }

    pub fn single_seat(self) -> Quantities {
        self.terms().base
    }

    pub fn phase(self) -> Phase {
        match self {
            Tier::Usd20 | Tier::Usd100 => Phase::Initial,
            Tier::Usd250 | Tier::Usd500 | Tier::Usd1000 | Tier::Usd2000 => Phase::Expansion,
        }
    }

    pub fn includes(self, feature: Feature) -> bool {
        self >= feature.min_tier()
    }

    /// Every feature unlocked at or below this tier.
    pub fn features(self) -> Vec<Feature> {
        Feature::ALL
            .into_iter()
            .filter(|f| self.includes(*f))
            .collect()
    }

    pub fn name(self) -> &'static str {
        match self {
            Tier::Usd20 => "usd20",
            Tier::Usd100 => "usd100",
            Tier::Usd250 => "usd250",
            Tier::Usd500 => "usd500",
            Tier::Usd1000 => "usd1000",
            Tier::Usd2000 => "usd2000",
        }
    }
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidQuantity;

impl fmt::Display for InvalidQuantity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("quantity must be at least one")
    }
}

impl std::error::Error for InvalidQuantity {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Seats(NonZeroU32);

impl Seats {
    pub fn new(seats: u32) -> Result<Seats, InvalidQuantity> {
        NonZeroU32::new(seats).map(Seats).ok_or(InvalidQuantity)
    }

    pub fn get(self) -> u32 {
        self.0.get()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Contract {
    pub tier: Tier,
    pub seats: Seats,
}

impl Contract {
    /// Below $2,000 seats pool at `(seats + 4) / 5` per resource, capped at the next
    /// tier's single seat. Saved slots and $2,000 seats scale linearly.
    pub fn entitlement(&self) -> Result<Quantities, Overflow> {
        let seats = u64::from(self.seats.get());
        let base = self.tier.single_seat();
        let mut out = Quantities::ZERO;
        for r in Resource::ALL {
            out[r] = match self.tier.above() {
                Some(next) if r != Resource::SavedSlots => {
                    let pooled = base[r].checked_mul(seats + 4).ok_or(Overflow)? / 5;
                    pooled.min(next.single_seat()[r])
                }
                _ => base[r].checked_mul(seats).ok_or(Overflow)?,
            };
        }
        Ok(out)
    }

    pub fn price(&self) -> Result<Usd, Overflow> {
        self.tier
            .seat_price()
            .checked_mul(u64::from(self.seats.get()))
            .ok_or(Overflow)
    }

    pub fn credit(&self) -> Result<Usd, Overflow> {
        self.tier
            .seat_credit()
            .checked_mul(u64::from(self.seats.get()))
            .ok_or(Overflow)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Feature {
    LargeMachines,
    NamedSnapshots,
    ExtraLargeMachines,
    EventNotifications,
    UsageExport,
    NetworkControls,
    ScopedCredentials,
    PrioritySupport,
}

impl Feature {
    pub const ALL: [Feature; 8] = [
        Feature::LargeMachines,
        Feature::NamedSnapshots,
        Feature::ExtraLargeMachines,
        Feature::EventNotifications,
        Feature::UsageExport,
        Feature::NetworkControls,
        Feature::ScopedCredentials,
        Feature::PrioritySupport,
    ];

    /// The lowest tier that unlocks this feature. An action needing it is denied below.
    pub fn min_tier(self) -> Tier {
        match self {
            Feature::LargeMachines | Feature::NamedSnapshots => Tier::Usd100,
            Feature::ExtraLargeMachines | Feature::EventNotifications | Feature::UsageExport => {
                Tier::Usd250
            }
            Feature::NetworkControls | Feature::ScopedCredentials => Tier::Usd500,
            Feature::PrioritySupport => Tier::Usd1000,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Feature::LargeMachines => "large_machines",
            Feature::NamedSnapshots => "named_snapshots",
            Feature::ExtraLargeMachines => "extra_large_machines",
            Feature::EventNotifications => "event_notifications",
            Feature::UsageExport => "usage_export",
            Feature::NetworkControls => "network_controls",
            Feature::ScopedCredentials => "scoped_credentials",
            Feature::PrioritySupport => "priority_support",
        }
    }
}
