//! Project the question and answer logs and record owner answers.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::sources::{
    clean_display, AnswerStorage, JsonLog, LockedAnswers, Source, SourceFile, Sources, Unavailable,
    MAX_ANSWER_BYTES,
};

const MAX_QUESTIONS: usize = 200;
const MAX_ID_BYTES: usize = 128;
const MAX_QUESTION_CHARS: usize = 1000;
const MAX_OPTIONS: usize = 8;
const MAX_OPTION_CHARS: usize = 120;
const MAX_ACTOR_CHARS: usize = 64;
const MAX_ANSWER_CHARS: usize = 500;
const WEB_ACTOR: &str = "human:web";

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
    #[serde(default)]
    allow_text: bool,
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

#[derive(Deserialize, Serialize)]
struct AnswerRecord {
    id: String,
    answer: String,
    kind: AnswerKind,
    actor: String,
    at: DateTime<Utc>,
}

#[derive(Deserialize, Serialize)]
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
    allow_text: bool,
    can_answer: bool,
    can_accept_default: bool,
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
        let records: Vec<_> = question_rows(&log)
            .filter_map(|line| {
                skipped += usize::from(line.is_none());
                line
            })
            .collect();
        let modified = log.modified;
        drop(log);

        let mut ids = HashSet::new();
        let mut ambiguous = HashSet::new();
        for row in &records {
            if !ids.insert(row.id.as_str()) {
                ambiguous.insert(row.id.as_str());
            }
        }
        let mut answers = HashMap::new();
        if let Some(log) = sources.answer_log()? {
            for line in log.lines() {
                match answer_row(line) {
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
            .iter()
            .map(|row| {
                let answer = answers.get(&row.id);
                Question::new(row, answer, ambiguous.contains(row.id.as_str()), now)
            })
            .collect();
        questions.sort_by_key(|row| (row.status != Status::Open, std::cmp::Reverse(row.asked_at)));
        Ok(Some(SourceFile {
            data: Self { questions, skipped },
            stale_since: sources.stale_since(Source::Questions, modified),
        }))
    }
}

fn question_rows(log: &JsonLog) -> impl Iterator<Item = Option<QuestionRecord>> + '_ {
    log.lines()
        .rev()
        .take(MAX_QUESTIONS)
        .map(|line| parse_line::<QuestionRecord>(line).filter(|row| valid_id(&row.id)))
}

fn answer_row(line: Option<Value>) -> Option<AnswerRecord> {
    parse_line::<AnswerRecord>(line).filter(|row| valid_id(&row.id))
}

fn parse_line<T: serde::de::DeserializeOwned>(line: Option<Value>) -> Option<T> {
    serde_json::from_value(line?).ok()
}

pub fn valid_id(id: &str) -> bool {
    id.len() <= MAX_ID_BYTES
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}

impl QuestionRecord {
    fn status(&self, answered: bool, now: DateTime<Utc>) -> Status {
        let age = (now - self.asked_at).num_seconds();
        let expired = self
            .timeout_secs
            .is_some_and(|timeout| now >= self.asked_at && age as u64 >= timeout);
        if answered {
            Status::Answered
        } else if expired {
            Status::Expired
        } else {
            Status::Open
        }
    }

    fn selectable_options(&self) -> bool {
        self.options.len() <= MAX_OPTIONS
            && self.options.iter().enumerate().all(|(index, option)| {
                !option.trim().is_empty()
                    && *option == clean_display(option, MAX_OPTION_CHARS)
                    && !self.options[..index].contains(option)
            })
    }

    /// Call after validating the option list. Match the published value exactly.
    fn selectable_default(&self) -> Option<&str> {
        self.recommended_default
            .as_ref()
            .filter(|option| self.options.contains(option))
            .map(String::as_str)
    }

