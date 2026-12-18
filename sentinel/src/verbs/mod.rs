use std::fmt::Write as _;

use crate::canary;
use crate::delta::{Feedback, Item, Policy};
use crate::explain_attach::{AttachError, Explanation};
use crate::rules::keyring;
use crate::store::{RuleStats, Store};
use oxidepm_adapter_proto::messages::InvokeResult;
use oxidepm_adapter_proto::Limits;
use oxidepm_adapter_sdk::Output;
use serde::Serialize;
use serde_json::{json, Value};

const USAGE: &str = concat!(
    "usage: oxidepm sentinel status | items [ID] | sent | stats | bar | resolve ID [NOTE...] | ",
    "wrong ID [NOTE...] | attach ID EXPLANATION_JSON | ",
    "canary new NAME | canary list | canary remove NAME"
);

pub enum Command {
    Status,
    Items(Option<String>),
    Sent,
    Stats,
    Bar,
    Attach {
        id: String,
        input: String,
    },
    Canary(CanaryCommand),
    Feedback {
        id: String,
        state: Feedback,
        note: String,
    },
    Help,
}

pub enum CanaryCommand {
    New(String),
    List,
    Remove(String),
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Waiting,
    Ready,
    Unavailable,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Ready => "ready",
            Self::Unavailable => "unavailable",
        }
    }
}

pub struct PollStatus<'a> {
    pub source: Source,
    pub interval: u32,
    pub keyring: Option<&'a keyring::Reading>,
}

impl Command {
    pub fn requires_human(&self) -> bool {
        matches!(
            self,
            Self::Feedback { .. } | Self::Canary(CanaryCommand::New(_) | CanaryCommand::Remove(_))
        )
    }

    pub fn parse(args: Vec<String>) -> Result<Self, Reply> {
        match args.as_slice() {
            [op] if op == "status" => Ok(Self::Status),
            [op] if op == "items" => Ok(Self::Items(None)),
            [op, id] if op == "items" => Ok(Self::Items(Some(id.clone()))),
            [op] if op == "sent" => Ok(Self::Sent),
            [op] if op == "stats" => Ok(Self::Stats),
            [op] if op == "bar" => Ok(Self::Bar),
            [op, id, input] if op == "attach" => Ok(Self::Attach {
                id: id.clone(),
                input: input.clone(),
            }),
            [op, sub] if op == "canary" && sub == "list" => Ok(Self::Canary(CanaryCommand::List)),
            [op, sub, name] if op == "canary" && sub == "new" && canary::valid_name(name) => {
                Ok(Self::Canary(CanaryCommand::New(name.clone())))
            }
            [op, sub, name] if op == "canary" && sub == "remove" && canary::valid_name(name) => {
                Ok(Self::Canary(CanaryCommand::Remove(name.clone())))
            }
            [op, id, note @ ..] if op == "resolve" || op == "wrong" => Ok(Self::Feedback {
                id: id.clone(),
                state: if op == "resolve" {
                    Feedback::Resolved
                } else {
                    Feedback::Wrong
                },
                note: note.join(" "),
            }),
            [op] if matches!(op.as_str(), "help" | "--help" | "-h") => Ok(Self::Help),
            _ => Err(Reply::error(2, USAGE)),
        }
    }

