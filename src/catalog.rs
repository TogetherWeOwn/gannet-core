use std::sync::LazyLock;

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

use crate::int::{SafeUint, UnsafeInteger};
use crate::money::{Amount, Overflow};
use crate::plan::{Burst, Plan, TierId, burst};

pub const PRICE_VERSION: &str = "2026-12-18";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum CatalogContract {
    #[serde(rename = "gannet.catalog.v1")]
    V1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum Currency {
    #[serde(rename = "USD")]
    Usd,
}

/// Every receipt line is floored to whole picodollars (1e-12 USD) on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Rounding {
    FloorPerLine,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Catalog {
    pub contract: CatalogContract,
    pub price_version: String,
    pub currency: Currency,
    pub amount_decimals: u8,
    pub rounding: Rounding,
    pub models: Vec<ModelPrice>,
    pub machines: Vec<MachinePrice>,
    pub tiers: Vec<Tier>,
    /// Since 1.1.0. One entry per tier, with its id, starts, ceilings, features and machine sizes.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Vec<Plan>")]
    pub plans: Option<Vec<Plan>>,
    /// Since 1.1.0.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Burst")]
    pub burst: Option<Burst>,
}

/// A member 1.0.0 lacks: absent is `None`, and present must hold a value. The schema has no `null`
/// for it, so neither does Rust.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// Unit prices are USD per million tokens.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModelPrice {
    pub id: String,
    pub name: String,
    pub input: Amount,
    pub output: Amount,
    pub cached: Amount,
    pub status: ModelStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelStatus {
    Pilot,
    PilotAfterVersionCheck,
    Conditional,
    FindCheaperSupply,
    OnlyForSuitableWorkloads,
    HoldGeneralOffer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MachineSize {
    Small,
    Default,
    Large,
    ExtraLarge,
}

/// The unit price is USD per hour.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MachinePrice {
    pub size: MachineSize,
    pub hourly: Amount,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Tier {
    pub seat_price: Amount,
    pub monthly_credit: Amount,
    pub calls_per_minute: SafeUint,
    pub tokens_per_minute: SafeUint,
    pub streams: SafeUint,
    pub computers: SafeUint,
    pub saved_slots: SafeUint,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Item {
    Model { model: String },
    Machine { size: MachineSize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Usage {
    Tokens {
        input: u64,
        output: u64,
        cached: u64,
    },
    MachineSeconds(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Meter {
    InputTokens,
    OutputTokens,
    CachedTokens,
    MachineSeconds,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Per {
    MillionTokens,
    Hour,
}

impl Per {
    pub const fn quantity(self) -> u128 {
        match self {
            Per::MillionTokens => 1_000_000,
            Per::Hour => 3_600,
        }
    }
}

/// amount = floor(quantity * unit_price / per), in picodollars.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Line {
    pub meter: Meter,
    pub quantity: SafeUint,
    pub unit_price: Amount,
    pub per: Per,
    pub amount: Amount,
}

impl Line {
    pub fn price(
        meter: Meter,
        quantity: u64,
        unit_price: Amount,
        per: Per,
    ) -> Result<Line, PriceError> {
        let quantity = SafeUint::new(quantity)?;
        let pico = u128::from(quantity.get())
            .checked_mul(u128::from(unit_price.pico()))
            .ok_or(Overflow)?
            / per.quantity();
        let amount = Amount::from_pico(u64::try_from(pico).map_err(|_| Overflow)?)?;
        Ok(Line {
            meter,
            quantity,
            unit_price,
            per,
            amount,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PriceError {
    #[error("unknown item")]
    UnknownItem,
    #[error("usage does not match the item kind")]
    UsageMismatch,
    #[error(transparent)]
    UnsafeInteger(#[from] UnsafeInteger),
    #[error(transparent)]
    Overflow(#[from] Overflow),
}

impl Catalog {
    pub fn current() -> &'static Catalog {
        &CATALOG
    }

    pub fn for_version(price_version: &str) -> Option<&'static Catalog> {
        (price_version == CATALOG.price_version).then_some(&*CATALOG)
    }

    pub fn has_item(&self, item: &Item) -> bool {
        match item {
            Item::Model { model } => self.models.iter().any(|m| &m.id == model),
            Item::Machine { size } => self.machines.iter().any(|m| m.size == *size),
        }
    }

    pub fn price(&self, item: &Item, usage: &Usage) -> Result<Vec<Line>, PriceError> {
        let lines = match (item, *usage) {
            (
                Item::Model { model },
                Usage::Tokens {
                    input,
                    output,
                    cached,
                },
            ) => {
                let m = self
                    .models
                    .iter()
                    .find(|m| &m.id == model)
                    .ok_or(PriceError::UnknownItem)?;
                [
                    (Meter::InputTokens, input, m.input),
                    (Meter::OutputTokens, output, m.output),
                    (Meter::CachedTokens, cached, m.cached),
                ]
                .into_iter()
                .filter(|(_, quantity, _)| *quantity > 0)
                .map(|(meter, quantity, unit)| {
                    Line::price(meter, quantity, unit, Per::MillionTokens)
                })
                .collect::<Result<_, _>>()?
            }
            (Item::Machine { size }, Usage::MachineSeconds(seconds)) => {
                let m = self
                    .machines
                    .iter()
                    .find(|m| m.size == *size)
                    .ok_or(PriceError::UnknownItem)?;
                if seconds == 0 {
                    Vec::new()
                } else {
                    vec![Line::price(
                        Meter::MachineSeconds,
                        seconds,
                        m.hourly,
                        Per::Hour,
                    )?]
                }
            }
            _ => return Err(PriceError::UsageMismatch),
        };
        Ok(lines)
    }
}

const fn usd(micros: u64) -> Amount {
    Amount::from_micros(micros)
}

fn model(
    id: &str,
    name: &str,
    input: u64,
    output: u64,
    cached: u64,
    status: ModelStatus,
) -> ModelPrice {
    ModelPrice {
        id: id.into(),
        name: name.into(),
        input: usd(input),
        output: usd(output),
        cached: usd(cached),
        status,
    }
}

static CATALOG: LazyLock<Catalog> = LazyLock::new(|| {
    use ModelStatus::*;
    Catalog {
        contract: CatalogContract::V1,
        price_version: PRICE_VERSION.into(),
        currency: Currency::Usd,
        amount_decimals: 12,
        rounding: Rounding::FloorPerLine,
        models: vec![
            model(
                "deepseek-v4.1-flash-1214",
                "DeepSeek V4.1 Flash 1214",
                95_000,
                380_000,
                4_800,
                Pilot,
            ),
            model(
                "deepseek-flash-1017",
                "DeepSeek Flash 1017",
                95_000,
                380_000,
                4_800,
                PilotAfterVersionCheck,
            ),
            model(
                "qwen3.8-27b",
                "Qwen3.8 27B",
                63_000,
                1_970_000,
                16_000,
                Pilot,
            ),
            model(
                "glm-5.3-flash-fenrirone",
                "GLM 5.3 Flash · FenrirOne",
                115_000,
                380_000,
                21_000,
                Conditional,
            ),
            model(
                "glm-5.3-flash-openscale",
                "GLM 5.3 Flash · OpenScale",
                190_000,
                630_000,
                38_000,
                FindCheaperSupply,
            ),
            model(
                "kimi-k3.1-pro",
                "Kimi K3.1 Pro",
                480_000,
                14_200_000,
                315_000,
                OnlyForSuitableWorkloads,
            ),
            model(
                "amazon-ergo-1.0",
                "Amazon Ergo 1.0",
                1_260_000,
                2_370_000,
                32_000,
                HoldGeneralOffer,
            ),
            model(
                "minimax-m4",
                "MiniMax M4",
                1_200_000,
                4_640_000,
                75_000,
                FindCheaperSupply,
            ),
            model(
                "muse-ember-1.1",
                "Muse Ember 1.1",
                111_000,
                551_000,
                3_200,
                FindCheaperSupply,
            ),
        ],
        machines: vec![
            MachinePrice {
                size: MachineSize::Small,
                hourly: usd(50_000),
            },
            MachinePrice {
                size: MachineSize::Default,
                hourly: usd(100_000),
            },
            MachinePrice {
                size: MachineSize::Large,
                hourly: usd(200_000),
            },
            MachinePrice {
                size: MachineSize::ExtraLarge,
                hourly: usd(400_000),
            },
        ],
        tiers: TierId::ALL
            .into_iter()
            .map(|id| {
                let one = id.single_seat();
                Tier {
                    seat_price: id.seat_price(),
                    monthly_credit: id.monthly_credit(),
                    calls_per_minute: one.calls_per_minute,
                    tokens_per_minute: one.tokens_per_minute,
                    streams: one.streams,
                    computers: one.computers,
                    saved_slots: one.saved_slots,
                }
            })
            .collect(),
        plans: Some(TierId::ALL.map(TierId::plan).into()),
        burst: Some(burst()),
    }
});

#[cfg(test)]
mod tests {
    use super::*;

    fn total(item: Item, usage: Usage) -> String {
        let lines = Catalog::current().price(&item, &usage).unwrap();
        let pico: u64 = lines.iter().map(|l| l.amount.pico()).sum();
        Amount::from_pico(pico).unwrap().to_string()
    }

    #[test]
    fn prices_match_hand_derived_values() {
        let deepseek = || Item::Model {
            model: "deepseek-v4.1-flash-1214".into(),
        };
        let tokens = |input, output, cached| Usage::Tokens {
            input,
            output,
            cached,
        };
        assert_eq!(total(deepseek(), tokens(8, 26_310, 300)), "0.010000000000");
        assert_eq!(total(deepseek(), tokens(4_000, 1_000, 0)), "0.000760000000");
        let machine = || Item::Machine {
            size: MachineSize::Default,
        };
        assert_eq!(total(machine(), Usage::MachineSeconds(1)), "0.000027777777");
        assert_eq!(
            total(machine(), Usage::MachineSeconds(3_600)),
            "0.100000000000"
        );
        assert_eq!(
            Catalog::current().price(&machine(), &tokens(1, 0, 0)),
            Err(PriceError::UsageMismatch)
        );
        let unknown = Item::Model {
            model: "gpt".into(),
        };
        assert_eq!(
            Catalog::current().price(&unknown, &tokens(1, 0, 0)),
            Err(PriceError::UnknownItem)
        );
    }
}
