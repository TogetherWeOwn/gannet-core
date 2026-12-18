use std::collections::BTreeMap;

use gannet_core::api::{ErrorBody, Receipts};
use gannet_core::catalog::Catalog;
use gannet_core::client::TARBALL;
use gannet_core::contract::{CONTRACT_DIR, PACKAGE_DIR, PREVIOUS_DIR, generate, read_tree, repo};
use gannet_core::int::MAX_SAFE;
use gannet_core::plan::Quote;
use gannet_core::receipt::Receipt;
use serde_json::{Value, json};

const REGENERATE: &str = "cargo run --locked --bin gannet-contract";

fn committed() -> BTreeMap<String, Vec<u8>> {
    read_tree(&repo().join(CONTRACT_DIR)).unwrap()
}

fn previous() -> BTreeMap<String, Vec<u8>> {
    read_tree(&repo().join(PREVIOUS_DIR)).unwrap()
}

fn json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap()
}

fn validator(name: &str) -> jsonschema::Validator {
    jsonschema::validator_for(&json(&committed()[name])).unwrap()
}

fn assert_valid(validator: &jsonschema::Validator, name: &str, bytes: &[u8]) {
    let errors: Vec<String> = validator
        .iter_errors(&json(bytes))
        .map(|e| format!("{} at {}", e, e.instance_path()))
        .collect();
    assert!(
        errors.is_empty(),
        "{name} does not match the schema: {}",
        errors.join("; ")
    );
}

#[test]
fn committed_contract_matches_the_generator() {
    let mut committed = BTreeMap::new();
    for dir in [CONTRACT_DIR, PACKAGE_DIR] {
        for (path, bytes) in read_tree(&repo().join(dir)).unwrap() {
            committed.insert(format!("{dir}/{path}"), bytes);
        }
    }
    let sum = format!("packages/{TARBALL}.sha256");
    committed.insert(sum.clone(), std::fs::read(repo().join(&sum)).unwrap());
    let generated = generate();
    assert_eq!(
        committed.keys().collect::<Vec<_>>(),
        generated.keys().collect::<Vec<_>>(),
        "missing or extra generated files; run `{REGENERATE}`"
    );
    for (path, bytes) in &generated {
        assert!(
            committed[path] == *bytes,
            "{path} is stale; run `{REGENERATE}`"
        );
    }
}

#[test]
fn generator_is_deterministic() {
    assert_eq!(generate(), generate());
}

#[test]
fn receipts_validate_against_the_committed_schema() {
    let receipts = validator("receipt.schema.json");
    let mut checked = 0;
    for (name, bytes) in committed()
        .into_iter()
        .filter(|(p, _)| p.starts_with("fixtures/"))
    {
        assert_valid(&receipts, &name, &bytes);
        let receipt: Receipt = serde_json::from_slice(&bytes).unwrap();
        assert_valid(
            &receipts,
            &format!("{name} re-serialized"),
            &serde_json::to_vec(&receipt).unwrap(),
        );
        checked += 1;
    }
    for (name, bytes) in generate()
        .into_iter()
        .filter(|(p, _)| p.starts_with("contract/v1/fixtures/"))
    {
        assert_valid(&receipts, &format!("fresh {name}"), &bytes);
        checked += 1;
    }
    assert_eq!(checked, 14);
    assert_valid(
        &validator("catalog.schema.json"),
        "catalog.json",
        &committed()["catalog.json"],
    );
}

#[test]
fn fixtures_round_trip_through_receipt() {
    for (name, bytes) in committed()
        .into_iter()
        .filter(|(p, _)| p.starts_with("fixtures/"))
    {
        let receipt: Receipt =
            serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut again = serde_json::to_vec_pretty(&receipt).unwrap();
        again.push(b'\n');
        assert!(again == bytes, "{name} does not round-trip through Receipt");
    }
}

