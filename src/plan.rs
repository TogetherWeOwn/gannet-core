use std::borrow::Cow;
use std::fmt;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::catalog::{MachineSize, PRICE_VERSION};
use crate::int::{MAX_SAFE, SafeUint, UnsafeInteger};
use crate::money::{Amount, Overflow};

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum TierId {
    Usd20,
    Usd100,
    Usd250,
    Usd500,
    Usd1000,
    Usd2000,
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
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

/// Machine starts allowed in each rolling window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Starts {
    pub per_minute: SafeUint,
    pub per_hour: SafeUint,
    pub per_day: SafeUint,
}

/// Rate and concurrency limits. `computers` counts running machines.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Limits {
    pub calls_per_minute: SafeUint,
    pub tokens_per_minute: SafeUint,
    pub streams: SafeUint,
    pub computers: SafeUint,
    pub saved_slots: SafeUint,
    pub starts: Starts,
}

/// The most one seat can reach with paid bursts and a funded wallet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Ceilings {
    pub calls_per_minute: SafeUint,
    pub tokens_per_minute: SafeUint,
    pub starts: Starts,
}

/// One seat of a tier. `features` and `machine_sizes` list everything the tier includes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Plan {
    pub id: TierId,
    pub seat_price: Amount,
    pub monthly_credit: Amount,
    pub limits: Limits,
    pub ceilings: Ceilings,
    pub features: Vec<Feature>,
    pub machine_sizes: Vec<MachineSize>,
}

/// AI bursts above the plan rate. The ratio is the higher rolling 60-second share of the
/// call or token limit, including the new request. A band covers ratios above the previous
/// band's `ratio_up_to` and at most its own, and charges the AI price times `price_multiplier`.
/// Higher ratios wait.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Burst {
    pub enabled_by_default: bool,
    pub bands: Vec<BurstBand>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BurstBand {
    pub ratio_up_to: Factor,
    pub price_multiplier: Factor,
}

/// A multiplier with exactly two decimals, such as `"1.25"`. A string, never a JSON number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Factor(u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum QuoteContract {
    #[serde(rename = "gannet.quote.v1")]
    V1,
}

/// `seats` seats of one tier. Price, credit and saved slots are per seat. Below $2,000 every
/// other limit is floor(single seat * (1 + 0.20 * (seats - 1))), capped at the next tier's
/// single seat. On $2,000 every limit is per seat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Quote {
    pub contract: QuoteContract,
    pub price_version: String,
    pub tier: TierId,
    pub seats: Seats,
    pub price: Amount,
    pub monthly_credit: Amount,
    pub limits: Limits,
}

/// A seat count in 1..=2^53 - 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct Seats(SafeUint);

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("seats must be between 1 and 2^53 - 1")]
pub struct InvalidSeats;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the quote exceeds the largest amount or integer the contract carries")]
pub struct QuoteOutOfRange;

impl From<Overflow> for QuoteOutOfRange {
    fn from(_: Overflow) -> QuoteOutOfRange {
        QuoteOutOfRange
    }
}

impl From<UnsafeInteger> for QuoteOutOfRange {
    fn from(_: UnsafeInteger) -> QuoteOutOfRange {
        QuoteOutOfRange
    }
}

struct Terms {
    seat_price: Amount,
    monthly_credit: Amount,
    limits: Limits,
    ceilings: Ceilings,
}

const fn n(value: u64) -> SafeUint {
    match SafeUint::new(value) {
        Ok(n) => n,
        Err(_) => panic!("plan values fit a JavaScript number"),
    }
}

const fn starts([per_minute, per_hour, per_day]: [u64; 3]) -> Starts {
    Starts {
        per_minute: n(per_minute),
        per_hour: n(per_hour),
        per_day: n(per_day),
    }
}

/// [calls/min, tokens/min, streams, computers, saved slots], starts, AI ceilings, start ceilings.
const fn terms(
    dollars: u64,
    credit: u64,
    [calls, tokens, streams, computers, slots]: [u64; 5],
    start: [u64; 3],
    [max_calls, max_tokens]: [u64; 2],
    max_start: [u64; 3],
) -> Terms {
    Terms {
        seat_price: Amount::from_micros(dollars * 1_000_000),
        monthly_credit: Amount::from_micros(credit * 1_000_000),
        limits: Limits {
            calls_per_minute: n(calls),
            tokens_per_minute: n(tokens),
            streams: n(streams),
            computers: n(computers),
            saved_slots: n(slots),
            starts: starts(start),
        },
        ceilings: Ceilings {
            calls_per_minute: n(max_calls),
            tokens_per_minute: n(max_tokens),
            starts: starts(max_start),
        },
    }
}

#[rustfmt::skip]
const TERMS: [Terms; 6] = [
    terms(20, 20, [5, 500_000, 2, 1, 0], [1, 3, 8], [15, 1_500_000], [3, 18, 48]),
    terms(100, 105, [15, 1_500_000, 5, 3, 1], [2, 8, 24], [45, 4_500_000], [6, 48, 144]),
    terms(250, 268, [30, 3_000_000, 10, 6, 2], [3, 15, 50], [90, 9_000_000], [9, 90, 300]),
    terms(500, 545, [50, 5_000_000, 16, 10, 4], [4, 25, 90], [150, 15_000_000], [12, 150, 540]),
    terms(1000, 1110, [75, 7_500_000, 24, 16, 8], [6, 40, 160], [225, 22_500_000], [18, 240, 960]),
    terms(2000, 2250, [100, 10_000_000, 32, 24, 16], [8, 60, 240], [300, 30_000_000], [24, 360, 1_440]),
];

