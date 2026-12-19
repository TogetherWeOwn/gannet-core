use super::decode_receipt;
use serde_json::{Value, json};

// Stored T9 settlements from 849d617. The snapshot has no runtime line.
fn examples() -> [Value; 3] {
    serde_json::from_str(include_str!("../../test/t9-receipts.json")).unwrap()
}

#[test]
fn shared_reads_preserve_only_the_receipt_and_its_computer_fee() {
    for expected in examples() {
        let mut stored = expected.clone();
        stored["private_note"] = json!("never forward");
        stored["balance"]["private_note"] = json!("never forward");
        let read = decode_receipt(&stored.to_string()).unwrap();
        assert_eq!(serde_json::to_value(read).unwrap(), expected);
    }
}

#[test]
fn reject_ambiguous_misplaced_or_unexplained_fees() {
    let [ordinary, start, day] = examples();
    for invalid in [
        Value::Null,
        json!({}),
        json!({"start": 0.15}),
        json!({"start":"0.15"}),
        json!({"start":"0.150000000001"}),
        json!({"start":"0.150000000000","note":"internal"}),
        json!({"start":"0.150000000000","snapshot_day":"0.080000000000"}),
        json!({"snapshot_day":"0.150000000000"}),
        json!({"other":"0.150000000000"}),
    ] {
        let mut bad = start.clone();
        bad["computer_fee"] = invalid;
        assert!(decode_receipt(&bad.to_string()).is_err());
    }
    let mut missing = day.clone();
    missing.as_object_mut().unwrap().remove("computer_fee");
    let mut swapped = day;
    swapped["computer_fee"] = json!({"start":"0.080000000000"});
    let mut zero = ordinary;
    zero["computer_fee"] = json!({"start":"0.000000000000"});
    let mut monthly = start.clone();
    monthly["charged"]["monthly"] = json!("0.150027777777");
    monthly["charged"]["wallet"] = json!("0.000000000000");
    let mut wrong_item = start.clone();
    wrong_item["item"] = json!({"kind":"model","model":"deepseek-v4.1-flash-1214"});
    let mut opening = start;
    opening["status"] = json!("held");
    opening["held"] = opening["charged"].clone();
    for bad in [missing, swapped, zero, monthly, wrong_item, opening] {
        assert!(decode_receipt(&bad.to_string()).is_err());
    }
}
