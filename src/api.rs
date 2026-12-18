use std::collections::HashSet;
use std::fmt;

use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::de::{DeserializeOwned, Error as _, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use crate::catalog::Catalog;
use crate::plan::{Quote, Seats, TierId};
use crate::receipt::{ErrorCode, Receipt, RequestKey};

pub const VERSION: &str = "1.1.2-rc.3";

/// Every receipt for one request, in sequence order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct Receipts(pub Vec<Receipt>);

/// The body of every non-2xx response. `code` is a stable snake_case name; new codes can
/// appear without a contract change, so treat an unknown one like a generic failure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub message: String,
}

/// Reads a response body as the generated client does. Beyond serde's typed reading, which skips a
/// member the type does not know without looking inside it, the whole body must be UTF-8 JSON with
/// no byte order mark, no object naming a member twice, no lone surrogate, no number beyond the
/// range of a double and at most 127 nested arrays and objects.
pub fn from_wire<T: DeserializeOwned>(bytes: &[u8]) -> serde_json::Result<T> {
    serde_json::from_slice::<Wire>(bytes)?;
    serde_json::from_slice(bytes)
}

/// Any JSON value, read in full and then dropped.
struct Wire;

impl<'de> Deserialize<'de> for Wire {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Wire, D::Error> {
        deserializer.deserialize_any(Wire)
    }
}

impl<'de> Visitor<'de> for Wire {
    type Value = Wire;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<Wire, E> {
        Ok(Wire)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Wire, E> {
        Ok(Wire)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Wire, E> {
        Ok(Wire)
    }

    // serde_json has already refused any number a double cannot hold.
    fn visit_f64<E>(self, _: f64) -> Result<Wire, E> {
        Ok(Wire)
    }

    fn visit_str<E>(self, _: &str) -> Result<Wire, E> {
        Ok(Wire)
    }

    fn visit_unit<E>(self) -> Result<Wire, E> {
        Ok(Wire)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Wire, A::Error> {
        while items.next_element::<Wire>()?.is_some() {}
        Ok(Wire)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut members: A) -> Result<Wire, A::Error> {
        let mut names = HashSet::new();
        while let Some(name) = members.next_key::<String>()? {
            if !names.insert(name.clone()) {
                return Err(A::Error::custom(format!("the member {name:?} twice")));
            }
            members.next_value::<Wire>()?;
        }
        Ok(Wire)
    }
}

/// The request target `listReceipts` sends for `request`. A URL drops the path segments `.` and
/// `..`, so those two keys go in the query. Every other key is one path segment, percent-encoded
/// once as `encodeURIComponent` encodes it.
pub fn receipts_target(request: &RequestKey) -> String {
    match request.as_str() {
        key @ ("." | "..") => format!("/v1/receipts?request={key}"),
        key => {
            let unreserved = |b: u8| b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b);
            let segment: String = key
                .bytes()
                .map(|b| match unreserved(b) {
                    true => char::from(b).to_string(),
                    false => format!("%{b:02X}"),
                })
                .collect();
            format!("/v1/receipts/{segment}")
        }
    }
}

/// A request target that names no request's receipts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("expected {0}")]
pub struct BadTarget(&'static str);

/// The request whose receipts an origin-form request target asks for, the inverse of
/// [`receipts_target`]. It takes `/v1/receipts?request=.` and `?request=..` exactly, and otherwise
/// `/v1/receipts/{segment}` with no query, the segment decoded once. It refuses everything else,
/// including a second parameter and a segment that decodes to `.` or `..`, rather than guess.
pub fn receipts_request(target: &str) -> Result<RequestKey, BadTarget> {
    let key = match target.strip_prefix("/v1/receipts") {
        Some("?request=.") => ".".to_owned(),
        Some("?request=..") => "..".to_owned(),
        Some(rest) if rest.starts_with('?') => {
            return Err(BadTarget(
                "`?request=.` or `?request=..` alone: other keys go in the path",
            ));
        }
        Some(rest) => match rest.strip_prefix('/') {
            Some(segment) if !segment.contains(['/', '?']) => decode(segment)?,
            _ => return Err(BadTarget("one path segment and no query")),
        },
        None => return Err(BadTarget("a receipts path")),
    };
    match key.as_str() {
        "." | ".." if !target.contains('?') => Err(BadTarget("`.` and `..` in the query")),
        _ => RequestKey::parse(key).map_err(|_| BadTarget("a request key")),
    }
}

/// Percent-decodes `text` once.
fn decode(text: &str) -> Result<String, BadTarget> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&b, tail)) = rest.split_first() {
        rest = tail;
        if b != b'%' {
            bytes.push(b);
            continue;
        }
        let hex = rest.get(..2).and_then(|h| std::str::from_utf8(h).ok());
        let byte = hex.and_then(|h| u8::from_str_radix(h, 16).ok());
        bytes.push(byte.ok_or(BadTarget("`%` and two hex digits"))?);
        rest = &rest[2..];
    }
    String::from_utf8(bytes).map_err(|_| BadTarget("UTF-8 once decoded"))
}

