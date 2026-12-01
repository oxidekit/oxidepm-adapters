//! Strict validation of a model answer. Anything that does not fit is dropped.

use std::collections::BTreeSet;
use std::fmt;

use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::model::{Bundle, Severity};

pub const MAX_SUMMARY: usize = 300;
pub const MAX_NEXT_CHECK: usize = 200;
pub const MAX_ANSWER_EVIDENCE: usize = 16;

const KEYS: [&str; 6] = [
    "severity",
    "summary",
    "evidence_ids",
    "confidence",
    "suggested_next_check",
    "recipient",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Recipient {
    Operator,
    Lane,
    Team,
}

/// A validated answer. It holds text for a person and is never an instruction.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    pub severity: Severity,
    pub summary: String,
    pub evidence_ids: Vec<String>,
    pub confidence: f64,
    pub suggested_next_check: String,
    pub recipient: Recipient,
}

/// Why an answer was dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reject {
    NotJson,
    ExtraText,
    UnknownField,
    BadValue,
    UnknownEvidenceId,
    NoEvidence,
    TooLong,
    CommandLike,
}

impl Reject {
    pub const ALL: [Reject; 8] = [
        Self::NotJson,
        Self::ExtraText,
        Self::UnknownField,
        Self::BadValue,
        Self::UnknownEvidenceId,
        Self::NoEvidence,
        Self::TooLong,
        Self::CommandLike,
    ];

    pub fn code(&self) -> &'static str {
        match self {
            Self::NotJson => "not_json",
            Self::ExtraText => "extra_text",
            Self::UnknownField => "unknown_field",
            Self::BadValue => "bad_value",
            Self::UnknownEvidenceId => "unknown_evidence_id",
            Self::NoEvidence => "no_evidence",
            Self::TooLong => "too_long",
            Self::CommandLike => "command_like",
        }
    }
}

impl fmt::Display for Reject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "model answer rejected: {}", self.code())
    }
}

impl std::error::Error for Reject {}

/// The top-level members in order, so a repeated key can be seen (a map would keep the last).
struct Members(Vec<(String, Value)>);

impl<'de> Deserialize<'de> for Members {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Walk;
        impl<'de> Visitor<'de> for Walk {
            type Value = Members;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Members, A::Error> {
                let mut out = Vec::new();
                while let Some(entry) = map.next_entry::<String, Value>()? {
                    out.push(entry);
                }
                Ok(Members(out))
            }
        }
        deserializer.deserialize_map(Walk)
    }
}

fn json_object(content: &str) -> Result<Members, Reject> {
    let text = content.trim();
    if text.is_empty() {
        return Err(Reject::NotJson);
    }
    let mut de = serde_json::Deserializer::from_str(text);
    match Members::deserialize(&mut de) {
        Ok(members) => {
            // Anything after the first object, even a second object, is extra text.
            de.end().map_err(|_| Reject::ExtraText)?;
            Ok(members)
        }
        Err(_) if !text.starts_with('{') && text.contains('{') => Err(Reject::ExtraText),
        Err(_) => Err(Reject::NotJson),
    }
}

fn plain_text_ok(text: &str) -> bool {
    !text.chars().any(|c| {
        c.is_control()
            || matches!(c,
                '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
    })
}

fn command_like(text: &str) -> bool {
    text.contains(['`', ';', '|', '>', '<']) || text.contains("$(") || text.contains("&&")
}

fn text_field(value: &Value, max: usize) -> Result<String, Reject> {
    let text = value.as_str().ok_or(Reject::BadValue)?;
    let chars = text.chars().count();
    if chars == 0 {
        return Err(Reject::BadValue);
    }
    if chars > max {
        return Err(Reject::TooLong);
    }
    if !plain_text_ok(text) {
        return Err(Reject::BadValue);
    }
    if command_like(text) {
        return Err(Reject::CommandLike);
    }
    Ok(text.to_owned())
}

impl Answer {
    /// Check model text against the rules and the bundle it was asked about.
    pub fn parse(content: &str, bundle: &Bundle) -> Result<Answer, Reject> {
        let members = json_object(content)?.0;
        let mut seen = BTreeSet::new();
        for (key, _) in &members {
            if !KEYS.contains(&key.as_str()) {
                return Err(Reject::UnknownField);
            }
            if !seen.insert(key.as_str()) {
                return Err(Reject::BadValue);
            }
        }
        let get = |key: &str| {
            members
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v)
                .ok_or(Reject::BadValue)
        };
        let severity = match get("severity")?.as_str() {
            Some("warning") => Severity::Warning,
            Some("critical") => Severity::Critical,
            _ => return Err(Reject::BadValue),
        };
        let recipient = match get("recipient")?.as_str() {
            Some("operator") => Recipient::Operator,
            Some("lane") => Recipient::Lane,
            Some("team") => Recipient::Team,
            _ => return Err(Reject::BadValue),
        };
        let confidence = get("confidence")?.as_f64().ok_or(Reject::BadValue)?;
        if !confidence.is_finite() || !(0.0..=1.0).contains(&confidence) {
            return Err(Reject::BadValue);
        }
        let summary = text_field(get("summary")?, MAX_SUMMARY)?;
        let suggested_next_check = text_field(get("suggested_next_check")?, MAX_NEXT_CHECK)?;

        let listed = get("evidence_ids")?.as_array().ok_or(Reject::BadValue)?;
        if listed.is_empty() {
            return Err(Reject::NoEvidence);
        }
        if listed.len() > MAX_ANSWER_EVIDENCE {
            return Err(Reject::TooLong);
        }
        let known: BTreeSet<&str> = bundle
            .items
            .iter()
            .flat_map(|item| item.evidence_ids.iter().map(String::as_str))
            .collect();
        let mut evidence_ids = Vec::new();
        for id in listed {
            let id = id.as_str().ok_or(Reject::BadValue)?;
            if !known.contains(id) {
                return Err(Reject::UnknownEvidenceId);
            }
            if evidence_ids.iter().any(|have| have == id) {
                return Err(Reject::BadValue);
            }
            evidence_ids.push(id.to_owned());
        }
        Ok(Answer {
            severity,
            summary,
            evidence_ids,
            confidence,
            suggested_next_check,
            recipient,
        })
    }
}
