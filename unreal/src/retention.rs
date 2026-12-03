//! Preview and apply approved Unreal package retention.

mod archives;

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use chrono::Utc;
use oxidepm_adapter_proto::messages::{InvokeParams, InvokeResult};
use oxidepm_adapter_proto::Limits;
use oxidepm_adapter_runs_kit::approval::HostCall;
use oxidepm_adapter_sdk::Output;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::package::record;
use crate::validate::Limit;

use archives::{Root, Snapshot};

const USAGE: &str = "usage: unreal-package retain plan --archive-root DIR [--keep-last N]
       unreal-package retain list --archive-root DIR
";
const DEFAULT_KEEP: usize = 3;
// Leave room for the protocol envelope and the fields outside the plan.
const MAX_PLAN_BYTES: usize = Limits::PROTOCOL_1.max_line - 4096;
const OUTPUT_CHUNK_BYTES: usize = 32 * 1024;

enum Command<'a> {
    Help,
    Plan(&'a str, usize),
    List(&'a str),
}

impl<'a> Command<'a> {
    fn parse(args: &'a [String]) -> Result<Self, Failure> {
        match args {
            [] => Ok(Self::Help),
            [flag] if flag == "--help" || flag == "-h" => Ok(Self::Help),
            [verb, flag, root, rest @ ..] if verb == "plan" && flag == "--archive-root" => {
                let keep = match rest {
                    [] => DEFAULT_KEEP,
                    [flag, count] if flag == "--keep-last" => keep_count(count)?,
                    _ => return Err(Failure::input(USAGE)),
                };
                Ok(Self::Plan(root, keep))
            }
            [verb, flag, count, root_flag, root]
                if verb == "plan" && flag == "--keep-last" && root_flag == "--archive-root" =>
            {
                Ok(Self::Plan(root, keep_count(count)?))
            }
            [verb, flag, root] if verb == "list" && flag == "--archive-root" => {
                Ok(Self::List(root))
            }
            _ => Err(Failure::input(USAGE)),
        }
    }
}

fn keep_count(value: &str) -> Result<usize, Failure> {
    value
        .parse()
        .ok()
        .filter(|count| (1..=100).contains(count))
        .ok_or_else(|| Failure::input("--keep-last must be an integer from 1 to 100"))
}

struct Failure {
    code: i32,
    message: String,
}

impl Failure {
    fn input(message: impl Into<String>) -> Self {
        Self {
            code: 2,
            message: message.into(),
        }
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self {
            code: 1,
            message: error.to_string(),
        }
    }
}

#[derive(Deserialize, Serialize)]
struct RetentionPlan {
    id: String,
    archive_root: PathBuf,
    created_ms: i64,
    keep_last: usize,
    #[serde(flatten)]
    snapshot: Snapshot,
}

struct Store(File);

impl Store {
    fn open(state: &Path, create: bool) -> io::Result<Self> {
        let dir = record::open_below(state, &state.join("unreal/retention"), create, true)?;
        Ok(Self(dir))
    }

    fn filename(id: &str) -> String {
        format!("plan-{id}.json")
    }

    fn save(&self, id: &str, fields: &Value) -> io::Result<()> {
        record::publish(&self.0, &Self::filename(id), fields, 0o600, false)?;
        Ok(())
    }
}

struct Retention<'a> {
    cwd: PathBuf,
    state: &'a Path,
    dry_run: bool,
    limit: Limit<'a>,
    out: &'a Output,
}

