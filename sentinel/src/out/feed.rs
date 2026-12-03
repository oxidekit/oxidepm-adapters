//! The current open items and a summary for command-module widgets.

use std::cmp::Reverse;
use std::fmt::Write as _;

use serde::Serialize;

use super::ItemFields;
use crate::delta::{Engine, Severity};
use crate::explain_attach::{Explanation, Explanations};

#[derive(Clone, Copy, Serialize, Default)]
struct Counts {
    critical: usize,
    warning: usize,
}

#[derive(Serialize)]
pub(super) struct Entry<'a> {
    id: String,
    kind: String,
    severity: Severity,
    app: String,
    age_secs: u64,
    evidence: Vec<String>,
    #[serde(skip)]
    explanation: Option<&'a Explanation>,
}

#[derive(Serialize)]
pub(super) struct Snapshot<T> {
    schema: u8,
    generated_at: u64,
    counts: Counts,
    unresolved: usize,
    items: T,
    dropped_by_rate: u64,
}

impl<'a> Snapshot<Vec<Entry<'a>>> {
    pub fn new(
        engine: &Engine,
        explanations: &'a Explanations,
        now: u64,
        top_items: usize,
        dropped_by_rate: u64,
    ) -> Self {
        let mut counts = Counts::default();
        let mut open: Vec<_> = engine
            .items()
            .filter_map(|(item, feedback)| feedback.is_none().then_some(item))
            .inspect(|item| match item.sample.severity {
                Severity::Critical => counts.critical += 1,
                Severity::Warning => counts.warning += 1,
            })
            .collect();
        open.sort_unstable_by_key(|item| {
            (Reverse(item.sample.severity), item.first_seen, &item.id)
        });
        let unresolved = open.len();
        let items = open
            .into_iter()
            .take(top_items)
            .map(|item| {
                let fields = ItemFields::new(item);
                Entry {
                    id: fields.id,
                    kind: fields.kind,
                    severity: item.sample.severity,
                    app: fields.app,
                    age_secs: now.saturating_sub(item.first_seen) / 1_000,
                    evidence: fields.evidence,
                    explanation: explanations.get(item),
                }
            })
            .collect();

        Self {
            schema: 1,
            generated_at: now,
            counts,
            unresolved,
            items,
            dropped_by_rate,
        }
    }

    pub fn feed(&self) -> Feed<'_> {
        let (text, class, mut tooltip) = if self.unresolved == 0 {
            ("ok".into(), "ok", "No open Sentinel items".into())
        } else {
            let class = if self.counts.critical != 0 {
                "critical"
            } else {
                "warning"
            };
            (
                format!("{} !", self.unresolved),
                class,
                format!(
                    "{} critical, {} warning",
                    self.counts.critical, self.counts.warning
                ),
            )
        };
        for item in &self.items {
            let severity = match item.severity {
                Severity::Warning => "warning",
                Severity::Critical => "critical",
            };
            write!(
                tooltip,
                "\n{severity} {} · {} · {}s",
                item.kind, item.app, item.age_secs
            )
            .expect("write to string");
        }
        Feed {
            snapshot: Snapshot {
                schema: self.schema,
                generated_at: self.generated_at,
                counts: self.counts,
                unresolved: self.unresolved,
                items: self
                    .items
                    .iter()
                    .map(|item| FeedEntry {
                        item,
                        explanation: item.explanation,
                    })
                    .collect(),
                dropped_by_rate: self.dropped_by_rate,
            },
            text,
            tooltip,
            class,
        }
    }
}

#[derive(Serialize)]
struct FeedEntry<'a> {
    #[serde(flatten)]
    item: &'a Entry<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    explanation: Option<&'a Explanation>,
}

#[derive(Serialize)]
pub(super) struct Feed<'a> {
    #[serde(flatten)]
    snapshot: Snapshot<Vec<FeedEntry<'a>>>,
    text: String,
    tooltip: String,
    class: &'static str,
}
