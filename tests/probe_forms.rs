#[test]
fn outcome_form_keeps_evidence_wording() {
    let form = include_str!("../.github/ISSUE_TEMPLATE/outcome.yml");
    assert!(
        form.contains("The check that would show this outcome is met."),
        "outcome.yml evidence wording changed"
    );
}
