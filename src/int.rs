use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize};

/// 2^53 - 1, JavaScript's `Number.MAX_SAFE_INTEGER`. Past it `JSON.parse` reads
/// 9007199254740993 as 9007199254740992, so no integer on the wire may exceed it.
pub const MAX_SAFE: u64 = (1 << 53) - 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("integer outside -(2^53 - 1)..=2^53 - 1")]
pub struct UnsafeInteger;

/// A wire integer in 0..=2^53 - 1.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct SafeUint(u64);

/// A wire integer in -(2^53 - 1)..=2^53 - 1.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct SafeInt(i64);

impl SafeUint {
    pub const fn new(n: u64) -> Result<SafeUint, UnsafeInteger> {
        if n <= MAX_SAFE {
            Ok(SafeUint(n))
        } else {
            Err(UnsafeInteger)
        }
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

impl SafeInt {
    pub const fn new(n: i64) -> Result<SafeInt, UnsafeInteger> {
        if n.unsigned_abs() <= MAX_SAFE {
            Ok(SafeInt(n))
        } else {
            Err(UnsafeInteger)
        }
    }

    pub const fn get(self) -> i64 {
        self.0
    }
}

impl TryFrom<i64> for SafeUint {
    type Error = UnsafeInteger;
    fn try_from(n: i64) -> Result<SafeUint, UnsafeInteger> {
        SafeUint::new(u64::try_from(n).map_err(|_| UnsafeInteger)?)
    }
}

impl<'de> Deserialize<'de> for SafeUint {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<SafeUint, D::Error> {
        SafeUint::new(u64::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl<'de> Deserialize<'de> for SafeInt {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<SafeInt, D::Error> {
        SafeInt::new(i64::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for SafeUint {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "SafeUint".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "integer",
            "format": "uint64",
            "minimum": 0,
            "maximum": MAX_SAFE
        })
    }
}

impl JsonSchema for SafeInt {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "SafeInt".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "integer",
            "format": "int64",
            "minimum": -(MAX_SAFE as i64),
            "maximum": MAX_SAFE
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_range_stops_at_two_to_the_53_minus_one() {
        assert_eq!(MAX_SAFE, 9_007_199_254_740_991);
        assert_eq!(SafeUint::new(MAX_SAFE).map(SafeUint::get), Ok(MAX_SAFE));
        assert_eq!(SafeUint::new(MAX_SAFE + 1), Err(UnsafeInteger));
        assert_eq!(SafeUint::try_from(-1), Err(UnsafeInteger));
        let edge = MAX_SAFE as i64;
        assert_eq!(SafeInt::new(-edge).map(SafeInt::get), Ok(-edge));
        assert_eq!(SafeInt::new(edge + 1), Err(UnsafeInteger));
        assert_eq!(SafeInt::new(-edge - 1), Err(UnsafeInteger));
        assert_eq!(SafeInt::new(i64::MIN), Err(UnsafeInteger));
    }

    #[test]
    fn json_outside_the_range_never_deserializes() {
        assert_eq!(
            serde_json::from_str::<SafeUint>("9007199254740991").unwrap(),
            SafeUint(MAX_SAFE)
        );
        assert!(serde_json::from_str::<SafeUint>("9007199254740993").is_err());
        assert!(serde_json::from_str::<SafeUint>("-1").is_err());
        assert!(serde_json::from_str::<SafeInt>("-9007199254740991").is_ok());
        assert!(serde_json::from_str::<SafeInt>("-9007199254740993").is_err());
        assert!(serde_json::from_str::<SafeInt>("9007199254740993").is_err());
        assert_eq!(
            serde_json::to_string(&SafeUint(MAX_SAFE)).unwrap(),
            "9007199254740991"
        );
    }
}
