use std::collections::BTreeMap;
use std::fmt::Write;

use oxidepm_adapter_explainer::{bundle_token, Machine};
use oxidepm_adapter_sentinel::delta::{Feedback, Severity, Subject, Transition};
use oxidepm_adapter_sentinel::store::Record;
use serde::Serialize;

use crate::verbs::SentinelItem;

const LABEL: &str = "computed from sentinel data, no model";
const HOUR_MS: u64 = 3_600_000;
const MAX_HOURS: u64 = 30 * 24;

#[derive(Serialize)]
struct AppCount {
    app: String,
    open: usize,
}

#[derive(Serialize)]
pub(crate) struct Digest {
    label: &'static str,
    generated_at: u64,
    since_hours: u64,
    by_severity: BTreeMap<&'static str, usize>,
    by_kind: BTreeMap<String, usize>,
    feedback: BTreeMap<&'static str, usize>,
    transitions: BTreeMap<&'static str, usize>,
    top_apps: Vec<AppCount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    machine: Option<Machine>,
}

pub(crate) fn hours(input: &str) -> Option<u64> {
    let (number, scale) = if let Some(number) = input.strip_suffix('h') {
        (number, 1)
    } else {
        (input.strip_suffix('d')?, 24)
    };
    if !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let hours = number.parse::<u64>().ok()?.checked_mul(scale)?;
    (1..=MAX_HOURS).contains(&hours).then_some(hours)
}

impl Digest {
    pub(crate) fn new(
        items: &[SentinelItem],
        sent: &[Record],
        machine: Option<Machine>,
        now: u64,
        since_hours: u64,
    ) -> Self {
        let mut by_severity = BTreeMap::from([("critical", 0), ("warning", 0)]);
        let mut by_kind = BTreeMap::new();
        let mut feedback = BTreeMap::from([("open", 0), ("resolved", 0), ("wrong", 0)]);
        let mut top_apps = BTreeMap::new();
        for entry in items {
            let severity = match entry.item.sample.severity {
                Severity::Warning => "warning",
                Severity::Critical => "critical",
            };
            *by_severity.entry(severity).or_default() += 1;
            *by_kind
                .entry(bundle_token(&entry.item.key.kind))
                .or_default() += 1;
            let state = match entry.feedback {
                None => "open",
                Some(Feedback::Resolved) => "resolved",
                Some(Feedback::Wrong) => "wrong",
            };
            *feedback.entry(state).or_default() += 1;
            if entry.feedback.is_none() {
                if let Subject::App(id) = entry.item.key.subject {
                    let label = bundle_token(&format!("app:{id}"));
                    *top_apps.entry(label).or_default() += 1;
                }
            }
        }
        let mut top_apps: Vec<_> = top_apps
            .into_iter()
            .map(|(app, open)| AppCount { app, open })
            .collect();
        top_apps.sort_unstable_by(|a, b| b.open.cmp(&a.open).then(a.app.cmp(&b.app)));
        top_apps.truncate(5);

        let start = now.saturating_sub(since_hours * HOUR_MS);
        let mut transitions = BTreeMap::from([("new", 0), ("resolved", 0), ("worsening", 0)]);
        for record in sent
            .iter()
            .filter(|record| (start..=now).contains(&record.at))
        {
            let key = match record.alert.transition {
                Transition::New => "new",
                Transition::Worsening => "worsening",
                Transition::Resolved => "resolved",
            };
            *transitions.entry(key).or_default() += 1;
        }

        Self {
            label: LABEL,
            generated_at: now,
            since_hours,
            by_severity,
            by_kind,
            feedback,
            transitions,
            top_apps,
            machine,
        }
    }

    pub(crate) fn render(&self) -> String {
        let mut text = format!(
            "Daily digest\n{}\nGenerated at {} ms since the Unix epoch\nSentinel transitions in the past {} h\n",
            self.label, self.generated_at, self.since_hours,
        );
        row(&mut text, "Severity", self.by_severity.iter());
        row(&mut text, "Kinds", self.by_kind.iter());
        row(&mut text, "Items", self.feedback.iter());
        row(&mut text, "Transitions", self.transitions.iter());
        row(
            &mut text,
            "Apps with the most open items",
            self.top_apps.iter().map(|entry| (&entry.app, &entry.open)),
        );
        if let Some(machine) = &self.machine {
            row(
                &mut text,
                "Machine",
                [
                    ("load (hundredths)", machine.load_centi),
                    ("memory used (%)", machine.mem_used_pct),
                    ("swap used (%)", machine.swap_used_pct),
                    ("disk free (MiB)", machine.disk_free_mib),
                ]
                .into_iter()
                .filter_map(|(name, value)| value.map(|value| (name, value))),
            );
        }
        text
    }
}

fn row<K: std::fmt::Display, N: std::fmt::Display>(
    text: &mut String,
    name: &str,
    counts: impl Iterator<Item = (K, N)>,
) {
    let entries = counts
        .map(|(key, value)| format!("{key} {value}"))
        .collect::<Vec<_>>()
        .join(", ");
    let entries = if entries.is_empty() { "none" } else { &entries };
    writeln!(text, "{name}: {entries}").expect("write to string");
}