#[test]
fn schema_rejects_amounts_as_numbers() {
    let receipts = validator("receipt.schema.json");
    let mut held = json(&committed()["fixtures/held.json"]);
    held["held"]["total"] = serde_json::json!(0.01);
    assert!(!receipts.is_valid(&held));
    held["held"]["total"] = serde_json::json!("0.01");
    assert!(!receipts.is_valid(&held));
    held["held"]["total"] = serde_json::json!("0.010000000000");
    assert!(receipts.is_valid(&held));
}

#[test]
fn every_wire_integer_fits_a_javascript_number() {
    fn walk(schema: &Value, at: &str, unbounded: &mut Vec<String>) {
        match schema {
            Value::Object(fields) => {
                let integer = match &fields.get("type") {
                    Some(Value::String(t)) => t == "integer",
                    Some(Value::Array(ts)) => ts.iter().any(|t| t == "integer"),
                    _ => false,
                };
                let within = |key: &str| {
                    fields
                        .get(key)
                        .and_then(Value::as_i64)
                        .is_some_and(|n| n.unsigned_abs() <= MAX_SAFE)
                };
                if integer && !(within("minimum") && within("maximum")) {
                    unbounded.push(at.to_owned());
                }
                for (key, child) in fields {
                    walk(child, &format!("{at}/{key}"), unbounded);
                }
            }
            Value::Array(items) => {
                for (i, child) in items.iter().enumerate() {
                    walk(child, &format!("{at}/{i}"), unbounded);
                }
            }
            _ => {}
        }
    }
    let mut unbounded = Vec::new();
    for (name, bytes) in committed()
        .iter()
        .filter(|(p, _)| p.ends_with(".schema.json") || *p == "openapi.json")
    {
        walk(&json(bytes), name, &mut unbounded);
    }
    assert!(
        unbounded.is_empty(),
        "integers without both bounds inside -(2^53 - 1)..=2^53 - 1: {unbounded:?}"
    );
}

#[test]
fn schema_rejects_integers_javascript_cannot_read() {
    let receipts = validator("receipt.schema.json");
    let held = json(&committed()["fixtures/held.json"]);
    let settled = json(&committed()["fixtures/settled.json"]);
    let set = |mut receipt: Value, pointer: &str, n: Value| {
        *receipt.pointer_mut(pointer).unwrap() = n;
        receipt
    };
    for (receipt, pointer) in [
        (&held, "/sequence"),
        (&held, "/recorded_at_ms"),
        (&settled, "/lines/0/quantity"),
    ] {
        assert!(receipts.is_valid(&set(receipt.clone(), pointer, MAX_SAFE.into())));
        assert!(!receipts.is_valid(&set(receipt.clone(), pointer, (MAX_SAFE + 2).into())));
    }
    assert!(!receipts.is_valid(&set(
        held.clone(),
        "/recorded_at_ms",
        (-(MAX_SAFE as i64) - 2).into()
    )));
}

/// Each instance in a contract directory, with the decoder `cases.json` names for it.
fn instances(files: &BTreeMap<String, Vec<u8>>) -> Vec<(String, String, Option<String>)> {
    let cases = json(&committed()["cases.json"]);
    cases
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| files.contains_key(c["file"].as_str().unwrap()))
        .map(|c| {
            (
                c["file"].as_str().unwrap().to_owned(),
                c["decoder"].as_str().unwrap().to_owned(),
                c["error_path"].as_str().map(str::to_owned),
            )
        })
        .collect()
}

/// A validator for one OpenAPI component, resolved against the committed `openapi.json`:
/// the same schemas the client package embeds.
fn component(decoder: &str) -> jsonschema::Validator {
    let root = match decoder {
        "receipt" => "Receipt",
        "receipts" => "Receipts",
        "catalog" => "Catalog",
        "quote" => "Quote",
        "error" => "ErrorBody",
        other => panic!("unknown decoder {other}"),
    };
    let openapi = json(&committed()["openapi.json"]);
    jsonschema::validator_for(&json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$ref": format!("#/components/schemas/{root}"),
        "components": openapi["components"],
    }))
    .unwrap()
}