    pub fn run(
        self,
        store: &mut Store,
        status: PollStatus<'_>,
        now: u64,
        policy: Policy,
        dry_run: bool,
    ) -> std::io::Result<Reply> {
        let PollStatus {
            source,
            interval,
            keyring,
        } = status;
        Ok(match self {
            Self::Status => {
                let open = store
                    .engine()
                    .items()
                    .filter(|(_, feedback)| feedback.is_none())
                    .count();
                let mut text = format!(
                    "Daemon status: {} (polls every {interval}s)\nOpen items: {open}\nLedger entries: {} (would publish)\nOutput errors: {}\nDropped by rate: {}\n",
                    source.as_str(),
                    store.records().len(),
                    store.output_errors(),
                    store.dropped_by_rate(),
                );
                let mut data = json!({
                    "source": source, "poll_interval_secs": interval, "open_items": open,
                    "ledger_entries": store.records().len(), "disposition": "would_publish",
                    "output_errors": store.output_errors(), "dropped_by_rate": store.dropped_by_rate()
                });
                if let Some(reading) = keyring {
                    let value = reading.state.as_str();
                    write!(text, "Keyring health is {value}").expect("write to string");
                    if let Some(detail) = &reading.detail {
                        write!(text, " ({detail})").expect("write to string");
                    }
                    text.push('\n');
                    data["keyring"] = json!({
                        "value": value, "detail": reading.detail, "evidence_ids": [reading.evidence_id]
                    });
                }
                Reply::ok(text, data)
            }
            Self::Bar => match store.bar() {
                Ok(doc) => Reply::ok(format!("{doc}\n"), doc),
                Err(error) => {
                    Reply::error(1, &format!("Could not read the Sentinel feed: {error}"))
                }
            },
            Self::Items(id) => {
                let mut items: Vec<_> = store
                    .engine()
                    .items()
                    .filter(|(item, _)| id.as_ref().is_none_or(|id| item.id == *id))
                    .map(|(item, feedback)| ItemEntry {
                        item,
                        feedback,
                        explanation: store.explanation(item),
                    })
                    .collect();
                if let Some(id) = id.filter(|_| items.is_empty()) {
                    return Ok(Reply::error(
                        1,
                        &format!("No item with ID {}", id.escape_debug()),
                    ));
                }
                let mut text = String::new();
                if !matches!(source, Source::Ready) {
                    text.push_str(
                        "Current app status unknown. App items show the last known observations.\n",
                    );
                }
                for entry in &items {
                    let item = entry.item;
                    let state = match entry.feedback {
                        Some(Feedback::Resolved) => "resolved",
                        Some(Feedback::Wrong) => "wrong",
                        None => "open",
                    };
                    writeln!(
                        text,
                        "{}  {}  {state}  {:?}  {}{}  evidence {}",
                        item.id,
                        item.sample.label,
                        item.sample.severity,
                        reading(item),
                        item.sample
                            .detail
                            .as_deref()
                            .map_or(String::new(), |detail| format!(" ({detail})")),
                        item.sample.evidence_ids.join(", "),
                    )
                    .expect("write to string");
                    if let Some(explanation) = entry.explanation {
                        writeln!(text, "  {explanation}").expect("write to string");
                    }
                }
                if items.is_empty() && matches!(source, Source::Ready) {
                    text = "No items.\n".into();
                }
                let mut data = json!(items);
                // Keep room for the protocol envelope. Preserve the existing item list
                // if the optional follow-ups can't share a single JSON reply.
                if items.iter().any(|entry| entry.explanation.is_some())
                    && serde_json::to_vec(&data)?.len() > Limits::PROTOCOL_1.max_line - 128
                {
                    for entry in &mut items {
                        entry.explanation = None;
                    }
                    data = json!(items);
                }
                Reply::ok(text, data)
            }
            Self::Sent => {
                let records = store.records();
                let mut text = String::new();
                for record in records {
                    writeln!(
                        text,
                        "#{} at {} ms  {}  {}  would publish  evidence {}",
                        record.sequence,
                        record.at,
                        record.alert.transition.as_str(),
                        record.alert.item.id,
                        record.alert.item.sample.evidence_ids.join(", "),
                    )
                    .expect("write to string");
                }
                if text.is_empty() {
                    text = "No would-publish entries.\n".into();
                }
                Reply::ok(text, json!(records))
            }
            Self::Stats => {
                let mut text = String::new();
                let mut rows = Vec::new();
                for (
                    kind,
                    &RuleStats {
                        sent,
                        resolved,
                        wrong,
                    },
                ) in store.stats()
                {
                    let wrong_rate =
                        (sent != 0).then(|| (1_000.0 * wrong as f64 / sent as f64).round() / 10.0);
                    let rate =
                        wrong_rate.map_or_else(|| "n/a".into(), |rate| format!("{rate:.1}%"));
                    writeln!(
                        text,
                        "{kind}  sent {sent}  resolved {resolved}  wrong {wrong}  wrong rate {rate}"
                    )
                    .expect("write to string");
                    rows.push(json!({
                        "kind": kind, "sent": sent, "resolved": resolved, "wrong": wrong,
                        "wrong_rate": wrong_rate
                    }));
                }
                Reply::ok(text, json!(rows))
            }
            Self::Feedback { id, state, note } => {
                let found = store.feedback(&id, state, &note, now, policy, dry_run)?;
                if !found {
                    return Ok(Reply::error(
                        1,
                        &format!("No item with ID {}", id.escape_debug()),
                    ));
                }
                let action = match state {
                    Feedback::Resolved => "resolved",
                    Feedback::Wrong => "wrong",
                };
                let text = if dry_run {
                    format!("Would mark {id} as {action}.\n")
                } else {
                    format!("Marked {id} as {action}.\n")
                };
                Reply::ok(
                    text,
                    json!({"id": id, "feedback": state, "dry_run": dry_run}),
                )
            }
            Self::Attach { id, input } => match store.attach(&id, &input, now, dry_run) {
                Ok(()) => {
                    let id_text = id.escape_debug();
                    let text = if dry_run {
                        format!("Would attach an explanation to {id_text}.\n")
                    } else {
                        format!("Attached an explanation to {id_text}.\n")
                    };
                    Reply::ok(text, json!({"id": id, "dry_run": dry_run}))
                }
                Err(AttachError::UnknownItem) => {
                    Reply::error(1, &format!("No item with ID {}", id.escape_debug()))
                }
                Err(AttachError::InvalidInput(reason)) => {
                    Reply::error(1, &format!("Invalid explanation: {reason}"))
                }
                Err(AttachError::State(error)) => {
                    Reply::error(1, &format!("Could not save the explanation: {error}"))
                }
            },
            Self::Canary(command) => command.run(store, now, dry_run)?,
            Self::Help => Reply::ok(format!("{USAGE}\n"), json!({"usage": USAGE})),
        })
    }
}

