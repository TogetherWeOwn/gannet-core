use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::catalog::Catalog;
use crate::plan::{Quote, Seats, TierId};
use crate::receipt::{Receipt, RequestKey};

pub const VERSION: &str = "1.1.1";

/// Every receipt for one request, in sequence order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct Receipts(pub Vec<Receipt>);

/// The body of every non-2xx response. `code` is a stable snake_case name; new codes can
/// appear without a contract change, so treat an unknown one like a generic failure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ErrorBody {
    #[schemars(pattern(r"^[a-z][a-z0-9_]{0,63}$"))]
    pub code: String,
    pub message: String,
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
    let param = |name: &str, place: &str, description: &str, schema| {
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
                        param("tier", "path", "The tier id.", tier),
                        param("seats", "query", "Seats to quote, at least 1.", seats),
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
                        param("request", "path", "The request key.", request),
                    ],
                    "responses": {
                        "200": ok("At least one receipt, ordered by `sequence`.", receipts),
                        "404": error("`unknown_request`: no receipt exists for this request."),
                        "default": error("Any other failure."),
                    },
                },
            },
        },
        "components": { "schemas": schemas },
    })
}
