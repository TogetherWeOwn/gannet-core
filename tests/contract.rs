#![allow(clippy::unwrap_used)]

mod common;

use std::collections::BTreeMap;
use std::process::Command;

use gannet_core::api::{ErrorBody, Receipts, from_wire, receipts_target};
use gannet_core::catalog::Catalog;
use gannet_core::client::TARBALL;
use gannet_core::contract::{
    CONTRACT_DIR, PACKAGE_DIR, PREVIOUS_DIR, REQUEST_NAMES, generate, read_tree, repo,
};
use gannet_core::int::MAX_SAFE;
use gannet_core::money::Amount;
use gannet_core::plan::Quote;
use gannet_core::receipt::{Receipt, RequestKey};
use serde_json::{Value, json};

use common::untar;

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
        "receipt" => from_wire::<Receipt>(bytes).is_ok(),
        "receipts" => from_wire::<Receipts>(bytes).is_ok(),
        "catalog" => from_wire::<Catalog>(bytes).is_ok(),
        "quote" => from_wire::<Quote>(bytes).is_ok(),
        "error" => from_wire::<ErrorBody>(bytes).is_ok(),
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

/// 1.1.1 is the reviewed package the website vendors. Its tarball stays in the repository byte for
/// byte, and every example it ships is still the committed one. Only `openapi.json`, which names
/// the package version, may differ.
#[test]
fn the_1_1_1_tarball_and_its_examples_are_frozen() {
    let hex = |bytes: &[u8]| -> String {
        use sha2::Digest;
        sha2::Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let tarball = std::fs::read(repo().join("packages/gannet-contract-1.1.1.tgz")).unwrap();
    assert_eq!(
        hex(&tarball),
        "9087474fde11f724c291790ebba6d049804cad0cf59b7f11f606fc80e3c69a08"
    );
    assert_eq!(
        std::fs::read_to_string(repo().join("packages/gannet-contract-1.1.1.tgz.sha256")).unwrap(),
        format!("{}  gannet-contract-1.1.1.tgz\n", hex(&tarball))
    );

    // A file of 1.1.1, as its `fixtures` export embeds it.
    let index = untar(&tarball, "package/index.js");
    let file = |name: &str| -> String {
        let key = format!("    {name:?}: ");
        index
            .lines()
            .skip_while(|line| *line != "  \"1.1.1\": {")
            .find_map(|line| line.strip_prefix(key.as_str()))
            .map(|text| serde_json::from_str(text.trim_end_matches(',')).unwrap())
            .unwrap()
    };
    let current = committed();
    let mut kept = 0;
    for line in file("SHA256SUMS").lines() {
        let (sum, path) = line.split_once("  ").unwrap();
        if !["openapi.json", "cases.json"].contains(&path) {
            assert_eq!(hex(&current[path]), sum, "{path} changed since 1.1.1");
            kept += 1;
        }
    }
    assert_eq!(kept, 53);
    // New examples add cases. Every case of 1.1.1 stays as it was.
    let cases = json(&current["cases.json"]);
    for case in json(file("cases.json").as_bytes()).as_array().unwrap() {
        assert!(cases.as_array().unwrap().contains(case), "{case}");
    }
}

/// The candidates reviewed after 1.1.1 stay in the repository byte for byte, as their `.sha256`
/// files recorded them when they were cut.
#[test]
fn the_reviewed_candidate_tarballs_are_kept_byte_for_byte() {
    use sha2::Digest;
    for (tarball, sum) in [
        (
            "gannet-contract-1.1.2-rc.1.tgz",
            "5fea5d04690cc02c922af233e6b6c44979c5b0f9bbed861d239e41a4898067f2",
        ),
        (
            "gannet-contract-1.1.2-rc.2.tgz",
            "34f739957e6950e8c49ab127314b33dbb018caf1e6ab17e4d5e8b0bcf8f9f9f6",
        ),
        (
            "gannet-contract-1.1.2-rc.3.tgz",
            "9e65117e93b58a4defa8feeb6d87005e33e2f2c65280490cb9c7d8f894fa802c",
        ),
    ] {
        let bytes = std::fs::read(repo().join("packages").join(tarball)).unwrap();
        assert_eq!(hex(&sha2::Sha256::digest(&bytes)), sum, "{tarball}");
        let recorded = repo().join(format!("packages/{tarball}.sha256"));
        assert_eq!(
            std::fs::read_to_string(recorded).unwrap(),
            format!("{sum}  {tarball}\n")
        );
    }
}

/// The text of the file at `name` in a gzipped ustar archive.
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
    assert_eq!(checked, 1 + 7 + 9);
}