impl CanaryCommand {
    fn run(self, store: &mut Store, now: u64, dry_run: bool) -> std::io::Result<Reply> {
        Ok(match self {
            Self::New(name) => {
                if let Err(error) = store.canaries().check_new(&name) {
                    return Ok(Reply::error(1, &error.to_string()));
                }
                let token = if dry_run {
                    "<canary-token>".to_owned()
                } else {
                    store.create_canary(name.clone(), now)?
                };
                Reply::ok(
                    format!("{token}\n"),
                    json!({"name": name, "token": token, "dry_run": dry_run}),
                )
            }
            Self::List => {
                let mut text = String::new();
                let mut rows = Vec::new();
                for entry in store.canaries().entries() {
                    let hit_count = store.canary_hits(entry);
                    let name = &entry.name;
                    let created_at = entry.created_at;
                    writeln!(text, "{name}  created {created_at} ms  hits {hit_count}")
                        .expect("write to string");
                    rows.push(
                        json!({"name": name, "created_at": created_at, "hit_count": hit_count}),
                    );
                }
                if rows.is_empty() {
                    text = "No canaries.\n".into();
                }
                Reply::ok(text, json!(rows))
            }
            Self::Remove(name) => {
                let found = if dry_run {
                    store
                        .canaries()
                        .entries()
                        .iter()
                        .any(|entry| entry.name == name)
                } else {
                    store.remove_canary(&name)?
                };
                if !found {
                    return Ok(Reply::error(1, "No canary with that name."));
                }
                let text = if dry_run {
                    format!("Would remove canary {name}.\n")
                } else {
                    format!("Removed canary {name}.\n")
                };
                Reply::ok(text, json!({"name": name, "dry_run": dry_run}))
            }
        })
    }
}

fn reading(item: &Item) -> String {
    let Some(value) = item.sample.value.numeric() else {
        return "unknown".into();
    };
    if item.key.kind.starts_with("log_pattern:")
        || item.key.kind.starts_with("canary:")
        || matches!(item.key.kind.as_str(), "login_breaker" | "canary_unknown")
    {
        return format!("{value} matching log lines");
    }
    match item.key.kind.as_str() {
        "crash_loop" => format!("{value} restarts"),
        "stuck" => format!("{value} s since output"),
        "tree_cpu" => format!("{value}% CPU"),
        "tree_ram" => format!("{value} MiB RSS"),
        "memory_limit_near" => format!("{value}% of memory limit"),
        "unhealthy" => "unhealthy".into(),
        "held" if value == 2 => "held".into(),
        "held" => "waiting".into(),
        "stale_heartbeat" => format!("{value} s since the last successful poll"),
        "load" => format!("{}.{:02} load", value / 100, value % 100),
        "swap" => format!("{value}% swap used"),
        "disk" => format!("{value} MiB below floor"),
        "keyring" if value == 1 => "locked".into(),
        "keyring" if value == 2 => "absent".into(),
        _ => value.to_string(),
    }
}

