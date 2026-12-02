use std::io;

use serde::{Deserialize, Serialize};

use crate::evidence::Evidence;

pub(crate) const MAX_ROW_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RowState {
    Open,
    Running,
    Done,
}

impl RowState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Running => "running",
            Self::Done => "done",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    pub id: String,
    pub title: String,
    pub group: String,
    pub stage: String,
    pub weight: u32,
    pub steps: u8,
    pub state: RowState,
    pub detail_public: String,
    pub detail_private: String,
    pub locked: bool,
    pub updated_by: String,
    pub updated_at: u64,
    pub depends_on: Vec<String>,
    pub evidence: Vec<Evidence>,
    pub feeder: Option<String>,
    pub last_moved: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_after_days: Option<u32>,
}

impl Row {
    pub(crate) fn progress(&self) -> (u32, u8) {
        if self.state == RowState::Done {
            (1, 10)
        } else {
            (self.weight, self.steps.min(10))
        }
    }

    pub fn validate(&self) -> io::Result<()> {
        check_id(&self.id)?;
        for dependency in &self.depends_on {
            check_id(dependency)?;
        }
        if self.title.is_empty() {
            return Err(invalid_input("row title must not be empty"));
        }
        if self.weight == 0 || self.steps > 10 {
            return Err(invalid_input(
                "row weight must be positive and steps must be 0 to 10",
            ));
        }
        if self.stale_after_days == Some(0) {
            return Err(invalid_input("stale_after_days must be positive"));
        }
        if serde_json::to_vec(self)?.len() > MAX_ROW_BYTES {
            return Err(invalid_input("encoded row exceeds 64 KiB"));
        }
        Ok(())
    }
}

pub fn check_id(id: &str) -> io::Result<()> {
    let mut bytes = id.bytes();
    if id.len() <= 64
        && bytes.next().is_some_and(|b| b.is_ascii_alphanumeric())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Ok(());
    }
    Err(invalid_input(
        "names and row IDs must be 1 to 64 ASCII letters, digits, hyphens or underscores, starting with a letter or digit",
    ))
}

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Rounded whole percent. A completed row contributes one unit. An open or running row
/// contributes its weight in tenths of a unit for each completed step.
pub fn percent<'a>(finished_rows: u64, rows: impl IntoIterator<Item = &'a Row>) -> u8 {
    let mut total = u128::from(finished_rows);
    let mut completed_tenths = total * 10;
    for row in rows {
        let (weight, steps) = row.progress();
        let weight = u128::from(weight);
        total += weight;
        completed_tenths += weight * u128::from(steps);
    }
    if total == 0 {
        return 0;
    }
    ((completed_tenths * 10 + total / 2) / total).min(100) as u8
}
