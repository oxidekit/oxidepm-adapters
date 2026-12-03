//! Builds a bundle from sentinel items or from loose fields, scrubbing and bounding everything.

use std::collections::BTreeMap;

use oxidepm_adapter_sentinel::delta::{self, Feedback, Reading, Subject};
use oxidepm_adapter_sentinel::store::Record;
use serde::{de::DeserializeOwned, Deserialize};
use sha2::{Digest, Sha256};

use crate::model::{
    hex, token_ok, Bundle, Facts, Item, Machine, Severity, Transition, Verdict, Verdicts,
    MAX_BUNDLE_BYTES, MAX_ENUM, MAX_EVIDENCE_IDS, MAX_FACTS, MAX_HISTORY, MAX_ITEMS, MAX_KEY,
    MAX_TOKEN, SCHEMA_VERSION,
};

#[derive(Deserialize)]
#[serde(untagged)]
enum SentInput<T> {
    Relayed { result: Vec<T> },
    Direct(Vec<T>),
}

/// Read the result of the Sentinel sent command or its extracted array.
pub fn sent_records<T: DeserializeOwned>(input: &str) -> Result<Vec<T>, serde_json::Error> {
    let records = match serde_json::from_str(input)? {
        SentInput::Relayed { result } | SentInput::Direct(result) => result,
    };
    Ok(records)
}

/// Input for one item. Strings here may be hostile; the builder reduces each to a token.
#[derive(Clone, Debug)]
pub struct RawItem {
    pub id: String,
    pub kind: String,
    pub app: String,
    pub severity: Severity,
    pub transition: Option<Transition>,
    pub first_seen: u64,
    pub last_seen: u64,
    pub numbers: Vec<(String, u64)>,
    pub enums: Vec<(String, String)>,
    pub ages: Vec<(String, u64)>,
    pub evidence_ids: Vec<String>,
}

impl RawItem {
    /// Take the structured parts of a sentinel item. Times are milliseconds on input.
    /// The free-text detail is never copied; only a reading and ages are kept.
    pub fn from_sentinel(item: &delta::Item, transition: Option<delta::Transition>) -> Self {
        let app = match &item.key.subject {
            Subject::App(id) => format!("app:{id}"),
            Subject::Host(name) => name.clone(),
        };
        let mut numbers = Vec::new();
        let mut enums = Vec::new();
        match item.sample.value {
            Reading::Value(value) => numbers.push(("value".to_owned(), value)),
            Reading::Unknown => enums.push(("reading".to_owned(), "unknown".to_owned())),
        }
        let open = item.last_seen.saturating_sub(item.first_seen) / 1000;
        Self {
            id: item.id.clone(),
            kind: item.key.kind.clone(),
            app,
            severity: match item.sample.severity {
                delta::Severity::Warning => Severity::Warning,
                delta::Severity::Critical => Severity::Critical,
            },
            transition: transition.map(|t| match t {
                delta::Transition::New => Transition::New,
                delta::Transition::Worsening => Transition::Worsening,
                delta::Transition::Resolved => Transition::Resolved,
            }),
            first_seen: item.first_seen,
            last_seen: item.last_seen,
            numbers,
            enums,
            ages: vec![("open_secs".to_owned(), open)],
            evidence_ids: item.sample.evidence_ids.clone(),
        }
    }

    pub fn from_record(record: &Record) -> Self {
        Self::from_sentinel(&record.alert.item, Some(record.alert.transition))
    }
}

#[derive(Default)]
pub struct Builder {
    items: Vec<RawItem>,
    machine: Machine,
    history: Vec<(String, Verdict, u64)>,
}