fn rust_accepts(decoder: &str, bytes: &[u8]) -> bool {
    match decoder {
        "receipt" => serde_json::from_slice::<Receipt>(bytes).is_ok(),
        "receipts" => serde_json::from_slice::<Receipts>(bytes).is_ok(),
        "catalog" => serde_json::from_slice::<Catalog>(bytes).is_ok(),
        "quote" => serde_json::from_slice::<Quote>(bytes).is_ok(),
        "error" => serde_json::from_slice::<ErrorBody>(bytes).is_ok(),
        other => panic!("unknown decoder {other}"),
    }
}

#[test]
fn the_previous_release_is_the_frozen_b14ab82_contract() {
    let previous = previous();
    let sums = String::from_utf8(previous["SHA256SUMS"].clone()).unwrap();
    let hex = |bytes: &[u8]| -> String {
        use sha2::Digest;
        sha2::Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    assert_eq!(
        hex(sums.as_bytes()),
        "9a1718fb7742c62edd00c2759f689a739a36a9c93bb1849e448467cdd1f9431c"
    );
    let listed: Vec<&str> = sums.lines().map(|l| &l[66..]).collect();
    assert_eq!(
        listed,
        previous
            .keys()
            .filter(|p| *p != "SHA256SUMS")
            .map(String::as_str)
            .collect::<Vec<_>>()
    );
    for line in sums.lines() {
        let (sum, path) = line.split_once("  ").unwrap();
        assert_eq!(hex(&previous[path]), sum, "{path}");
    }
}

#[test]
fn previous_instances_deserialize_and_validate_against_the_current_schemas() {
    let previous = previous();
    let instances = instances(&previous);
    assert_eq!(instances.len(), 8, "catalog.json and seven receipts");
    for (file, decoder, error_path) in instances {
        assert_eq!(error_path, None);
        assert!(rust_accepts(&decoder, &previous[&file]), "{file}");
        assert_valid(&component(&decoder), &file, &previous[&file]);
        let published = format!("{decoder}.schema.json");
        assert_valid(&validator(&published), &file, &previous[&file]);
    }
}

#[test]
fn current_instances_validate_against_the_previous_schemas() {
    let previous = previous();
    let old = |name: &str| jsonschema::validator_for(&json(&previous[name])).unwrap();
    let (receipt, catalog) = (old("receipt.schema.json"), old("catalog.schema.json"));
    let current = committed();
    let mut checked = 0;
    for (file, decoder, error_path) in instances(&current) {
        if error_path.is_some() {
            continue;
        }
        let bytes = &current[&file];
        match decoder.as_str() {
            "receipt" => assert_valid(&receipt, &file, bytes),
            "catalog" => assert_valid(&catalog, &file, bytes),
            "receipts" => {
                for (i, item) in json(bytes).as_array().unwrap().iter().enumerate() {
                    assert_valid(
                        &receipt,
                        &format!("{file}[{i}]"),
                        &serde_json::to_vec(item).unwrap(),
                    );
                }
            }
            _ => continue,
        }
        checked += 1;
    }
    assert_eq!(checked, 1 + 7 + 7);
}

#[test]
fn rust_and_the_schema_agree_on_every_case() {
    let current = committed();
    let cases = instances(&current);
    assert_eq!(cases.iter().filter(|c| c.2.is_some()).count(), 17);
    for (file, decoder, error_path) in cases {
        let bytes = &current[&file];
        let schema_accepts = serde_json::from_slice::<Value>(bytes)
            .is_ok_and(|value| component(&decoder).is_valid(&value));
        let valid = error_path.is_none();
        assert_eq!(schema_accepts, valid, "jsonschema on {file}");
        assert_eq!(rust_accepts(&decoder, bytes), valid, "serde on {file}");
    }
}

#[test]
fn openapi_component_schemas_are_the_published_schemas() {
    let current = committed();
    let openapi = json(&current["openapi.json"]);
    let components = openapi["components"]["schemas"].as_object().unwrap();
    let rewrite = |schema: &Value| -> Value {
        serde_json::from_str(
            &schema
                .to_string()
                .replace("\"#/$defs/", "\"#/components/schemas/"),
        )
        .unwrap()
    };
    for (file, root) in [
        ("receipt.schema.json", "Receipt"),
        ("catalog.schema.json", "Catalog"),
        ("quote.schema.json", "Quote"),
        ("error.schema.json", "ErrorBody"),
    ] {
        let mut published = json(&current[file]);
        let defs = published
            .as_object_mut()
            .unwrap()
            .remove("$defs")
            .unwrap_or_else(|| json!({}));
        for key in ["$schema", "title"] {
            published.as_object_mut().unwrap().remove(key);
        }
        assert_eq!(rewrite(&published), components[root], "{file} root");
        for (name, def) in defs.as_object().unwrap() {
            assert_eq!(rewrite(def), components[name], "{file} $defs/{name}");
        }
    }
}

#[test]
fn openapi_describes_three_reads_with_resolvable_refs() {
    let openapi = json(&committed()["openapi.json"]);
    assert_eq!(openapi["openapi"], "3.1.1");
    assert_eq!(openapi["info"]["version"], "1.1.0");
    assert!(openapi.get("security").is_none());
    let mut operations = Vec::new();
    for (path, item) in openapi["paths"].as_object().unwrap() {
        for (method, operation) in item.as_object().unwrap() {
            operations.push(format!(
                "{method} {path} {}",
                operation["operationId"].as_str().unwrap()
            ));
            assert!(operation.get("security").is_none());
            for param in operation["parameters"].as_array().into_iter().flatten() {
                if param["in"] == "path" {
                    assert!(path.contains(&format!("{{{}}}", param["name"].as_str().unwrap())));
                }
            }
        }
    }
    assert_eq!(
        operations,
        [
            "get /v1/catalog getCatalog",
            "get /v1/plans/{tier}/quote getQuote",
            "get /v1/receipts/{request} listReceipts",
        ]
    );
    fn refs(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(fields) => {
                if let Some(Value::String(target)) = fields.get("$ref") {
                    out.push(target.clone());
                }
                fields.values().for_each(|v| refs(v, out));
            }
            Value::Array(items) => items.iter().for_each(|v| refs(v, out)),
            _ => {}
        }
    }
    let mut targets = Vec::new();
    refs(&openapi, &mut targets);
    assert!(!targets.is_empty());
    for target in targets {
        let pointer = target.strip_prefix('#').unwrap();
        assert!(
            openapi.pointer(pointer).is_some(),
            "{target} does not resolve"
        );
    }
}

