use std::borrow::Cow;
use std::fmt;
use std::ops::AddAssign;
use std::str::FromStr;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

const PICO_PER_USD: u64 = 1_000_000_000_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Amount(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("amount overflow")]
pub struct Overflow;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "invalid amount {0:?}: expected digits, a dot and exactly 12 decimals, at most 9223372.036854775807"
)]
pub struct ParseAmountError(String);

impl Amount {
    pub const ZERO: Amount = Amount(0);
    pub const MAX: Amount = Amount(i64::MAX as u64);

    pub const fn from_pico(pico: u64) -> Result<Amount, Overflow> {
        if pico > i64::MAX as u64 {
            Err(Overflow)
        } else {
            Ok(Amount(pico))
        }
    }

    pub(crate) const fn from_micros(micros: u64) -> Amount {
        Amount(micros * 1_000_000)
    }

    pub const fn pico(self) -> u64 {
        self.0
    }

    pub fn checked_add(self, other: Amount) -> Result<Amount, Overflow> {
        Amount::from_pico(self.0.checked_add(other.0).ok_or(Overflow)?)
    }

    pub fn checked_mul(self, n: u64) -> Result<Amount, Overflow> {
        Amount::from_pico(self.0.checked_mul(n).ok_or(Overflow)?)
    }

    pub fn checked_sub(self, other: Amount) -> Option<Amount> {
        self.0.checked_sub(other.0).map(Amount)
    }

    pub fn parse(s: &str) -> Result<Amount, ParseAmountError> {
        let invalid = || ParseAmountError(s.to_owned());
        let (whole, frac) = s.split_once('.').ok_or_else(invalid)?;
        let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
        if !digits(whole) || !digits(frac) || frac.len() != 12 {
            return Err(invalid());
        }
        let whole: u64 = whole.parse().map_err(|_| invalid())?;
        let frac: u64 = frac.parse().map_err(|_| invalid())?;
        let pico = whole
            .checked_mul(PICO_PER_USD)
            .and_then(|w| w.checked_add(frac))
            .ok_or_else(invalid)?;
        Amount::from_pico(pico).map_err(|_| invalid())
    }

    /// A regular expression for exactly the strings `parse` accepts: digits with any leading
    /// zeros, a dot, 12 decimals, and a value of at most `MAX`. Below MAX's whole digits any
    /// decimals pass; with as many, MAX's digits must hold up to one that is lower.
    pub fn pattern() -> String {
        let max = Amount::MAX.to_string();
        let whole = max.find('.').expect("amounts have a dot");
        let digits: Vec<u8> = max.bytes().filter(u8::is_ascii_digit).collect();
        let mut branches = vec![format!("[0-9]{{1,{}}}\\.[0-9]{{12}}", whole - 1)];
        for at in 0..=digits.len() {
            let mut atoms: Vec<String> =
                digits[..at].iter().map(|d| char::from(*d).into()).collect();
            if let Some(&digit) = digits.get(at) {
                match digit {
                    b'0' => continue,
                    b'1' => atoms.push("0".into()),
                    _ => atoms.push(format!("[0-{}]", char::from(digit - 1))),
                }
                atoms.resize(digits.len(), "[0-9]".into());
            }
            branches.push(format!(
                "{}\\.{}",
                runs(&atoms[..whole]),
                runs(&atoms[whole..])
            ));
        }
        format!("^0*(?:{})$", branches.join("|"))
    }
}

/// Joins regex atoms, writing each run of `[0-9]` once with a count.
fn runs(atoms: &[String]) -> String {
    let mut out = String::new();
    let mut any = 0;
    for atom in atoms.iter().map(String::as_str).chain([""]) {
        if atom == "[0-9]" {
            any += 1;
            continue;
        }
        match any {
            0 => {}
            1 => out += "[0-9]",
            n => out += &format!("[0-9]{{{n}}}"),
        }
        any = 0;
        out += atom;
    }
    out
}

impl fmt::Display for Amount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{:012}", self.0 / PICO_PER_USD, self.0 % PICO_PER_USD)
    }
}

/// A sum over an account's whole history. It is written exactly as an `Amount` is, but the
/// limit of one `Amount` does not apply to it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Total(u128);

impl Total {
    pub const fn pico(self) -> u128 {
        self.0
    }
}

impl From<Amount> for Total {
    fn from(amount: Amount) -> Total {
        Total(amount.0.into())
    }
}

impl AddAssign<Amount> for Total {
    fn add_assign(&mut self, amount: Amount) {
        self.0 += u128::from(amount.0);
    }
}

impl fmt::Display for Total {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let unit = u128::from(PICO_PER_USD);
        write!(f, "{}.{:012}", self.0 / unit, self.0 % unit)
    }
}

impl Serialize for Total {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl FromStr for Amount {
    type Err = ParseAmountError;
    fn from_str(s: &str) -> Result<Amount, ParseAmountError> {
        Amount::parse(s)
    }
}

impl Serialize for Amount {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Amount {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Amount, D::Error> {
        let s = Cow::<str>::deserialize(deserializer)?;
        Amount::parse(&s).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for Amount {
    fn schema_name() -> Cow<'static, str> {
        "Amount".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "USD with exactly 12 decimals (picodollars), at most 9223372.036854775807, leading zeros allowed. A string, never a JSON number.",
            "type": "string",
            "pattern": Amount::pattern()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_form_has_exactly_twelve_decimals() {
        assert_eq!(Amount(760_000_000).to_string(), "0.000760000000");
        assert_eq!(Amount::MAX.to_string(), "9223372.036854775807");
        assert_eq!(Amount::parse("0.000760000000"), Ok(Amount(760_000_000)));
        assert_eq!(Amount::parse("9223372.036854775807"), Ok(Amount::MAX));
        for bad in [
            "9223372.036854775808",
            "0.00076",
            "0.0007600000000",
            "-0.000760000000",
            "+0.000760000000",
            "1e3.000000000000",
            ".000760000000",
            "1",
            "",
            "0.00076000000a",
            "99999999999999999999.000000000000",
        ] {
            assert!(Amount::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_total_keeps_the_wire_form_past_the_amount_limit() {
        let mut total = Total::from(Amount::MAX);
        assert_eq!(total.to_string(), Amount::MAX.to_string());
        total += Amount(1);
        assert_eq!(total.to_string(), "9223372.036854775808");
        assert_eq!(total.pico(), 1 << 63);
    }

    #[test]
    fn checked_arithmetic_never_wraps() {
        assert_eq!(Amount::MAX.checked_add(Amount(1)), Err(Overflow));
        assert_eq!(Amount(1).checked_sub(Amount(2)), None);
        assert_eq!(Amount::from_pico(i64::MAX as u64 + 1), Err(Overflow));
    }

    #[test]
    fn json_is_a_string() {
        assert_eq!(
            serde_json::to_string(&Amount(4_800)).unwrap(),
            "\"0.000000004800\""
        );
        assert!(serde_json::from_str::<Amount>("760000000").is_err());
    }
}