impl Retention<'_> {
    fn open_root(&self, path: &str) -> Result<Root, Failure> {
        if path.is_empty() {
            return Err(Failure::input("archive root is required"));
        }
        Root::open(&self.cwd, Path::new(path))
            .map_err(|error| Failure::input(format!("archive root: {error}")))
    }

    fn snapshot(&self, path: &str, keep_last: usize) -> Result<(PathBuf, Snapshot), Failure> {
        let root = self.open_root(path)?;
        root.lock(false)?;
        let snapshot = archives::scan(&root, keep_last, self.limit)?;
        root.check_identity(&self.cwd)?;
        Ok((root.path, snapshot))
    }

    fn list(&self, path: &str, keep_last: usize) -> Result<Value, Failure> {
        let (root, snapshot) = self.snapshot(path, keep_last)?;
        let total = total_bytes(&snapshot)?;
        let mut data = serde_json::to_value(&snapshot).map_err(io::Error::from)?;
        data["ok"] = json!(true);
        data["archive_root"] = json!(root);
        data["keep_last"] = json!(keep_last);
        data["total_bytes"] = json!(total);
        check_reply_size(&data)?;
        self.print_snapshot(&snapshot, total);
        Ok(data)
    }

    fn preview(&self, path: &str, keep_last: usize) -> Result<Value, Failure> {
        let (root, snapshot) = self.snapshot(path, keep_last)?;
        let total = total_bytes(&snapshot)?;
        let created_ms = Utc::now().timestamp_millis();
        let plan = RetentionPlan {
            id: format!("ret-{created_ms}-{}", record::nonce()?),
            archive_root: root,
            created_ms,
            keep_last,
            snapshot,
        };
        let fields = serde_json::to_value(&plan).map_err(io::Error::from)?;
        check_reply_size(&fields)?;
        Store::open(self.state, true)?.save(&plan.id, &fields)?;
        self.print_snapshot(&plan.snapshot, total);
        self.out.stdout(format!("plan {}\n", plan.id));
        Ok(json!({"ok": true, "dry_run": true, "plan": fields, "total_bytes": total}))
    }

    fn print_snapshot(&self, snapshot: &Snapshot, total: u64) {
        let mut output = String::new();
        for entry in &snapshot.kept {
            output.push_str(&format!("kept {:?} ({})\n", entry.name, entry.reason));
        }
        for entry in &snapshot.foreign {
            output.push_str(&format!("foreign {:?} ({})\n", entry.name, entry.reason));
        }
        for candidate in &snapshot.candidates {
            output.push_str(&format!(
                "candidate {:?}: {} bytes, {} files ({})\n",
                candidate.name, candidate.bytes, candidate.files, candidate.reason
            ));
        }
        output.push_str(&format!(
            "total: {} candidate folders, {} bytes\n",
            snapshot.candidates.len(),
            total,
        ));
        let mut remaining = output.as_str();
        while !remaining.is_empty() {
            let end = remaining.floor_char_boundary(OUTPUT_CHUNK_BYTES);
            let (chunk, rest) = remaining.split_at(end);
            self.out.stdout(chunk);
            remaining = rest;
        }
    }

    fn dispatch(&self, command: Command<'_>) -> Result<InvokeResult, Failure> {
        let value = match command {
            Command::Help => {
                self.out.stdout(USAGE);
                json!({"usage": USAGE})
            }
            Command::Plan(root, count) if self.dry_run => self.list(root, count)?,
            Command::Plan(root, count) => self.preview(root, count)?,
            Command::List(root) => self.list(root, DEFAULT_KEEP)?,
        };
        Ok(InvokeResult {
            exit_code: 0,
            result: Some(value),
        })
    }
}

fn total_bytes(snapshot: &Snapshot) -> io::Result<u64> {
    snapshot
        .candidates
        .iter()
        .try_fold(0u64, |total, candidate| {
            total
                .checked_add(candidate.bytes)
                .ok_or_else(|| io::Error::other("total candidate size is too large"))
        })
}

fn check_reply_size(value: &Value) -> io::Result<()> {
    if serde_json::to_vec(value)?.len() > MAX_PLAN_BYTES {
        return Err(io::Error::other(
            "archive root listing is too large for a retention reply",
        ));
    }
    Ok(())
}

pub fn invoke(
    args: &[String],
    call: &InvokeParams,
    state: &Path,
    _host: &dyn HostCall,
    out: &Output,
    stop: &AtomicBool,
) -> InvokeResult {
    let result = (|| {
        let command = Command::parse(args)?;
        let cwd = Path::new(&call.cwd).canonicalize()?;
        let retention = Retention {
            cwd,
            state,
            dry_run: call.dry_run,
            limit: Limit {
                stop,
                deadline: Instant::now() + Duration::from_secs(3500),
            },
            out,
        };
        retention.dispatch(command)
    })();
    match result {
        Ok(reply) => reply,
        Err(error) => {
            out.stderr(format!("unreal-package: {}\n", error.message));
            InvokeResult {
                exit_code: error.code,
                result: Some(json!({"ok": false, "error": error.message})),
            }
        }
    }
}