#[test]
fn component_schemas_use_only_keywords_the_client_checks() {
    const CHECKED: [&str; 11] = [
        "$ref",
        "type",
        "const",
        "enum",
        "pattern",
        "minimum",
        "maximum",
        "required",
        "properties",
        "items",
        "oneOf",
    ];
    const NOTES: [&str; 3] = ["description", "title", "format"];
    fn walk(schema: &Value, at: &str, ignored: &mut Vec<String>) {
        let Value::Object(fields) = schema else {
            return;
        };
        for (key, value) in fields {
            let here = format!("{at}/{key}");
            match key.as_str() {
                "properties" => {
                    for (name, property) in value.as_object().unwrap() {
                        walk(property, &format!("{here}/{name}"), ignored);
                    }
                }
                "items" => walk(value, &here, ignored),
                "oneOf" => {
                    for (i, branch) in value.as_array().unwrap().iter().enumerate() {
                        walk(branch, &format!("{here}/{i}"), ignored);
                    }
                }
                "type" if !value.is_string() => ignored.push(here),
                k if CHECKED.contains(&k) || NOTES.contains(&k) => {}
                _ => ignored.push(here),
            }
        }
    }
    let openapi = json(&committed()["openapi.json"]);
    let mut ignored = Vec::new();
    for (name, schema) in openapi["components"]["schemas"].as_object().unwrap() {
        walk(
            schema,
            &format!("#/components/schemas/{name}"),
            &mut ignored,
        );
    }
    assert!(
        ignored.is_empty(),
        "the client runtime would skip these: {ignored:?}"
    );
}