    fn select_answer(
        &self,
        input: Submission,
        now: DateTime<Utc>,
    ) -> Result<(String, AnswerKind), WriteError> {
        let status = self.status(false, now);
        match input {
            Submission::Manual(answer) => {
                if status == Status::Expired {
                    return Err(WriteError::Expired);
                }
                if !self.selectable_options() {
                    return Err(WriteError::InvalidOptions);
                }
                if answer.trim().is_empty() || answer.chars().count() > MAX_ANSWER_CHARS {
                    return Err(WriteError::InvalidAnswer);
                }
                if self.options.contains(&answer) {
                    return Ok((answer, AnswerKind::Option));
                }
                if self.allow_text {
                    let cleaned = clean_display(&answer, MAX_ANSWER_CHARS);
                    let cleaned = cleaned.trim();
                    if !cleaned.is_empty() {
                        return Ok((cleaned.to_string(), AnswerKind::Text));
                    }
                }
                Err(WriteError::InvalidAnswer)
            }
            Submission::Default => {
                if status != Status::Expired || !self.selectable_options() {
                    return Err(WriteError::DefaultUnavailable);
                }
                self.selectable_default()
                    .map(|option| (option.to_string(), AnswerKind::Default))
                    .ok_or(WriteError::DefaultUnavailable)
            }
        }
    }
}