#[test]
fn rust_and_the_schema_agree_on_every_case() {
    let current = committed();
    let cases = instances(&current);
    assert_eq!(cases.iter().filter(|c| c.2.is_some()).count(), 22);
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
fn openapi_describes_four_reads_with_resolvable_refs() {
    let openapi = json(&committed()["openapi.json"]);
    assert_eq!(openapi["openapi"], "3.1.1");
    assert_eq!(openapi["info"]["version"], "1.1.2-rc.4");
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
            "get /v1/receipts listDotReceipts",
            "get /v1/receipts/{request} listReceipts",
        ]
    );
    // Each key's parameter schema is the one for the URL `receipts_target` builds.
    let param = |path: &str| {
        let schema = &openapi["paths"][path]["get"]["parameters"][0]["schema"];
        jsonschema::validator_for(
            &json!({ "$defs": {}, "components": openapi["components"], "allOf": [schema] }),
        )
        .unwrap()
    };
    let (in_path, in_query) = (param("/v1/receipts/{request}"), param("/v1/receipts"));
    for key in REQUEST_NAMES {
        let query = receipts_target(&RequestKey::parse(key).unwrap()).starts_with("/v1/receipts?");
        assert_eq!(in_query.is_valid(&json!(key)), query, "{key}");
        assert_eq!(in_path.is_valid(&json!(key)), !query, "{key}");
    }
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

/// Amount-shaped strings at and around `Amount::MAX`, with and without leading zeros. The first
/// three are amounts Rust stores; the rest are too large.
const EDGES: [&str; 8] = [
    "9223372.036854775807",
    "0009223372.036854775807",
    "000.000000000000",
    "9223372.036854775808",
    "0009223372.036854775808",
    "9223373.000000000000",
    "18446744.073709551616",
    "9999999999999999999999.000000000000",
];
const AMOUNT: [bool; 8] = [true, true, true, false, false, false, false, false];

/// Strings to compare the Amount pattern with `Amount::parse`: each digit of `Amount::MAX`
/// stepped either way, leading zeros, malformed shapes and `random` seeded strings that share a
/// prefix with MAX's digits.
fn amount_texts(random: usize) -> Vec<String> {
    const PICO: u128 = 1_000_000_000_000;
    let max = u128::from(Amount::MAX.pico());
    let top = u128::from(u64::MAX);
    let mut values = vec![0, 1, PICO, max - 1, max, max + 1, top, top + 1];
    for k in 0..20 {
        let step = 10u128.pow(k);
        values.extend([max.saturating_sub(step), max + step]);
    }
    let mut texts = Vec::new();
    for value in values {
        for zeros in [0, 1, 3, 25] {
            let pad = "0".repeat(zeros);
            texts.push(format!("{pad}{}.{:012}", value / PICO, value % PICO));
        }
    }
    texts.extend(
        [
            "",
            "0",
            "0.",
            ".000000000000",
            "9223372036854775807",
            "0.00000000000",
            "0.0000000000000",
            "-0.000000000000",
            "+0.000000000000",
            " 0.000000000000",
            "0.000000000000 ",
            "0.000000000000\n",
            "\n0.000000000000",
            "1e3.000000000000",
            "0x1.000000000000",
            "0,000000000000",
            "0..000000000000",
            "0.000000000000.0",
            "0.00000000000a",
            "\u{0660}.000000000000",
            "\u{ff10}.000000000000",
            "9223372.03685477580\u{ff17}",
        ]
        .map(String::from),
    );

    let digits = Amount::MAX.to_string().replace('.', "");
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % n
    };
    for _ in 0..random {
        let mut near = digits[..next(20) as usize].to_owned();
        while near.len() < digits.len() {
            near.push(char::from(b'0' + next(10) as u8));
        }
        let (mut whole, mut frac) = (near[..7].to_owned(), near[7..].to_owned());
        match next(8) {
            0 => whole.truncate(1 + next(6) as usize),
            1 => whole.push(char::from(b'0' + next(10) as u8)),
            2 => frac.truncate(11),
            3 => frac.push('0'),
            _ => {}
        }
        let pad = "0".repeat(if next(4) == 0 { next(4) as usize } else { 0 });
        texts.push(format!("{pad}{whole}.{frac}"));
    }
    texts
}

