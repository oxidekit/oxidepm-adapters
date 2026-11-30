use oxidepm_adapter_ledger::{Row, RowState};

pub fn row(id: &str, weight: u32, steps: u8, state: RowState) -> Row {
    Row {
        id: id.into(),
        title: String::from("Build the test fixture"),
        group: String::from("Release"),
        stage: String::from("Build"),
        weight,
        steps,
        state,
        detail_public: String::new(),
        detail_private: String::new(),
        locked: false,
        updated_by: String::from("operator"),
        updated_at: 1,
        depends_on: Vec::new(),
        evidence: Vec::new(),
        feeder: None,
        last_moved: None,
    }
}
