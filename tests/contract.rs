use std::path::Path;

use gannet_core::contract::{generate, read_tree};
use gannet_core::int::MAX_SAFE;
use gannet_core::receipt::Receipt;
use serde_json::Value;

const REGENERATE: &str = "cargo run --locked --bin gannet-contract";

fn committed() -> std::collections::BTreeMap<String, Vec<u8>> {
    read_tree(&Path::new(env!("CARGO_MANIFEST_DIR")).join("contract/v1")).unwrap()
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
        "{name} does not match the committed schema: {}",
        errors.join("; ")
    );
}

#[test]
fn committed_contract_matches_the_generator() {
    let committed = committed();
    let generated = generate();
    let names = |it: Vec<&String>| it.into_iter().cloned().collect::<Vec<_>>();
    assert_eq!(
        names(committed.keys().collect()),
        names(generated.iter().map(|(p, _)| p).collect()),
        "contract/v1 has missing or extra files; run `{REGENERATE}`"
    );
    for (path, bytes) in &generated {
        assert!(
            committed[path] == *bytes,
            "contract/v1/{path} is stale; run `{REGENERATE}`"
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
        .filter(|(p, _)| p.starts_with("fixtures/"))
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
        .filter(|(p, _)| p.ends_with(".schema.json"))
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