/// The OpenAPI 3.1 description of the read API. Component schemas come from the same schemars
/// types as the published `*.schema.json` files. No security scheme yet.
pub fn openapi() -> Value {
    let mut generator = SchemaSettings::draft2020_12()
        .with(|s| s.definitions_path = "/components/schemas".into())
        .into_generator();
    let catalog = generator.subschema_for::<Catalog>();
    let quote = generator.subschema_for::<Quote>();
    let receipts = generator.subschema_for::<Receipts>();
    let tier = generator.subschema_for::<TierId>();
    let seats = generator.subschema_for::<Seats>();
    let request = generator.subschema_for::<RequestKey>();
    generator.subschema_for::<Receipt>();
    generator.subschema_for::<ErrorBody>();
    let schemas = generator.take_definitions(true);

    let ok = |description: &str, schema| {
        json!({
            "description": description,
            "content": { "application/json": { "schema": schema } },
        })
    };
    let error = |description: &str| {
        json!({
            "description": description,
            "content": {
                "application/json": { "schema": { "$ref": "#/components/schemas/ErrorBody" } }
            },
        })
    };
    let param = |name: &str, place: &str, description: &str, schema: Value| {
        json!({
            "name": name,
            "in": place,
            "required": true,
            "description": description,
            "schema": schema,
        })
    };
    json!({
        "openapi": "3.1.1",
        "info": {
            "title": "Gannet API",
            "version": VERSION,
            "description": "Read endpoints for the price catalog, seat quotes and receipts. Amounts are USD strings with exactly 12 decimals. Every integer is within -(2^53 - 1)..=2^53 - 1.",
        },
        "jsonSchemaDialect": "https://json-schema.org/draft/2020-12/schema",
        "paths": {
            "/v1/catalog": {
                "get": {
                    "operationId": "getCatalog",
                    "summary": "The current price catalog",
                    "responses": {
                        "200": ok("The catalog.", catalog),
                        "default": error("Any failure."),
                    },
                },
            },
            "/v1/plans/{tier}/quote": {
                "get": {
                    "operationId": "getQuote",
                    "summary": "Price, credit and limits for a number of seats of one tier",
                    "parameters": [
                        param("tier", "path", "The tier id.", json!(tier)),
                        param("seats", "query", "Seats to quote, at least 1.", json!(seats)),
                    ],
                    "responses": {
                        "200": ok("The quote.", quote),
                        "400": error("`invalid_seats` or `quote_out_of_range`."),
                        "404": error("`unknown_tier`."),
                        "default": error("Any other failure."),
                    },
                },
            },
            "/v1/receipts/{request}": {
                "get": {
                    "operationId": "listReceipts",
                    "summary": "Every receipt for one request, in sequence order",
                    "parameters": [
                        param(
                            "request",
                            "path",
                            "The request key, percent-encoded once. The keys `.` and `..` use `/v1/receipts?request=` instead, because a URL drops those path segments.",
                            json!({ "allOf": [request, { "not": { "enum": [".", ".."] } }] }),
                        ),
                    ],
                    "responses": {
                        "200": ok("At least one receipt, ordered by `sequence`.", receipts.clone()),
                        "400": error("`invalid_request`: the segment is not a request key."),
                        "404": error("`unknown_request`: no receipt exists for this request."),
                        "default": error("Any other failure."),
                    },
                },
            },
            "/v1/receipts": {
                "get": {
                    "operationId": "listDotReceipts",
                    "summary": "Every receipt for the request `.` or `..`, in sequence order",
                    "parameters": [
                        param(
                            "request",
                            "query",
                            "`.` or `..`, the two request keys no path segment can carry. The only parameter.",
                            json!({ "type": "string", "enum": [".", ".."] }),
                        ),
                    ],
                    "responses": {
                        "200": ok("At least one receipt, ordered by `sequence`.", receipts),
                        "400": error("`invalid_request`: not exactly one `request` of `.` or `..`."),
                        "404": error("`unknown_request`: no receipt exists for this request."),
                        "default": error("Any other failure."),
                    },
                },
            },
        },
        "components": { "schemas": schemas },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::REQUEST_NAMES;

    fn key(s: &str) -> RequestKey {
        RequestKey::parse(s).unwrap()
    }

    #[test]
    fn every_key_has_one_target_that_reads_back_as_itself() {
        let printable: Vec<String> = (0x21u8..=0x7e).map(|b| char::from(b).to_string()).collect();
        let keys = printable
            .iter()
            .flat_map(|c| [c.clone(), c.repeat(2), c.repeat(3), format!("a{c}b")])
            .chain(REQUEST_NAMES.map(String::from))
            .chain([printable.concat(), "r".repeat(128)]);
        for k in keys {
            let target = receipts_target(&key(&k));
            assert_eq!(receipts_request(&target), Ok(key(&k)), "{target}");
            let query = k == "." || k == "..";
            assert_eq!(target.contains('?'), query, "{target}");
        }
    }

    #[test]
    fn a_target_that_could_name_another_key_is_refused() {
        for target in [
            "/v1/receipts?request=.&request=..",
            "/v1/receipts?request=..&request=.",
            "/v1/receipts?request=.&request=.",
            "/v1/receipts?request=.&x=1",
            "/v1/receipts?x=1&request=.",
            "/v1/receipts?request=%2E",
            "/v1/receipts?request=req-held",
            "/v1/receipts?request=",
            "/v1/receipts?",
            "/v1/receipts",
            "/v1/receipts/",
            "/v1/receipts/.",
            "/v1/receipts/..",
            "/v1/receipts/%2e",
            "/v1/receipts/%2E%2e",
            "/v1/receipts/a/b",
            "/v1/receipts/a?request=..",
            "/v1/receipts/a?",
            "/v1/receipts/%zz",
            "/v1/receipts/%2",
            "/v1/receipts/%20",
            "/v1/receipts/%C3%A9",
            "/v1/receipts/%FF",
            "/v1/receiptsx",
            "/v1/",
        ] {
            assert!(receipts_request(target).is_err(), "{target}");
        }
        // A segment decodes once, however each character was written.
        assert_eq!(
            receipts_request("/v1/receipts/req%2Dheld"),
            Ok(key("req-held"))
        );
        assert_eq!(receipts_request("/v1/receipts/%252e"), Ok(key("%2e")));
        assert_eq!(receipts_request("/v1/receipts/a+b"), Ok(key("a+b")));
    }
}