#[test]
fn the_amount_pattern_accepts_exactly_what_amount_parse_accepts() {
    let openapi = json(&committed()["openapi.json"]);
    let amount = jsonschema::validator_for(&json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$ref": "#/components/schemas/Amount",
        "components": openapi["components"],
    }))
    .unwrap();
    let texts = amount_texts(20_000);
    let mut parsed = 0;
    for text in &texts {
        let ok = Amount::parse(text).is_ok();
        assert_eq!(amount.is_valid(&json!(text)), ok, "{text:?}");
        parsed += usize::from(ok);
    }
    assert!(
        parsed > texts.len() / 4 && parsed < texts.len() * 3 / 4,
        "{parsed} of {} parse",
        texts.len()
    );
}

/// Every valid instance of the current and the 1.0.0 contract, with the decoder that reads it.
/// Each receipt also appears in its history, as the fetch client returns it: the committed list
/// for its request, with this receipt in place of the one at its sequence.
fn documents() -> Vec<(String, String, Value)> {
    let current = committed();
    let histories: Vec<Value> = current
        .iter()
        .filter(|(path, _)| path.starts_with("receipts/"))
        .map(|(_, bytes)| json(bytes))
        .collect();
    let mut out = Vec::new();
    for (release, files) in [("current", current.clone()), ("1.0.0", previous())] {
        for (file, decoder, error_path) in instances(&files) {
            if error_path.is_some() {
                continue;
            }
            let value = json(&files[&file]);
            if decoder == "receipt" {
                let mut history = histories
                    .iter()
                    .find(|history| history[0]["request"] == value["request"])
                    .unwrap()
                    .clone();
                let slot = history
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|receipt| receipt["sequence"] == value["sequence"])
                    .unwrap();
                assert_eq!(slot["event"], value["event"], "{release} {file}");
                *slot = value.clone();
                out.push((
                    format!("{release} [{file}]"),
                    "receipts".to_owned(),
                    history,
                ));
            }
            out.push((format!("{release} {file}"), decoder, value));
        }
    }
    out
}

/// Whether serde reads `value` as `decoder`'s type. Records a problem unless the committed
/// schema agrees and, on a rejection, reports an error at `pointer` itself. Branches of a
/// `oneOf` that do not apply add errors of their own elsewhere.
fn rust_reads(
    schema: &jsonschema::Validator,
    decoder: &str,
    value: &Value,
    pointer: &str,
    problems: &mut Vec<String>,
) -> bool {
    let reads = rust_accepts(decoder, &serde_json::to_vec(value).unwrap());
    let evaluation = schema.evaluate(value);
    let at: Vec<String> = evaluation
        .iter_errors()
        .map(|e| e.instance_location.as_str().to_owned())
        .collect();
    if evaluation.flag().valid != reads {
        problems.push(format!(
            "{decoder} {pointer}: serde reads {reads}, schema errors {at:?}"
        ));
    } else if !reads && !at.iter().any(|loc| loc == pointer) {
        problems.push(format!("{decoder} {pointer}: schema errors at {at:?}"));
    }
    reads
}

/// A response for the generated client, the client call it answers, and the JSONPaths where the
/// decoder and the fetch client must fail, or `None`.
struct Probe {
    label: String,
    decoder: String,
    bytes: Vec<u8>,
    /// `[method, ...args]`, or `null` for a lone receipt, which no endpoint returns.
    call: Value,
    error_path: Option<String>,
    fetch_path: Option<String>,
}

impl Probe {
    /// `text` is `original` after one edit, and the fetch client asks for what `original` answers.
    /// It must fail where the decoder fails or, when the decoder reads the text, where the result
    /// first differs from what was asked.
    fn new(
        label: String,
        decoder: &str,
        original: &Value,
        bytes: impl Into<Vec<u8>>,
        error_path: Option<String>,
    ) -> Probe {
        let bytes = bytes.into();
        let call = match decoder {
            "quote" => json!(["getQuote", original["tier"], original["seats"]]),
            "receipts" => json!(["listReceipts", original[0]["request"]]),
            "catalog" => json!(["getCatalog"]),
            "error" => json!(["listReceipts", "req-probe"]),
            _ => Value::Null,
        };
        let fetch_path = match &error_path {
            Some(path) => Some(path.clone()),
            None => unanswered(&serde_json::from_slice(&bytes).unwrap(), &call),
        };
        Probe {
            label,
            decoder: decoder.to_owned(),
            bytes,
            call,
            error_path,
            fetch_path,
        }
    }
}