impl Question {
    fn new(
        row: &QuestionRecord,
        answer: Option<&AnswerRecord>,
        ambiguous: bool,
        now: DateTime<Utc>,
    ) -> Self {
        let status = row.status(answer.is_some(), now);
        let selectable = matches!(row.kind, Kind::Choice) && !ambiguous && row.selectable_options();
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
            id: row.id.clone(),
            text: clean_display(&row.text, MAX_QUESTION_CHARS),
            options,
            allow_text: row.allow_text,
            can_answer: selectable
                && status == Status::Open
                && (row.allow_text || !row.options.is_empty()),
            can_accept_default: selectable
                && status == Status::Expired
                && row.selectable_default().is_some(),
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

pub enum Submission {
    Manual(String),
    Default,
}

#[derive(Clone, Copy)]
pub enum WriteError {
    NotFound,
    Ambiguous,
    Approval,
    AlreadyAnswered,
    Expired,
    InvalidOptions,
    InvalidAnswer,
    DefaultUnavailable,
    Unavailable,
    Full,
    AuditUnavailable,
    AppendFailed,
}

impl From<Unavailable> for WriteError {
    fn from(_: Unavailable) -> Self {
        Self::Unavailable
    }
}

impl From<AnswerStorage> for WriteError {
    fn from(error: AnswerStorage) -> Self {
        match error {
            AnswerStorage::Unavailable => Self::Unavailable,
            AnswerStorage::Full => Self::Full,
        }
    }
}

#[derive(Serialize)]
pub struct WrittenAnswer {
    id: String,
    status: Status,
    answered_by: &'static str,
    answered_at: DateTime<Utc>,
}

pub fn submit(
    sources: &Sources,
    id: String,
    input: Submission,
    authorize: impl FnOnce() -> bool,
) -> Result<WrittenAnswer, WriteError> {
    let files = sources.inbox_files()?;
    let row = {
        let log = files.questions()?;
        let mut matching = question_rows(&log).flatten().filter(|row| row.id == id);
        let row = matching.next().ok_or(WriteError::NotFound)?;
        if matching.next().is_some() {
            return Err(WriteError::Ambiguous);
        }
        row
    };
    if matches!(row.kind, Kind::Approval) {
        return Err(WriteError::Approval);
    }

    let mut file = files.open_answers()?;
    let previous_bytes = if let Some(file) = &mut file {
        unanswered_size(file, &id)?
    } else {
        0
    };
    let at = Utc::now();
    let (answer, kind) = row.select_answer(input, at)?;
    let record = AnswerRecord {
        id,
        answer,
        kind,
        actor: WEB_ACTOR.to_string(),
        at,
    };
    let mut line = serde_json::to_vec(&record).map_err(|_| WriteError::Unavailable)?;
    line.push(b'\n');
    check_capacity(previous_bytes, &line)?;
    if !authorize() {
        return Err(WriteError::AuditUnavailable);
    }
    let file = match file {
        Some(file) => file,
        None => {
            // Another writer may have created the file since the first open.
            let mut file = files.open_or_create_answers()?;
            check_capacity(unanswered_size(&mut file, &record.id)?, &line)?;
            file
        }
    };
    files
        .append_answer(file, &line)
        .map_err(|_| WriteError::AppendFailed)?;
    Ok(WrittenAnswer {
        id: record.id,
        status: Status::Answered,
        answered_by: WEB_ACTOR,
        answered_at: at,
    })
}

fn unanswered_size(file: &mut LockedAnswers, id: &str) -> Result<u64, WriteError> {
    let log = file.read()?;
    if log.lines().filter_map(answer_row).any(|row| row.id == id) {
        return Err(WriteError::AlreadyAnswered);
    }
    Ok(log.size_bytes())
}

fn check_capacity(previous_bytes: u64, line: &[u8]) -> Result<(), WriteError> {
    if previous_bytes + line.len() as u64 > MAX_ANSWER_BYTES {
        Err(WriteError::Full)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    #[test]
    fn an_answer_written_during_authorization_is_preserved() {
        let state = tempfile::tempdir().unwrap();
        let source_dir = state.path().join("sources");
        fs::create_dir(&source_dir).unwrap();
        fs::write(
            source_dir.join("questions.jsonl"),
            format!(
                "{}\n",
                json!({
                    "id": "build", "kind": "choice", "text": "Which build?",
                    "options": ["debug", "release"], "asked_by": "runner",
                    "asked_at": "2001-01-01T12:00:00Z"
                })
            ),
        )
        .unwrap();
        let answers = source_dir.join("answers.jsonl");
        let prior = format!(
            "{}\n",
            json!({
                "id": "build", "answer": "debug", "kind": "option",
                "actor": "human:web", "at": "2001-01-01T12:00:01Z"
            })
        );
        let sources = Sources::new(state.path().into(), Default::default());
        let result = submit(
            &sources,
            "build".into(),
            Submission::Manual("release".into()),
            || {
                fs::write(&answers, &prior).unwrap();
                true
            },
        );
        assert!(matches!(result, Err(WriteError::AlreadyAnswered)));
        assert_eq!(fs::read_to_string(answers).unwrap(), prior);
    }

    #[allow(dead_code)]
    mod cases {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../oxidepm/crates/oxidepm-core/tests/fixtures/timestamp_cases.rs"
        ));
    }

    fn at(secs: i64, nanos: u32) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, nanos).unwrap()
    }

    fn parts(time: DateTime<Utc>) -> (i64, u32) {
        (time.timestamp(), time.timestamp_subsec_nanos())
    }

    #[test]
    fn questions_and_answers_pin_auto_si_z_and_relaxed_parse() {
        const BASE: i64 = 1_796_906_096; // 2026-12-10T12:34:56Z
        for (nanos, want) in [
            (0, "2026-12-10T12:34:56Z"),
            (120_000_000, "2026-12-10T12:34:56.120Z"),
            (123_400_000, "2026-12-10T12:34:56.123400Z"),
            (123_456_780, "2026-12-10T12:34:56.123456780Z"),
            (123_456_789, "2026-12-10T12:34:56.123456789Z"),
        ] {
            let instant = at(BASE, nanos);
            let answer = AnswerRecord {
                id: "q1".into(),
                answer: "yes".into(),
                kind: AnswerKind::Option,
                actor: "human:web".into(),
                at: instant,
            };
            assert_eq!(serde_json::to_value(&answer).unwrap()["at"], want);
            let written = WrittenAnswer {
                id: "q1".into(),
                status: Status::Answered,
                answered_by: WEB_ACTOR,
                answered_at: instant,
            };
            assert_eq!(serde_json::to_value(&written).unwrap()["answered_at"], want);
            let row = QuestionRecord {
                id: "q1".into(),
                kind: Kind::Choice,
                text: "Proceed?".into(),
                options: vec!["yes".into(), "no".into()],
                allow_text: false,
                recommended_default: None,
                timeout_secs: None,
                asked_by: "runner".into(),
                asked_at: instant,
            };
            let q = Question::new(&row, Some(&answer), false, instant);
            let val = serde_json::to_value(&q).unwrap();
            assert_eq!(val["asked_at"], want);
            assert_eq!(val["answered_at"], want);
        }

        cases::check_timestamp_reader(cases::Profile::Relaxed, |text| {
            let q: QuestionRecord = serde_json::from_value(json!({
                "id": "q1",
                "kind": "choice",
                "text": "Proceed?",
                "options": ["yes"],
                "asked_by": "runner",
                "asked_at": text,
            }))
            .ok()?;
            Some(parts(q.asked_at))
        });

        cases::check_timestamp_reader(cases::Profile::Relaxed, |text| {
            let a: AnswerRecord = serde_json::from_value(json!({
                "id": "q1",
                "answer": "yes",
                "kind": "option",
                "actor": "human:web",
                "at": text,
            }))
            .ok()?;
            Some(parts(a.at))
        });
    }
}