impl TierId {
    pub const ALL: [TierId; 6] = [
        TierId::Usd20,
        TierId::Usd100,
        TierId::Usd250,
        TierId::Usd500,
        TierId::Usd1000,
        TierId::Usd2000,
    ];

    fn terms(self) -> &'static Terms {
        &TERMS[self as usize]
    }

    fn next(self) -> Option<TierId> {
        TierId::ALL.get(self as usize + 1).copied()
    }

    pub fn seat_price(self) -> Amount {
        self.terms().seat_price
    }

    pub fn monthly_credit(self) -> Amount {
        self.terms().monthly_credit
    }

    pub fn single_seat(self) -> Limits {
        self.terms().limits
    }

    pub fn plan(self) -> Plan {
        let terms = self.terms();
        Plan {
            id: self,
            seat_price: terms.seat_price,
            monthly_credit: terms.monthly_credit,
            limits: terms.limits,
            ceilings: terms.ceilings,
            features: Feature::ALL
                .into_iter()
                .filter(|f| f.min_tier() <= self)
                .collect(),
            machine_sizes: [
                MachineSize::Small,
                MachineSize::Default,
                MachineSize::Large,
                MachineSize::ExtraLarge,
            ]
            .into_iter()
            .filter(|size| machine_min_tier(*size) <= self)
            .collect(),
        }
    }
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

    pub fn min_tier(self) -> TierId {
        match self {
            Feature::LargeMachines | Feature::NamedSnapshots => TierId::Usd100,
            Feature::ExtraLargeMachines | Feature::EventNotifications | Feature::UsageExport => {
                TierId::Usd250
            }
            Feature::NetworkControls | Feature::ScopedCredentials => TierId::Usd500,
            Feature::PrioritySupport => TierId::Usd1000,
        }
    }
}

fn machine_min_tier(size: MachineSize) -> TierId {
    match size {
        MachineSize::Small | MachineSize::Default => TierId::Usd20,
        MachineSize::Large => TierId::Usd100,
        MachineSize::ExtraLarge => TierId::Usd250,
    }
}

pub fn burst() -> Burst {
    let band = |ratio_up_to, price_multiplier| BurstBand {
        ratio_up_to: Factor(ratio_up_to),
        price_multiplier: Factor(price_multiplier),
    };
    Burst {
        enabled_by_default: false,
        bands: vec![
            band(100, 100),
            band(150, 110),
            band(200, 125),
            band(300, 150),
        ],
    }
}

pub fn quote(tier: TierId, seats: Seats) -> Result<Quote, QuoteOutOfRange> {
    let count = u128::from(seats.get());
    let fit = |value: u128| -> Result<SafeUint, QuoteOutOfRange> {
        Ok(SafeUint::new(
            u64::try_from(value).map_err(|_| UnsafeInteger)?,
        )?)
    };
    let per_seat = |single: SafeUint| fit(u128::from(single.get()) * count);
    let next = tier.next().map(TierId::single_seat);
    let shared = |single: SafeUint, cap: fn(&Limits) -> SafeUint| match &next {
        Some(next) => fit((u128::from(single.get()) * (count + 4) / 5).min(cap(next).get().into())),
        None => per_seat(single),
    };
    let one = tier.single_seat();
    Ok(Quote {
        contract: QuoteContract::V1,
        price_version: PRICE_VERSION.into(),
        tier,
        seats,
        price: tier.seat_price().checked_mul(seats.get())?,
        monthly_credit: tier.monthly_credit().checked_mul(seats.get())?,
        limits: Limits {
            calls_per_minute: shared(one.calls_per_minute, |l| l.calls_per_minute)?,
            tokens_per_minute: shared(one.tokens_per_minute, |l| l.tokens_per_minute)?,
            streams: shared(one.streams, |l| l.streams)?,
            computers: shared(one.computers, |l| l.computers)?,
            saved_slots: per_seat(one.saved_slots)?,
            starts: Starts {
                per_minute: shared(one.starts.per_minute, |l| l.starts.per_minute)?,
                per_hour: shared(one.starts.per_hour, |l| l.starts.per_hour)?,
                per_day: shared(one.starts.per_day, |l| l.starts.per_day)?,
            },
        },
    })
}

impl Seats {
    pub const fn new(seats: u64) -> Result<Seats, InvalidSeats> {
        match SafeUint::new(seats) {
            Ok(n) if seats > 0 => Ok(Seats(n)),
            _ => Err(InvalidSeats),
        }
    }

    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl<'de> Deserialize<'de> for Seats {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Seats, D::Error> {
        Seats::new(u64::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for Seats {
    fn schema_name() -> Cow<'static, str> {
        "Seats".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "integer",
            "format": "uint64",
            "minimum": 1,
            "maximum": MAX_SAFE
        })
    }
}

impl fmt::Display for Factor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{:02}", self.0 / 100, self.0 % 100)
    }
}

impl Serialize for Factor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Factor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Factor, D::Error> {
        let s = Cow::<str>::deserialize(deserializer)?;
        let invalid = || serde::de::Error::custom(format!("invalid factor {s:?}"));
        let (whole, hundredths) = s.split_once('.').ok_or_else(invalid)?;
        let digits = |p: &str, len: usize| {
            (1..=len).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit())
        };
        if !digits(whole, 6) || !digits(hundredths, 2) || hundredths.len() != 2 {
            return Err(invalid());
        }
        let parse = |p: &str| p.parse::<u32>().map_err(|_| invalid());
        Ok(Factor(parse(whole)? * 100 + parse(hundredths)?))
    }
}

impl JsonSchema for Factor {
    fn schema_name() -> Cow<'static, str> {
        "Factor".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "A multiplier with exactly two decimals. A string, never a JSON number.",
            "type": "string",
            "pattern": "^[0-9]{1,6}\\.[0-9]{2}$"
        })
    }
}
