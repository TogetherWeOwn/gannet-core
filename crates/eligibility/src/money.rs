use std::fmt;

const PICO_PER_CENT: u64 = 10_000_000_000;
const PICO_PER_USD: u64 = 1_000_000_000_000;

/// Picodollars (1e-12 USD), never above `i64::MAX`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Usd(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Overflow;

impl fmt::Display for Overflow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("arithmetic overflow")
    }
}

impl std::error::Error for Overflow {}

impl Usd {
    pub const ZERO: Usd = Usd(0);
    pub const MAX: Usd = Usd(i64::MAX as u64);

    pub fn from_pico(pico: u64) -> Result<Usd, Overflow> {
        if pico > Self::MAX.0 {
            return Err(Overflow);
        }
        Ok(Usd(pico))
    }

    pub fn from_cents(cents: u64) -> Result<Usd, Overflow> {
        Usd::from_pico(cents.checked_mul(PICO_PER_CENT).ok_or(Overflow)?)
    }

    pub(crate) const fn from_dollars(dollars: u64) -> Usd {
        Usd(dollars * PICO_PER_USD)
    }

    pub const fn pico(self) -> u64 {
        self.0
    }

    pub fn checked_add(self, other: Usd) -> Option<Usd> {
        Usd::from_pico(self.0.checked_add(other.0)?).ok()
    }

    pub fn checked_sub(self, other: Usd) -> Option<Usd> {
        Some(Usd(self.0.checked_sub(other.0)?))
    }

    pub fn checked_mul(self, factor: u64) -> Option<Usd> {
        Usd::from_pico(self.0.checked_mul(factor)?).ok()
    }

    /// `ceil(self * bp / 10_000)`.
    pub(crate) fn scale_bp_ceil(self, bp: u64) -> Result<Usd, Overflow> {
        let scaled = (u128::from(self.0) * u128::from(bp)).div_ceil(u128::from(crate::BP));
        Usd::from_pico(u64::try_from(scaled).map_err(|_| Overflow)?)
    }
}

impl fmt::Display for Usd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "${}.{:012}",
            self.0 / PICO_PER_USD,
            self.0 % PICO_PER_USD
        )
    }
}