/// Where a document Rust reads stops answering `call`: a quote for another tier or seat count, or
/// a list that is not a history of the request asked for, as `history_problem` finds.
fn unanswered(value: &Value, call: &Value) -> Option<String> {
    match call[0].as_str()? {
        "getQuote" => ["tier", "seats"]
            .into_iter()
            .zip(1..)
            .find(|(key, i)| value[key] != call[i])
            .map(|(key, _)| format!("$.{key}")),
        "listReceipts" => history_problem(value.as_array()?, &call[1]),
        _ => None,
    }
}

/// The first path where `receipts` stops being a history `src/ledger.rs` could record for
/// `request`, checked in the generated client's order: empty, then per receipt its request,
/// sequence, account, event, status and the settle a correction names.
fn history_problem(receipts: &[Value], request: &Value) -> Option<String> {
    if receipts.is_empty() {
        return Some("$".into());
    }
    let mut events = std::collections::BTreeSet::new();
    let mut settled: Option<&Value> = None;
    for (i, receipt) in receipts.iter().enumerate() {
        let at = |field: &str| Some(format!("$[{i}].{field}"));
        let prior = i.checked_sub(1).map(|p| &receipts[p]);
        if receipt["request"] != *request {
            return at("request");
        }
        let before = prior.map_or(-1, |p| p["sequence"].as_i64().unwrap());
        if receipt["sequence"].as_i64().unwrap() <= before {
            return at("sequence");
        }
        if receipt["account"] != receipts[0]["account"] {
            return at("account");
        }
        let event = receipt["event"].as_str().unwrap();
        let fresh = events.insert(event);
        if (prior.is_none() && receipt["event"] != *request) || !fresh {
            return at("event");
        }
        let next: &[&str] = match prior.map(|p| p["status"].as_str().unwrap()) {
            None => &["held", "denied"],
            Some("held") => &["pending", "settled", "released"],
            Some("pending") => &["settled", "released"],
            Some("settled" | "corrected") => &["corrected"],
            Some(_) => &[],
        };
        let status = receipt["status"].as_str().unwrap();
        if !next.contains(&status) {
            return at("status");
        }
        match status {
            "settled" => settled = Some(receipt),
            "corrected" => {
                let settle = settled.unwrap();
                for key in ["event", "sequence"] {
                    if receipt["corrects"][key] != settle[key] {
                        return at(&format!("corrects.{key}"));
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Runs each probe through the generated decoder and, when it has a call, the fetch client, and
/// records each verdict or path that differs from Rust's.
fn check_client(probes: &[Probe], problems: &mut Vec<String>) {
    let input: Vec<Value> = probes
        .iter()
        .map(|p| match std::str::from_utf8(&p.bytes) {
            Ok(text) => json!({ "decoder": p.decoder, "text": text, "call": p.call }),
            Err(_) => json!({ "decoder": p.decoder, "hex": hex(&p.bytes), "call": p.call }),
        })
        .collect();
    // A file, not a pipe: Node 24.22.3 segfaults in `readFileSync(0)` while a pipe still fills.
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), serde_json::to_vec(&input).unwrap()).unwrap();
    let output = Command::new("node")
        .arg(repo().join("tests/node/differential.mjs"))
        .arg(repo().join(PACKAGE_DIR).join("index.js"))
        .arg(file.path())
        .output()
        .expect("Node 24 runs the generated client");
    assert!(
        output.status.success(),
        "tests/node/differential.mjs failed with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let verdicts: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(verdicts.len(), probes.len());

    for (probe, verdict) in probes.iter().zip(&verdicts) {
        let status = if probe.decoder == "error" { 404 } else { 200 };
        let decoded = json!(probe.error_path);
        let fetched = (!probe.call.is_null())
            .then(|| json!(probe.fetch_path.as_ref().map(|p| format!("{p} {status}"))));
        if let Some(leaked) = verdict.get("leaked") {
            problems.push(format!(
                "{}: Rust hides it, client error repeats {leaked}",
                probe.label
            ));
        }
        if verdict["decoded"] != decoded || verdict.get("fetched").cloned() != fetched {
            problems.push(format!(
                "{}: Rust {decoded} then {fetched:?}, client {verdict}",
                probe.label
            ));
        }
    }
}

fn assert_none(problems: &[String], checked: usize) {
    let (client, schema): (Vec<&String>, Vec<&String>) =
        problems.iter().partition(|p| p.contains(", client "));
    let first = |list: &[&String]| {
        list.iter()
            .take(20)
            .map(|p| p.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(
        problems.is_empty(),
        "{checked} checks: {} schema and {} client problems\n{}\n{}",
        schema.len(),
        client.len(),
        first(&schema),
        first(&client)
    );
}

fn validators() -> BTreeMap<&'static str, jsonschema::Validator> {
    ["receipt", "receipts", "catalog", "quote", "error"]
        .map(|decoder| (decoder, component(decoder)))
        .into()
}

#[test]
fn the_generated_client_reads_exactly_the_amounts_rust_reads_at_every_string() {
    let validators = validators();
    let (mut probes, mut problems) = (Vec::new(), Vec::new());
    let (mut amounts, mut free) = (Vec::new(), Vec::new());
    for (label, decoder, doc) in documents() {
        let schema = &validators[decoder.as_str()];
        let mut positions = Vec::new();
        nodes(&doc, "", "$", &mut positions);
        for (pointer, path, _) in positions.into_iter().filter(|(_, _, v)| v.is_string()) {
            let mut verdicts = Vec::new();
            for text in EDGES {
                let mut changed = doc.clone();
                *changed.pointer_mut(&pointer).unwrap() = json!(text);
                let reads = rust_reads(schema, &decoder, &changed, &pointer, &mut problems);
                verdicts.push(reads);
                probes.push(Probe::new(
                    format!("{label} {path} = {text}"),
                    &decoder,
                    &doc,
                    serde_json::to_string_pretty(&changed).unwrap(),
                    (!reads).then(|| path.clone()),
                ));
            }
            let position = format!("{label} {path}");
            if verdicts == AMOUNT {
                amounts.push(position);
            } else {
                assert!(
                    verdicts.iter().all(|v| *v == verdicts[0]),
                    "{position} is neither an amount nor indifferent to amounts: {verdicts:?}"
                );
                if verdicts[0] {
                    free.push(position);
                }
            }
        }

        // An unknown field is ignored, whatever it holds.
        for text in EDGES {
            let mut changed = doc.clone();
            let root = match &mut changed {
                Value::Array(items) => &mut items[0],
                other => other,
            };
            root.as_object_mut()
                .unwrap()
                .insert("external_reference".into(), json!(text));
            assert!(
                rust_reads(schema, &decoder, &changed, "", &mut problems),
                "{label} {text}"
            );
            probes.push(Probe::new(
                format!("{label} external_reference = {text}"),
                &decoder,
                &doc,
                serde_json::to_string_pretty(&changed).unwrap(),
                None,
            ));
        }
    }

    for position in [
        "current fixtures/settled.json $.balance.wallet",
        "current fixtures/settled.json $.lines[0].unit_price",
        "current receipts/req-settled.json $[0].held.monthly",
        "current catalog.json $.models[0].input",
        "current quotes/usd100x6.json $.price",
        "current fixtures/denied.json $.required",
        "current fixtures/pending.json $.disputed.total",
        "current fixtures/corrected.json $.refunded.wallet",
        "current catalog.json $.plans[5].seat_price",
        "1.0.0 fixtures/settled.json $.lines[2].amount",
        "1.0.0 [fixtures/corrected.json] $[0].balance.monthly",
    ] {
        assert!(
            amounts.iter().any(|a| a == position),
            "{position} is not an amount"
        );
    }
    for position in [
        "current fixtures/settled.json $.request",
        "current receipts/req-settled.json $[1].event",
        "current catalog.json $.models[0].id",
        "1.0.0 fixtures/held.json $.price_version",
    ] {
        assert!(
            free.iter().any(|f| f == position),
            "{position} is not free text"
        );
    }
    // 283 in the current instances, 105 in the 1.0.0 ones and 111 + 111 in the histories of their
    // receipts.
    assert_eq!(amounts.len(), 610);
    check_client(&probes, &mut problems);
    assert_none(&problems, probes.len());
}

#[test]
fn the_generated_client_reads_each_amount_text_as_amount_parse_does() {
    let validators = validators();
    let current = committed();
    let texts = amount_texts(400);
    let (mut probes, mut problems) = (Vec::new(), Vec::new());
    for (file, decoder, pointer, path) in [
        (
            "fixtures/settled.json",
            "receipt",
            "/balance/wallet",
            "$.balance.wallet",
        ),
        (
            "fixtures/settled.json",
            "receipt",
            "/lines/0/unit_price",
            "$.lines[0].unit_price",
        ),
        (
            "receipts/req-settled.json",
            "receipts",
            "/0/held/monthly",
            "$[0].held.monthly",
        ),
        (
            "catalog.json",
            "catalog",
            "/models/0/input",
            "$.models[0].input",
        ),
        ("quotes/usd100x6.json", "quote", "/price", "$.price"),
    ] {
        let doc = json(&current[file]);
        for text in &texts {
            let mut changed = doc.clone();
            *changed.pointer_mut(pointer).unwrap() = json!(text);
            let parsed = Amount::parse(text).is_ok();
            let schema = &validators[decoder];
            let reads = rust_reads(schema, decoder, &changed, pointer, &mut problems);
            assert_eq!(reads, parsed, "{text:?}");
            probes.push(Probe::new(
                format!("{file} {path} = {text:?}"),
                decoder,
                &doc,
                serde_json::to_string_pretty(&changed).unwrap(),
                (!parsed).then(|| path.to_owned()),
            ));
        }
    }
    check_client(&probes, &mut problems);
    assert_none(&problems, probes.len());
}

/// An optional member is absent or holds a value of its type. `null` fails in Rust, the schema and
/// the client alike, at the member's path.
#[test]
fn an_optional_member_is_absent_or_a_value_but_never_null() {
    let validators = validators();
    let openapi = json(&committed()["openapi.json"]);
    let mut optional = Vec::new();
    for (name, schema) in openapi["components"]["schemas"].as_object().unwrap() {
        let required = schema["required"].as_array().cloned().unwrap_or_default();
        for key in schema["properties"]
            .as_object()
            .into_iter()
            .flat_map(|p| p.keys())
        {
            if !required.contains(&json!(key)) {
                optional.push(format!("{name}.{key}"));
            }
        }
    }
    assert_eq!(optional, ["Catalog.burst", "Catalog.plans"]);

    let (mut probes, mut problems) = (Vec::new(), Vec::new());
    let catalog = json(&committed()["catalog.json"]);
    for key in ["burst", "plans"] {
        let mut changed = catalog.clone();
        changed[key] = Value::Null;
        let pointer = format!("/{key}");
        let schema = &validators["catalog"];
        assert!(!rust_reads(
            schema,
            "catalog",
            &changed,
            &pointer,
            &mut problems
        ));
        let text = serde_json::to_string_pretty(&changed).unwrap();
        let path = Some(format!("$.{key}"));
        probes.push(Probe::new(
            format!("{key} null"),
            "catalog",
            &catalog,
            text,
            path,
        ));
        changed.as_object_mut().unwrap().remove(key);
        assert!(rust_reads(schema, "catalog", &changed, "", &mut problems));
        let text = serde_json::to_string_pretty(&changed).unwrap();
        probes.push(Probe::new(
            format!("{key} absent"),
            "catalog",
            &catalog,
            text,
            None,
        ));
    }
    check_client(&probes, &mut problems);
    assert_none(&problems, probes.len());
}

/// Every value in `value`, with its JSON pointer and JSONPath.
fn nodes<'a>(
    value: &'a Value,
    pointer: &str,
    path: &str,
    out: &mut Vec<(String, String, &'a Value)>,
) {
    out.push((pointer.to_owned(), path.to_owned(), value));
    match value {
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                nodes(
                    item,
                    &format!("{pointer}/{i}"),
                    &format!("{path}[{i}]"),
                    out,
                );
            }
        }
        Value::Object(fields) => {
            for (key, field) in fields {
                let token = key.replace('~', "~0").replace('/', "~1");
                nodes(
                    field,
                    &format!("{pointer}/{token}"),
                    &format!("{path}.{key}"),
                    out,
                );
            }
        }
        _ => {}
    }
}

/// A string no instance holds, written in place of the value a probe rewrites.
const MARK: &str = "\u{1}probe\u{1}";

/// `doc` as pretty JSON with `raw` written verbatim as the value at `pointer`.
fn with_raw(doc: &Value, pointer: &str, raw: &str) -> String {
    let mut changed = doc.clone();
    *changed.pointer_mut(pointer).unwrap() = json!(MARK);
    let text = serde_json::to_string_pretty(&changed).unwrap();
    let mark = serde_json::to_string(MARK).unwrap();
    assert_eq!(text.matches(&mark).count(), 1);
    text.replace(&mark, raw)
}

/// `doc` as pretty JSON with the object at `pointer` holding `key` twice, both times with `value`.
fn with_member_twice(doc: &Value, pointer: &str, key: &str, value: &Value) -> String {
    let mut changed = doc.clone();
    let object = changed
        .pointer_mut(pointer)
        .unwrap()
        .as_object_mut()
        .unwrap();
    object.insert(key.to_owned(), value.clone());
    object.insert(MARK.to_owned(), value.clone());
    let text = serde_json::to_string_pretty(&changed).unwrap();
    text.replace(
        &serde_json::to_string(MARK).unwrap(),
        &serde_json::to_string(key).unwrap(),
    )
}

/// `n`, then forms of it that JSON.parse reads as `n` and serde refuses where an integer belongs: a
/// fraction of zero, exponents, and fractions a double rounds away.
fn integer_tokens(n: i64) -> Vec<String> {
    let lossy = match n {
        0 => ["0.0", "0e0", "0E+0", "-0", "1e-400"].map(String::from),
        _ => [
            format!("{n}.0"),
            format!("{n}e0"),
            format!("{n}E+0"),
            format!("{n}.0000000000000001"),
            format!("{}.99999999999999999", n - n.signum()),
        ],
    };
    [vec![n.to_string()], lossy.to_vec()].concat()
}

/// The decoders read each token as serde does at every integer, string and member of every valid
/// instance: integers only as plain digits, no lone surrogate in any text, no member named twice.
/// Each probe also goes through the fetch client, which must fail at the same path.
#[test]
fn the_generated_client_reads_every_token_as_serde_does() {
    let (mut probes, mut problems) = (Vec::new(), Vec::new());
    let mut counts = [0; 3];
    for (label, decoder, doc) in documents() {
        let mut all = Vec::new();
        nodes(&doc, "", "$", &mut all);
        for (pointer, path, value) in all {
            let mut probe = |what: String, text: String, reads: bool| {
                probes.push(Probe::new(
                    format!("{label} {path} {what}"),
                    &decoder,
                    &doc,
                    text,
                    (!reads).then(|| path.clone()),
                ));
            };
            if let Some(n) = value.as_i64() {
                for token in integer_tokens(n) {
                    let text = with_raw(&doc, &pointer, &token);
                    let reads = rust_accepts(&decoder, text.as_bytes());
                    assert_eq!(reads, token == n.to_string(), "{label} {path} = {token}");
                    probe(format!("= {token}"), text, reads);
                }
                // The integers either side, which can break a history's sequence order or the
                // settle a correction names.
                for other in [n - 1, n + 1] {
                    let text = with_raw(&doc, &pointer, &other.to_string());
                    let reads = rust_accepts(&decoder, text.as_bytes());
                    probe(format!("= {other}"), text, reads);
                }
                counts[0] += 1;
            }
            if value.is_string() {
                for raw in [r#""\ud800""#, r#""\udc00x""#, r#""x\ud83d\ude00""#] {
                    let text = with_raw(&doc, &pointer, raw);
                    let reads = rust_accepts(&decoder, text.as_bytes());
                    assert!(!reads || !raw.contains("\\ud800"), "{label} {path} = {raw}");
                    probe(format!("= {raw}"), text, reads);
                }
                counts[1] += 1;
            }
            if let Value::Object(fields) = value {
                for (key, field) in fields {
                    let text = with_member_twice(&doc, &pointer, key, field);
                    assert!(
                        !rust_accepts(&decoder, text.as_bytes()),
                        "{label} {path}.{key} twice"
                    );
                    probes.push(Probe::new(
                        format!("{label} {path}.{key} twice"),
                        &decoder,
                        &doc,
                        text,
                        Some(format!("{path}.{key}")),
                    ));
                    counts[2] += 1;
                }
            }
        }
    }
    // Over the current and 1.0.0 instances, with each receipt also in its history.
    assert_eq!(counts, [377, 1317, 1908]);
    check_client(&probes, &mut problems);
    assert_none(&problems, probes.len());
}

/// Rust's `from_wire` and the client read every body alike, down to members the types ignore and
/// the bytes under the text. An unknown member of any JSON type decodes, nested up to 127 arrays and
/// objects in all. A member named twice, a lone surrogate, a number past the range of a double,
/// deeper nesting, a byte order mark or bytes that are not UTF-8 fail anywhere in the body.
#[test]
fn rust_and_the_client_refuse_the_same_bodies_down_to_the_bytes() {
    let (mut probes, mut problems) = (Vec::new(), Vec::new());
    let nested = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
    let every_type =
        r#"{"a":"é😀\u0000","b":1.5,"c":-1.5e300,"d":[-0,{"e":null}],"f":true,"g":1e-400}"#;
    // `x` is a member the contract does not define, named so that an error repeating it shows. The
    // client's paths show it as `*`.
    let x_name = "x_undeclared_member";
    for (label, decoder, doc) in documents() {
        let (root, at) = if doc.is_array() {
            ("/0", "$[0].*")
        } else {
            ("", "$.*")
        };
        // The arrays and objects around `x`: the document, and a receipt in a list.
        let outer = 1 + root.len() / 2;
        let mut extra = doc.clone();
        let object = extra.pointer_mut(root).unwrap().as_object_mut().unwrap();
        object.insert(x_name.into(), json!(MARK));
        let x = format!("{root}/{x_name}");
        let raw = |text: &str| with_raw(&extra, &x, text).into_bytes();
        // `x` holding a string of these bytes, which need not be UTF-8.
        let string = |bytes: &[u8]| {
            let text = with_raw(&extra, &x, "\"\u{2}\"").into_bytes();
            let at = text.iter().position(|&b| b == 2).unwrap();
            [&text[..at], bytes, &text[at + 1..]].concat()
        };
        let deepest = format!("{at}{}", "[0]".repeat(127 - outer));
        let x_at = Some(at.to_owned());
        let body = Some("$".to_owned());
        for (what, bytes, error_path) in [
            (
                "x twice",
                with_member_twice(&extra, root, x_name, &json!(1)).into_bytes(),
                x_at.clone(),
            ),
            ("x = \"\\ud800\"", raw(r#""\ud800""#), x_at.clone()),
            ("x = -1e400", raw("-1e400"), x_at.clone()),
            (
                "x = 1.7976931348623159e308",
                raw("1.7976931348623159e308"),
                x_at.clone(),
            ),
            (
                "x = 1 and 400 zeros",
                raw(&format!("1{}", "0".repeat(400))),
                x_at.clone(),
            ),
            (
                "x = 17976931348623158079e289",
                raw("17976931348623158079e289"),
                None,
            ),
            (
                "x = 1.7976931348623157e308",
                raw("1.7976931348623157e308"),
                None,
            ),
            ("x 128 deep", raw(&nested(128 - outer)), Some(deepest)),
            ("x 127 deep", raw(&nested(127 - outer)), None),
            ("x of every type", raw(every_type), None),
            ("x = raw é😀", string("é😀".as_bytes()), None),
            ("x = byte ff", string(&[0xff]), body.clone()),
            ("x = overlong /", string(&[0xc0, 0xaf]), body.clone()),
            (
                "x = encoded surrogate",
                string(&[0xed, 0xa0, 0x80]),
                body.clone(),
            ),
            ("x = cut é", string(&[0xc3]), body.clone()),
            (
                "byte order mark",
                [&[0xef, 0xbb, 0xbf][..], &raw("1")].concat(),
                body.clone(),
            ),
        ] {
            let reads = rust_accepts(&decoder, &bytes);
            assert_eq!(reads, error_path.is_none(), "{label} {what}");
            probes.push(Probe::new(
                format!("{label} {what}"),
                &decoder,
                &doc,
                bytes,
                error_path,
            ));
        }
    }
    check_client(&probes, &mut problems);
    assert_none(&problems, probes.len());
}
