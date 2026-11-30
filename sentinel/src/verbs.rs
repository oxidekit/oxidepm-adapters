use oxidepm_adapter_proto::messages::InvokeResult;
use oxidepm_adapter_sdk::Output;
use oxidepm_adapter_sentinel::delta::{Feedback, Item, Policy};
use oxidepm_adapter_sentinel::store::Store;
use serde::Serialize;
use serde_json::{json, Value};

const USAGE: &str = "usage: oxidepm sentinel status | items | sent | resolve ID | wrong ID";

pub enum Command {
    Status,
    Items,
    Sent,
    Feedback { id: String, state: Feedback },
    Help,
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

impl Command {
    pub fn parse(args: Vec<String>) -> Result<Self, Reply> {
        match args.as_slice() {
            [op] if op == "status" => Ok(Self::Status),
            [op] if op == "items" => Ok(Self::Items),
            [op] if op == "sent" => Ok(Self::Sent),
            [op, id] if op == "resolve" || op == "wrong" => Ok(Self::Feedback {
                id: id.clone(),
                state: if op == "resolve" {
                    Feedback::Resolved
                } else {
                    Feedback::Wrong
                },
            }),
            [op] if matches!(op.as_str(), "help" | "--help" | "-h") => Ok(Self::Help),
            _ => Err(Reply::error(2, USAGE)),
        }
    }

    pub fn run(
        self,
        store: &mut Store,
        source: Source,
        interval: u32,
        now: u64,
        policy: Policy,
        dry_run: bool,
    ) -> std::io::Result<Reply> {
        Ok(match self {
            Self::Status => {
                let open = store
                    .engine()
                    .items()
                    .filter(|(_, feedback)| feedback.is_none())
                    .count();
                Reply::ok(
                    format!(
                        "Daemon status: {} (polls every {interval}s)\nOpen items: {open}\nLedger entries: {} (would publish)\n",
                        source.as_str(),
                        store.records().len(),
                    ),
                    json!({
                        "source": source, "poll_interval_secs": interval, "open_items": open,
                        "ledger_entries": store.records().len(), "disposition": "would_publish"
                    }),
                )
            }
            Self::Items => {
                let items: Vec<_> = store
                    .engine()
                    .items()
                    .map(|(item, feedback)| ItemEntry { item, feedback })
                    .collect();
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
                    use std::fmt::Write as _;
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
                }
                if items.is_empty() && matches!(source, Source::Ready) {
                    text = "No items.\n".into();
                }
                Reply::ok(text, json!(items))
            }
            Self::Sent => {
                let records = store.records();
                let mut text = String::new();
                for record in records {
                    use std::fmt::Write as _;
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
            Self::Feedback { id, state } => {
                let found = if dry_run {
                    store.engine().items().any(|(item, _)| item.id == id)
                } else {
                    store.update(now, policy, |engine| {
                        engine.feedback(&id, state, now, policy)
                    })?
                };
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
            Self::Help => Reply::ok(format!("{USAGE}\n"), json!({"usage": USAGE})),
        })
    }
}

fn reading(item: &Item) -> String {
    let Some(value) = item.sample.value.numeric() else {
        return "unknown".into();
    };
    if item.key.kind.starts_with("log_pattern:") || item.key.kind == "login_breaker" {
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
        _ => value.to_string(),
    }
}

#[derive(Serialize)]
struct ItemEntry<'a> {
    #[serde(flatten)]
    item: &'a Item,
    feedback: Option<Feedback>,
}

pub struct Reply {
    code: i32,
    text: String,
    data: Value,
}

impl Reply {
    fn ok(text: String, data: Value) -> Self {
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
        let mut rest = self.text.as_str();
        while !rest.is_empty() {
            let (chunk, next) = rest.split_at(rest.floor_char_boundary(16 * 1024));
            if self.code == 0 {
                out.stdout(chunk);
            } else {
                out.stderr(chunk);
            }
            rest = next;
        }
        InvokeResult {
            exit_code: self.code,
            result: Some(self.data),
        }
    }
}
