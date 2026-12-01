//! Read the question and answer logs into the public inbox.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::sources::{clean_display, Source, SourceFile, Sources, Unavailable};

const MAX_QUESTIONS: usize = 200;
const MAX_ID_BYTES: usize = 128;
const MAX_QUESTION_CHARS: usize = 1000;
const MAX_OPTIONS: usize = 8;
const MAX_OPTION_CHARS: usize = 120;
const MAX_ACTOR_CHARS: usize = 64;
const MAX_ANSWER_CHARS: usize = 500;

#[derive(Default, Serialize)]
pub struct Inbox {
    questions: Vec<Question>,
    skipped: usize,
}

#[derive(Deserialize)]
struct QuestionRecord {
    id: String,
    text: String,
    options: Vec<String>,
    recommended_default: Option<String>,
    timeout_secs: Option<u64>,
    kind: Kind,
    asked_by: String,
    asked_at: DateTime<Utc>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Choice,
    Approval,
}

#[derive(Deserialize)]
struct AnswerRecord {
    id: String,
    answer: String,
    #[serde(rename = "kind")]
    _kind: AnswerKind,
    actor: String,
    at: DateTime<Utc>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum AnswerKind {
    Option,
    Default,
    Text,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Open,
    Expired,
    Answered,
}

#[derive(Serialize)]
struct Question {
    id: String,
    text: String,
    options: Vec<String>,
    recommended_default: Option<String>,
    timeout_secs: Option<u64>,
    kind: Kind,
    status: Status,
    asked_by: String,
    asked_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    answer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    answered_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    answered_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    decide_with: Option<String>,
}

impl Inbox {
    pub fn load(sources: &Sources) -> Result<Option<SourceFile<Self>>, Unavailable> {
        let Some(log) = sources.question_log()? else {
            return Ok(None);
        };
        let mut skipped = 0;
        let records: Vec<_> = log
            .lines()
            .rev()
            .take(MAX_QUESTIONS)
            .filter_map(|line| {
                let row = parse_line::<QuestionRecord>(line).filter(|row| valid_id(&row.id));
                skipped += usize::from(row.is_none());
                row
            })
            .collect();

        let mut answers = HashMap::new();
        if let Some(log) = sources.answer_log()? {
            let ids: HashSet<_> = records.iter().map(|row| row.id.as_str()).collect();
            for line in log.lines() {
                match parse_line::<AnswerRecord>(line).filter(|row| valid_id(&row.id)) {
                    Some(row) if ids.contains(row.id.as_str()) => {
                        answers.entry(row.id.clone()).or_insert(row);
                    }
                    Some(_) => {}
                    None => skipped += 1,
                }
            }
        }

        let now = Utc::now();
        let mut questions: Vec<_> = records
            .into_iter()
            .map(|row| {
                let answer = answers.get(&row.id);
                Question::new(row, answer, now)
            })
            .collect();
        questions.sort_by_key(|row| (row.status != Status::Open, std::cmp::Reverse(row.asked_at)));
        Ok(Some(SourceFile {
            data: Self { questions, skipped },
            stale_since: sources.stale_since(Source::Questions, log.modified),
        }))
    }
}

fn parse_line<T: serde::de::DeserializeOwned>(line: Option<Value>) -> Option<T> {
    serde_json::from_value(line?).ok()
}

fn valid_id(id: &str) -> bool {
    id.len() <= MAX_ID_BYTES
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}

impl Question {
    fn new(row: QuestionRecord, answer: Option<&AnswerRecord>, now: DateTime<Utc>) -> Self {
        let age = (now - row.asked_at).num_seconds();
        let expired = row
            .timeout_secs
            .is_some_and(|timeout| now >= row.asked_at && age as u64 >= timeout);
        let status = if answer.is_some() {
            Status::Answered
        } else if expired {
            Status::Expired
        } else {
            Status::Open
        };
        let decide_with = matches!(row.kind, Kind::Approval)
            .then(|| format!("oxidepm approvals approve {}", row.id));
        let options: Vec<_> = row
            .options
            .iter()
            .take(MAX_OPTIONS)
            .map(|option| clean_display(option, MAX_OPTION_CHARS))
            .collect();
        let recommended_default = row
            .recommended_default
            .as_deref()
            .map(|default| clean_display(default, MAX_OPTION_CHARS))
            .filter(|default| options.contains(default));

        Self {
            id: row.id,
            text: clean_display(&row.text, MAX_QUESTION_CHARS),
            options,
            recommended_default,
            timeout_secs: row.timeout_secs,
            kind: row.kind,
            status,
            asked_by: clean_display(&row.asked_by, MAX_ACTOR_CHARS),
            asked_at: row.asked_at,
            answer: answer
                .filter(|_| matches!(row.kind, Kind::Choice))
                .map(|answer| clean_display(&answer.answer, MAX_ANSWER_CHARS)),
            answered_by: answer.map(|answer| clean_display(&answer.actor, MAX_ACTOR_CHARS)),
            answered_at: answer.map(|answer| answer.at),
            decide_with,
        }
    }
}
