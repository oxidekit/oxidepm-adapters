//! Validate explainer records and keep their follow-ups separate from alert state.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};

use crate::delta::{Item, Severity};
use crate::out::{atomic_json, open_private};

const MAX_INPUT_BYTES: usize = 8 * 1024;
const MAX_ENTRIES: usize = 256;
const MAX_STORE_BYTES: u64 = 2 * 1024 * 1024;
const FILE: &str = "explanations.json";
const STAGING: &str = ".explanations.json.tmp";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExplanationInput {
    explanation_id: String,
    bundle_id: String,
    #[serde(rename = "created")]
    _created: u64,
    answer: Answer,
    #[serde(rename = "label")]
    _label: ExplainerLabel,
    #[serde(rename = "tokens")]
    _tokens: Tokens,
}

// This is the wire marker from `explain show`. The display label is set by Sentinel.
#[derive(Deserialize)]
enum ExplainerLabel {
    #[serde(rename = "model suggestion, unverified")]
    Unverified,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tokens {
    #[serde(rename = "input", deserialize_with = "Deserialize::deserialize")]
    _input: Option<u64>,
    #[serde(rename = "output", deserialize_with = "Deserialize::deserialize")]
    _output: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    #[serde(rename = "severity")]
    _severity: Severity,
    summary: String,
    evidence_ids: Vec<String>,
    confidence: f64,
    suggested_next_check: String,
    #[serde(rename = "recipient")]
    _recipient: Recipient,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Recipient {
    Operator,
    Lane,
    Team,
}

#[derive(Deserialize, Serialize)]
enum Label {
    #[serde(rename = "Model suggestion, unverified.")]
    Unverified,
}

impl Label {
    fn as_str(&self) -> &'static str {
        "Model suggestion, unverified."
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Explanation {
    label: Label,
    summary: String,
    confidence: f64,
    evidence_ids: Vec<String>,
    next_check: String,
    explanation_id: String,
    attached_at: u64,
}

impl Explanation {
    pub(crate) fn parse(input: &str, item: &Item, now: u64) -> Result<Self, &'static str> {
        if input.len() > MAX_INPUT_BYTES {
            return Err("the record exceeds 8 KiB");
        }
        let input: ExplanationInput =
            serde_json::from_str(input).map_err(|_| "expected a complete explainer record")?;
        if !hashed_id(&input.explanation_id, "e-") || !hashed_id(&input.bundle_id, "b-") {
            return Err("invalid explanation or bundle ID");
        }
        let Answer {
            summary,
            confidence,
            evidence_ids,
            suggested_next_check,
            ..
        } = input.answer;
        if !valid_text(&summary, 300) || !valid_text(&suggested_next_check, 200) {
            return Err("invalid summary or next check");
        }
        if !confidence.is_finite() || !(0.0..=1.0).contains(&confidence) {
            return Err("confidence must be between 0 and 1");
        }
        if !(1..=16).contains(&evidence_ids.len())
            || evidence_ids.iter().enumerate().any(|(index, id)| {
                !valid_evidence_id(id)
                    || !item.sample.evidence_ids.contains(id)
                    || evidence_ids[..index].contains(id)
            })
        {
            return Err("expected 1 to 16 distinct evidence IDs from the item");
        }
        Ok(Self {
            label: Label::Unverified,
            summary: escape_markup(&summary),
            confidence,
            evidence_ids,
            next_check: escape_markup(&suggested_next_check),
            explanation_id: input.explanation_id,
            attached_at: now,
        })
    }

    fn valid_stored(&self) -> bool {
        valid_text(&self.summary, 1_500)
            && valid_text(&self.next_check, 1_000)
            && !self.summary.contains(['<', '>'])
            && !self.next_check.contains(['<', '>'])
            && hashed_id(&self.explanation_id, "e-")
            && (0.0..=1.0).contains(&self.confidence)
            && (1..=16).contains(&self.evidence_ids.len())
            && self.evidence_ids.iter().all(|id| valid_evidence_id(id))
    }
}

impl fmt::Display for Explanation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} Next check: {} (confidence {}, evidence {})",
            self.label.as_str(),
            self.summary,
            self.next_check,
            self.confidence,
            self.evidence_ids.join(", ")
        )
    }
}

fn hashed_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|hex| {
        hex.len() == 16
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

fn valid_evidence_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

fn valid_text(text: &str, max_chars: usize) -> bool {
    !text.is_empty()
        && text.chars().count() <= max_chars
        && !text.chars().any(|ch| {
            ch.is_control()
                || matches!(
                    ch,
                    '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                        | '\u{2060}'..='\u{2069}' | '\u{feff}'
                )
        })
}

fn escape_markup(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Attachment {
    explanation: Explanation,
    first_seen: u64,
    order: u64,
    replaced: u64,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct Explanations(BTreeMap<String, Attachment>);

impl Explanations {
    pub(crate) fn load(state: &Path) -> io::Result<Self> {
        Self::read(&File::open(state)?)
    }

    fn read(dir: &File) -> io::Result<Self> {
        let file = match open_private(dir, FILE, OFlags::RDONLY) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take(MAX_STORE_BYTES + 1).read_to_end(&mut bytes)?;
        let invalid =
            || io::Error::new(io::ErrorKind::InvalidData, "invalid Sentinel explanations");
        if bytes.len() as u64 > MAX_STORE_BYTES {
            return Err(invalid());
        }
        let stored: Self = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if stored.0.len() > MAX_ENTRIES
            || !stored
                .0
                .values()
                .all(|entry| entry.explanation.valid_stored())
        {
            return Err(invalid());
        }
        Ok(stored)
    }

    pub(crate) fn get(&self, item: &Item) -> Option<&Explanation> {
        self.0
            .get(&item.id)
            .filter(|entry| entry.first_seen == item.first_seen)
            .map(|entry| &entry.explanation)
    }

    pub(crate) fn replace(
        state: &Path,
        id: &str,
        first_seen: u64,
        explanation: Explanation,
    ) -> io::Result<Self> {
        let dir = File::open(state)?;
        let mut next = Self::read(&dir)?;
        let order = next
            .0
            .values()
            .map(|entry| entry.order)
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Sentinel explanation order exhausted"))?;
        let replaced = next
            .0
            .get(id)
            .map_or(0, |entry| entry.replaced.saturating_add(1));
        next.0.insert(
            id.to_owned(),
            Attachment {
                explanation,
                first_seen,
                order,
                replaced,
            },
        );
        if next.0.len() > MAX_ENTRIES {
            let oldest = next
                .0
                .iter()
                .min_by_key(|(_, entry)| entry.order)
                .expect("explanation store exceeds capacity")
                .0
                .clone();
            next.0.remove(&oldest);
        }
        atomic_json(dir, STAGING, FILE, &next)?;
        Ok(next)
    }
}

pub enum AttachError {
    UnknownItem,
    InvalidInput(&'static str),
    State(io::Error),
}
