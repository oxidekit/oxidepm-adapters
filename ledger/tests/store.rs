mod common;

use common::row;
use oxidepm_adapter_ledger::{Row, RowState};
use serde_json::json;

#[test]
fn row_validation_checks_id_weight_and_steps() {
    assert!(row("job-1", u32::MAX, 10, RowState::Done)
        .validate()
        .is_ok());
    for invalid in [
        row("job-1", 1, 11, RowState::Running),
        row("job-1", 0, 1, RowState::Open),
        row("job/1", 1, 1, RowState::Running),
    ] {
        assert!(invalid.validate().is_err(), "{invalid:?}");
    }
}

#[test]
fn row_json_requires_known_fields_and_states() {
    let value = serde_json::to_value(row("job", 1, 1, RowState::Running)).unwrap();
    let mut invalid = value.clone();
    invalid["unknown"] = json!(true);
    assert!(serde_json::from_value::<Row>(invalid).is_err());
    let mut invalid = value.clone();
    invalid.as_object_mut().unwrap().remove("evidence");
    assert!(serde_json::from_value::<Row>(invalid).is_err());
    let mut invalid = value;
    invalid["state"] = json!("pending");
    assert!(serde_json::from_value::<Row>(invalid).is_err());
}
