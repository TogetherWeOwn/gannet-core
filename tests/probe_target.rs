use std::path::Path;

#[test]
fn synthetic_fixture_is_present() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/probe/synthetic.json");
    let body = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("missing {}: {e}", path.display()));
    assert!(
        body.contains("\"synthetic\": true"),
        "fixture is not synthetic"
    );
}
