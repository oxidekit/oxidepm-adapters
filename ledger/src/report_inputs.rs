//! Bounded summaries of the operator's report files.

use std::io;
use std::path::Path;

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::feeders::{open_feed, read_feed, StaleReason};
use crate::files::PrivateDir;

pub(crate) const SOURCE: &str = "from files supplied by the operator";
const MAX_QUESTIONS: usize = 25;

#[derive(Default, Serialize)]
pub struct Inputs {
    pub sentinel: Input<Sentinel>,
    pub artifacts: Input<Artifacts>,
    pub questions: Input<Questions>,
}

impl Inputs {
    pub fn read(state: &Path, since: u64, now: u64) -> Self {
        let dir = PrivateDir::open(state)
            .and_then(|state| state.child("feeds", false))
            .and_then(|feeds| match feeds {
                Some(feeds) => feeds.child("report", false),
                None => Ok(None),
            });
        let dir = match dir {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            result => result,
        };
        Self {
            sentinel: read::<SentinelFile>(&dir, "sentinel-items.json", since, now)
                .map(Sentinel::from),
            artifacts: read(&dir, "artifacts.json", since, now),
            questions: read::<QuestionsFile>(&dir, "questions.json", since, now)
                .map(Questions::from),
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "status", content = "data")]
pub(super) enum InputData<T> {
    #[serde(rename = "not_provided")]
    NotProvided,
    #[serde(rename = "stale_input")]
    Stale,
    #[serde(rename = "invalid_input")]
    Invalid,
    #[serde(rename = "provided")]
    Provided(T),
}

#[derive(Serialize)]
pub struct Input<T> {
    source: &'static str,
    #[serde(flatten)]
    pub(crate) data: InputData<T>,
}

impl<T> Default for Input<T> {
    fn default() -> Self {
        Self::new(InputData::NotProvided)
    }
}

impl<T> Input<T> {
    fn new(data: InputData<T>) -> Self {
        Self {
            source: SOURCE,
            data,
        }
    }

    fn map<U>(self, convert: impl FnOnce(T) -> U) -> Input<U> {
        Input::new(match self.data {
            InputData::NotProvided => InputData::NotProvided,
            InputData::Stale => InputData::Stale,
            InputData::Invalid => InputData::Invalid,
            InputData::Provided(data) => InputData::Provided(convert(data)),
        })
    }
}

fn read<T: DeserializeOwned>(
    dir: &io::Result<Option<PrivateDir>>,
    name: &str,
    since: u64,
    now: u64,
) -> Input<T> {
    let data = match dir {
        Ok(Some(dir)) => match open_feed(dir, name) {
            Ok((file, at)) if (since..=now).contains(&at) => {
                read_feed(file).map_or(InputData::Invalid, InputData::Provided)
            }
            Ok(_) => InputData::Stale,
            Err(StaleReason::Missing) => InputData::NotProvided,
            Err(_) => InputData::Invalid,
        },
        Ok(None) => InputData::NotProvided,
        Err(_) => InputData::Invalid,
    };
    Input::new(data)
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SentinelFile {
    Items(Vec<Item>),
    Result { result: Vec<Item> },
}

#[derive(Deserialize)]
struct Item {
    id: String,
    severity: Severity,
    feedback: Option<Feedback>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Severity {
    Warning,
    Critical,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Feedback {
    Resolved,
    Wrong,
}

#[derive(Default, Serialize)]
pub(super) struct SeverityCounts {
    pub(super) warning: usize,
    pub(super) critical: usize,
}

#[derive(Default, Serialize)]
pub(super) struct StatusCounts {
    pub(super) open: usize,
    pub(super) resolved: usize,
    pub(super) wrong: usize,
}

#[derive(Default, Serialize)]
pub struct Sentinel {
    pub(super) by_severity: SeverityCounts,
    pub(super) by_status: StatusCounts,
    pub(super) ids: Vec<String>,
    pub(super) more_ids: usize,
}

impl From<SentinelFile> for Sentinel {
    fn from(file: SentinelFile) -> Self {
        let items = match file {
            SentinelFile::Items(items) | SentinelFile::Result { result: items } => items,
        };
        let mut summary = Self::default();
        for item in items {
            match item.severity {
                Severity::Warning => summary.by_severity.warning += 1,
                Severity::Critical => summary.by_severity.critical += 1,
            }
            match item.feedback {
                None => summary.by_status.open += 1,
                Some(Feedback::Resolved) => summary.by_status.resolved += 1,
                Some(Feedback::Wrong) => summary.by_status.wrong += 1,
            }
            if crate::export::public_token(&item.id) {
                if summary.ids.len() < 10 {
                    summary.ids.push(item.id);
                } else {
                    summary.more_ids += 1;
                }
            }
        }
        summary
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Artifacts {
    pub(super) added: u64,
    pub(super) quarantined: u64,
    pub(super) verify_mismatches: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuestionsFile {
    open: Vec<Question>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Question {
    pub(super) id: String,
    pub(super) text: String,
    pub(super) default: String,
}

#[derive(Serialize)]
pub struct Questions {
    pub(super) open: Vec<Question>,
    pub(super) more: usize,
}

impl From<QuestionsFile> for Questions {
    fn from(questions: QuestionsFile) -> Self {
        let more = questions.open.len().saturating_sub(MAX_QUESTIONS);
        let open = questions
            .open
            .into_iter()
            .take(MAX_QUESTIONS)
            .map(|question| Question {
                id: text(&question.id, 120),
                text: text(&question.text, 120),
                default: text(&question.default, 120),
            })
            .collect();
        Self { open, more }
    }
}

/// Remove terminal escapes and line controls, and bound the visible text.
pub(super) fn text(value: &str, limit: usize) -> String {
    let mut visible = String::new();
    let mut chars = value.chars();
    let mut count = 0;
    while let Some(ch) = chars.next() {
        let ch = match ch {
            '\x1b' => {
                match chars.next() {
                    Some('[') => skip_csi(&mut chars),
                    Some(']' | 'P' | 'X' | '^' | '_') => skip_control_string(&mut chars),
                    Some(ch) if (' '..='/').contains(&ch) => {
                        chars.by_ref().find(|ch| !(' '..='/').contains(ch));
                    }
                    _ => {}
                }
                continue;
            }
            '\u{9b}' => {
                skip_csi(&mut chars);
                continue;
            }
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => {
                skip_control_string(&mut chars);
                continue;
            }
            '\r' | '\n' | '\t' | '\u{2028}' | '\u{2029}' if !visible.ends_with(' ') => ' ',
            ch if ch.is_control()
                || matches!(
                    ch,
                    '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                ) =>
            {
                continue
            }
            ch => ch,
        };
        if count == limit {
            visible.pop();
            visible.push('…');
            break;
        }
        count += 1;
        visible.push(ch);
    }
    visible
}

fn skip_csi(chars: &mut std::str::Chars<'_>) {
    chars.find(|ch| ('@'..='~').contains(ch));
}

fn skip_control_string(chars: &mut std::str::Chars<'_>) {
    let mut escape = false;
    for ch in chars {
        if matches!(ch, '\x07' | '\u{9c}') || (escape && ch == '\\') {
            break;
        }
        escape = ch == '\x1b';
    }
}
