//! Public projection of the Sentinel items source.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::sources::{clean_display, MAX_TEXT_BYTES};

const MAX_ITEMS: usize = 200;

#[derive(Default, Serialize)]
pub struct Items {
    items: Vec<Item>,
}

#[derive(Deserialize)]
struct ItemRecord {
    id: String,
    kind: String,
    severity: Severity,
    label: String,
    value: Reading,
    feedback: Option<Feedback>,
    evidence_ids: Vec<String>,
    first_seen: u64,
    last_seen: u64,
    explanation: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Severity {
    Warning,
    Critical,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Reading {
    Number(u64),
    Unknown(Unknown),
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Unknown {
    Unknown,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Feedback {
    Resolved,
    Wrong,
}

#[derive(Serialize)]
struct Item {
    id: String,
    kind: String,
    severity: Severity,
    label: String,
    reading: Option<u64>,
    state: &'static str,
    evidence_ids: Vec<String>,
    first_seen: u64,
    last_seen: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    explanation: Option<String>,
}

impl Items {
    pub fn parse(value: Value) -> Option<Self> {
        let Value::Array(rows) = value else {
            return None;
        };
        let items = rows
            .into_iter()
            .filter_map(|row| serde_json::from_value::<ItemRecord>(row).ok())
            .take(MAX_ITEMS)
            .map(Item::from)
            .collect();
        Some(Self { items })
    }
}

impl From<ItemRecord> for Item {
    fn from(row: ItemRecord) -> Self {
        Self {
            id: display(&row.id),
            kind: display(&row.kind),
            severity: row.severity,
            label: display(&row.label),
            reading: match row.value {
                Reading::Number(value) => Some(value),
                Reading::Unknown(_) => None,
            },
            state: match row.feedback {
                Some(Feedback::Resolved) => "resolved",
                Some(Feedback::Wrong) => "wrong",
                None => "open",
            },
            evidence_ids: row.evidence_ids.iter().map(|id| display(id)).collect(),
            first_seen: row.first_seen,
            last_seen: row.last_seen,
            explanation: row.explanation.as_deref().map(display),
        }
    }
}

fn display(text: &str) -> String {
    let mut clean = clean_display(text, MAX_TEXT_BYTES);
    clean.truncate(clean.floor_char_boundary(MAX_TEXT_BYTES));
    clean
}
