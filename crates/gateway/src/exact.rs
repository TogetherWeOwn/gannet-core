//! Integers cross the JavaScript SQLite binding as decimal text, never as JS numbers.
//!
//! worker 0.8.7 binds `SqlStorageValue::Integer` through `i as f64` and reads every
//! integer back as a JS number, so 9007199254740995 picodollars come back as
//! 9007199254740996. Columns stay SQLite INTEGER. Bind with [`int`] and select
//! integers as `CAST(x AS TEXT)`; [`de`] refuses a JS number so a missing cast fails
//! loudly instead of rounding.
//!
//! The `lossy-control` feature sends both directions through a JS number. It exists
//! only to prove the regression tests notice.

use serde::{Deserialize, Deserializer};
use worker::SqlStorageValue;

#[cfg(not(feature = "lossy-control"))]
pub fn int(v: i64) -> SqlStorageValue {
    SqlStorageValue::String(v.to_string())
}

#[cfg(feature = "lossy-control")]
pub fn int(v: i64) -> SqlStorageValue {
    SqlStorageValue::Integer(v)
}

#[cfg(not(feature = "lossy-control"))]
pub fn parse(text: &str) -> Option<i64> {
    text.parse().ok()
}

#[cfg(feature = "lossy-control")]
pub fn parse(text: &str) -> Option<i64> {
    let n = js_sys::Number::parse_float(text);
    n.is_finite().then_some(n as i64)
}

pub fn de<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    let text = String::deserialize(d)?;
    parse(&text).ok_or_else(|| serde::de::Error::custom(format!("not an integer: {text:?}")))
}

pub fn de_opt<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    Option::<String>::deserialize(d)?
        .map(|text| {
            parse(&text)
                .ok_or_else(|| serde::de::Error::custom(format!("not an integer: {text:?}")))
        })
        .transpose()
}

pub const MODE: &str = if cfg!(feature = "lossy-control") {
    "lossy-control"
} else {
    "exact"
};