#[derive(Serialize)]
struct ItemEntry<'a> {
    #[serde(flatten)]
    item: &'a Item,
    feedback: Option<Feedback>,
    #[serde(skip_serializing_if = "Option::is_none")]
    explanation: Option<&'a Explanation>,
}

pub struct Reply {
    code: i32,
    text: String,
    data: Value,
}

impl Reply {
    pub fn ok(text: String, data: Value) -> Self {
        Self {
            code: 0,
            text,
            data,
        }
    }

    pub fn error(code: i32, message: &str) -> Self {
        Self {
            code,
            text: format!("{message}\n"),
            data: json!({"error": message}),
        }
    }

    pub fn send(self, out: Output) -> InvokeResult {
        self.write_output(|chunk| {
            if self.code == 0 {
                out.stdout(chunk);
            } else {
                out.stderr(chunk);
            }
        });
        InvokeResult {
            exit_code: self.code,
            result: Some(self.data),
        }
    }

    fn write_output(&self, mut write: impl FnMut(&str)) {
        let mut rest = self.text.as_str();
        while !rest.is_empty() {
            let (chunk, next) = rest.split_at(output_chunk_end(rest));
            write(chunk);
            rest = next;
        }
    }
}

fn output_chunk_end(text: &str) -> usize {
    const LIMITS: Limits = Limits::PROTOCOL_1;
    const JSON_TEXT_LIMIT: usize = LIMITS.max_line - 128;

    // The relay limits the decoded text. The SDK separately limits the JSON line,
    // so also budget for escaping and leave room for the notification envelope.
    let mut end = text.floor_char_boundary(LIMITS.invoke_output_frame);
    let mut escaped_len = 0;
    for (at, ch) in text[..end].char_indices() {
        escaped_len += match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\x08' | '\x0c' => 2,
            '\0'..='\x1f' => 6,
            _ => ch.len_utf8(),
        };
        if escaped_len > JSON_TEXT_LIMIT {
            end = at;
            break;
        }
    }
    if end == text.len() {
        return end;
    }
    // Break at the last complete line. If the first line itself exceeds the
    // limit, relay its prefix and continue from the next UTF-8 boundary.
    text[..end].rfind('\n').map_or(end, |newline| newline + 1)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt;

    use crate::config::Config;
    use crate::delta::{Key, Reading, Sample, Severity, Subject};
    use oxidepm_adapter_proto::messages::{method, InvokeOutputParams, OutputStream};
    use oxidepm_adapter_proto::Frame;

    use super::*;

    fn chunks(reply: &Reply) -> Vec<String> {
        let mut chunks = Vec::new();
        reply.write_output(|text| chunks.push(text.to_owned()));
        for chunk in &chunks {
            assert!(chunk.len() <= Limits::PROTOCOL_1.invoke_output_frame);
            Frame::notification(
                method::INVOKE_OUTPUT,
                &InvokeOutputParams {
                    id: u64::MAX,
                    stream: OutputStream::Stdout,
                    text: chunk.clone(),
                },
            )
            .unwrap()
            .encode_limited(Limits::PROTOCOL_1.max_line)
            .unwrap();
        }
        chunks
    }

    #[test]
    fn bulk_items_fit_in_a_few_frames_without_changing_the_text() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let policy = Config::parse("debounce_ms = 0\nrate_limit_secs = 0")
            .unwrap()
            .policy();
        let detail = "é \\\"".repeat(105);
        store
            .update(10, policy, |engine| {
                for id in 1..=257 {
                    engine.observe(
                        Key {
                            kind: "fixture".into(),
                            subject: Subject::App(id),
                        },
                        Some(Sample {
                            label: format!("worker-{id}"),
                            severity: Severity::Warning,
                            value: Reading::Value(1),
                            evidence_ids: vec!["event:1:10".into()],
                            detail: Some(detail.clone()),
                        }),
                        10,
                        policy,
                    );
                }
            })
            .unwrap();
        let reply = Command::Items(None)
            .run(
                &mut store,
                PollStatus {
                    source: Source::Ready,
                    interval: 60,
                    keyring: None,
                },
                10,
                policy,
                false,
            )
            .unwrap();
        let items = reply.data.as_array().unwrap();
        assert_eq!(items.len(), 257);
        let mut expected = String::new();
        for item in items {
            let id = item["id"].as_str().unwrap();
            let label = item["label"].as_str().unwrap();
            writeln!(
                expected,
                "{id}  {label}  open  Warning  1 ({detail})  evidence event:1:10"
            )
            .unwrap();
        }
        let chunks = chunks(&reply);
        assert_eq!(chunks.concat(), expected);
        assert!(chunks.len() <= 8, "{} output frames", chunks.len());
        assert!(chunks.iter().all(|chunk| chunk.ends_with('\n')));
    }

    #[test]
    fn an_oversize_line_keeps_every_byte_in_order() {
        let line = "\0".repeat(65_407) + &"é\\\"".repeat(10_000) + "\n";
        let text = format!("before\n{line}after\n");
        let frames = chunks(&Reply::ok(text.clone(), Value::Null));
        assert!(frames.concat() == text, "the frames changed the reply text");
        assert!(
            frames[0] == "before\n",
            "the first frame crossed a line boundary"
        );
        assert_eq!(frames.len(), 3);
    }

    #[test]
    fn quiet_bar_prints_ok_and_class_ok() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let command = Command::parse(vec!["bar".into()]).ok().unwrap();
        let reply = command
            .run(
                &mut store,
                PollStatus {
                    source: Source::Ready,
                    interval: 60,
                    keyring: None,
                },
                0,
                Config::default().policy(),
                false,
            )
            .unwrap();
        assert_eq!(reply.code, 0);
        assert_eq!(reply.text.lines().count(), 1);
        assert_eq!(
            serde_json::from_str::<Value>(&reply.text).unwrap(),
            reply.data
        );
        assert_eq!(reply.data["text"], "ok");
        assert_eq!(reply.data["class"], "ok");
        assert_eq!(reply.data["items"], json!([]));
    }

    #[test]
    fn usage_lists_stats_and_optional_feedback_notes() {
        let usage = concat!(
            "usage: oxidepm sentinel status | items [ID] | sent | stats | bar | resolve ID [NOTE...] | ",
            "wrong ID [NOTE...] | attach ID EXPLANATION_JSON | ",
    "canary new NAME | canary list | canary remove NAME"
        );
        for invalid in [vec!["wrong".into()], vec!["stats".into(), "extra".into()]] {
            let reply = Command::parse(invalid).err().unwrap();
            assert_eq!(reply.code, 2);
            assert_eq!(reply.data["error"], usage);
        }
        assert!(matches!(
            Command::parse(vec!["stats".into()]),
            Ok(Command::Stats)
        ));
    }

    #[test]
    fn stats_formats_a_fractional_percentage_and_a_rule_without_alerts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("items.json");
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .unwrap()
            .write_all(
                br#"{"engine":{"tracks":{}},"sequence":0,"pending":[],"stats":{
                    "crash_loop":{"sent":3,"resolved":2,"wrong":1},
                    "log_pattern:queue":{"sent":0,"resolved":0,"wrong":1}
                }}"#,
            )
            .unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let reply = Command::Stats
            .run(
                &mut store,
                PollStatus {
                    source: Source::Ready,
                    interval: 60,
                    keyring: None,
                },
                0,
                Config::default().policy(),
                false,
            )
            .unwrap();
        assert_eq!(
            reply.text,
            "crash_loop  sent 3  resolved 2  wrong 1  wrong rate 33.3%\n\
             log_pattern:queue  sent 0  resolved 0  wrong 1  wrong rate n/a\n"
        );
        assert_eq!(
            reply.data,
            json!([
                {"kind": "crash_loop", "sent": 3, "resolved": 2, "wrong": 1, "wrong_rate": 33.3},
                {"kind": "log_pattern:queue", "sent": 0, "resolved": 0, "wrong": 1, "wrong_rate": null}
            ])
        );
    }
}
