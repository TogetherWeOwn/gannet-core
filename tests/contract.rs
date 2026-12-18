use std::path::Path;

use gannet_core::contract::{generate, read_tree};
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