impl Builder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn item(&mut self, item: RawItem) -> &mut Self {
        self.items.push(item);
        self
    }

    pub fn machine(&mut self, machine: Machine) -> &mut Self {
        self.machine = machine;
        self
    }

    pub fn verdict(&mut self, item_id: &str, feedback: Feedback, at: u64) -> &mut Self {
        let verdict = match feedback {
            Feedback::Resolved => Verdict::Resolved,
            Feedback::Wrong => Verdict::Wrong,
        };
        self.history.push((item_id.to_owned(), verdict, at));
        self
    }

    /// Build a bundle within the size cap. Items go in by severity, then newest first.
    pub fn build(&self, created: u64) -> Bundle {
        let mut scrubbed = 0u32;
        let mut truncated = false;
        let mut items: Vec<Item> = self
            .items
            .iter()
            .map(|raw| scrub_item(raw, &mut scrubbed, &mut truncated))
            .collect();
        items.sort_by(|a, b| {
            b.severity
                .cmp(&a.severity)
                .then(b.last_seen.cmp(&a.last_seen))
                .then(a.id.cmp(&b.id))
        });
        items.dedup_by(|b, a| a.id == b.id);
        let mut machine = self.machine.clone();
        for pct in [&mut machine.mem_used_pct, &mut machine.swap_used_pct] {
            *pct = pct.map(|v| v.min(100));
        }
        let mut history: Vec<Verdicts> = self
            .history
            .iter()
            .rev()
            .take(MAX_HISTORY)
            .map(|(id, verdict, at)| Verdicts {
                item_id: label(id, &mut scrubbed),
                verdict: *verdict,
                at: *at,
            })
            .collect();
        if self.history.len() > MAX_HISTORY {
            truncated = true;
        }
        history.reverse();

        let total = items.len();
        let mut bundle = Bundle {
            schema_version: SCHEMA_VERSION,
            bundle_id: String::new(),
            created,
            truncated,
            dropped_items: 0,
            scrubbed,
            items: Vec::new(),
            machine,
            history,
        };
        for item in items.into_iter().take(MAX_ITEMS) {
            bundle.items.push(item);
            if bundle.to_bytes().len() > MAX_BUNDLE_BYTES - 64 {
                bundle.items.pop();
                break;
            }
        }
        let dropped = total - bundle.items.len();
        if dropped > 0 {
            bundle.truncated = true;
            bundle.dropped_items = u32::try_from(dropped).unwrap_or(u32::MAX);
        }
        bundle.bundle_id = bundle.compute_id();
        bundle
    }
}

fn digest_label(text: &str) -> String {
    format!("h-{}", hex(&Sha256::digest(text.as_bytes())[..8]))
}

/// The bundle token for a sentinel id or label.
pub fn bundle_token(text: &str) -> String {
    if token_ok(text, MAX_TOKEN, false) {
        text.to_owned()
    } else {
        digest_label(text)
    }
}

/// A token as is when it fits the character set and length, otherwise a stable hashed label.
fn label(text: &str, scrubbed: &mut u32) -> String {
    let token = bundle_token(text);
    if token != text {
        *scrubbed += 1;
    }
    token
}

fn scrub_map<V, T>(
    pairs: &[(String, V)],
    scrubbed: &mut u32,
    truncated: &mut bool,
    mut value: impl FnMut(&V, &mut u32) -> T,
) -> BTreeMap<String, T> {
    let mut out = BTreeMap::new();
    for (key, val) in pairs {
        if !token_ok(key, MAX_KEY, true) {
            *scrubbed += 1;
            continue;
        }
        if out.len() >= MAX_FACTS && !out.contains_key(key) {
            *truncated = true;
            continue;
        }
        out.insert(key.clone(), value(val, scrubbed));
    }
    out
}

fn scrub_item(raw: &RawItem, scrubbed: &mut u32, truncated: &mut bool) -> Item {
    let facts = Facts {
        numbers: scrub_map(&raw.numbers, scrubbed, truncated, |v, _| *v),
        enums: scrub_map(&raw.enums, scrubbed, truncated, |v: &String, scrubbed| {
            if token_ok(v, MAX_ENUM, true) {
                v.clone()
            } else {
                *scrubbed += 1;
                "other".to_owned()
            }
        }),
        ages: scrub_map(&raw.ages, scrubbed, truncated, |v, _| *v),
    };
    if raw.evidence_ids.len() > MAX_EVIDENCE_IDS {
        *truncated = true;
    }
    Item {
        id: label(&raw.id, scrubbed),
        kind: label(&raw.kind, scrubbed),
        app: label(&raw.app, scrubbed),
        severity: raw.severity,
        transition: raw.transition,
        first_seen: raw.first_seen,
        last_seen: raw.last_seen,
        facts,
        evidence_ids: raw
            .evidence_ids
            .iter()
            .take(MAX_EVIDENCE_IDS)
            .map(|id| label(id, scrubbed))
            .collect(),
    }
}
