use std::fmt::Write;
use std::io;
use std::path::Path;

use oxidepm_adapter_ledger::{Change, Operation, RowState, Store};
use serde::Serialize;
use serde_json::{json, Value};

const HELP: &str = "Usage: oxidepm ledger COMMAND NAME [ARGUMENTS]\n\
    show NAME [--after ID]\n\
    add NAME ROW_JSON\n\
    set NAME ROW_JSON\n\
    undo NAME ID\n\
    history NAME [--after SEQUENCE]\n\
    verify NAME\n";

// Leave room for the response envelope under the adapter protocol's frame limit.
const PAGE_BYTES: usize = 192 * 1024;
const PAGE_ITEMS: usize = 100;

pub struct Reply {
    pub text: String,
    pub data: Value,
}

pub fn execute(state: &Path, argv: &[String], dry_run: bool) -> io::Result<Reply> {
    let args: Vec<_> = argv.iter().map(String::as_str).collect();
    if matches!(args.as_slice(), [] | ["help" | "-h" | "--help"]) {
        return Ok(Reply {
            text: HELP.into(),
            data: json!({"usage": HELP}),
        });
    }
    let [command, name, rest @ ..] = args.as_slice() else {
        return Err(usage());
    };
    let store = Store::open(state, name)?;
    match (*command, rest) {
        ("add" | "set", [input]) => {
            let row = serde_json::from_str(input).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid row JSON: {error}"),
                )
            })?;
            let change = if *command == "add" {
                Change::Add(row)
            } else {
                Change::Set(row)
            };
            update(&store, name, change, dry_run)
        }
        ("undo", [id]) => update(&store, name, Change::Undo((*id).into()), dry_run),
        ("show", [] | ["--after", _]) => show(&store, name, rest.get(1).copied().unwrap_or("")),
        ("history", [] | ["--after", _]) => {
            let after = rest
                .get(1)
                .map_or(Ok(0), |value| value.parse::<u64>())
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--after requires a history sequence",
                    )
                })?;
            history(&store, name, after)
        }
        ("verify", []) => {
            let records = store.read()?.snapshot.history_len;
            Ok(Reply {
                text: format!("{name}: verified {records} history records.\n"),
                data: json!({"name": name, "verified": true, "records": records}),
            })
        }
        _ => Err(usage()),
    }
}

fn update(store: &Store, name: &str, change: Change, dry_run: bool) -> io::Result<Reply> {
    let record = store.change(change, dry_run)?;
    let action = operation(record.entry.operation);
    let text = if dry_run {
        format!("{name}: would {action} row {}.\n", record.entry.row_id)
    } else {
        format!(
            "{name}: recorded {action} of row {}.\n",
            record.entry.row_id
        )
    };
    Ok(Reply {
        text,
        data: json!({"name": name, "dry_run": dry_run, "record": record}),
    })
}

fn show(store: &Store, name: &str, after: &str) -> io::Result<Reply> {
    let snapshot = store.read()?.snapshot;
    let progress = snapshot.percent();
    let (rows, more) = page(snapshot.rows.values().filter(|row| row.id.as_str() > after))?;
    let next_after = more.then(|| rows.last().expect("nonempty page").id.as_str());
    let mut text = format!(
        "{name}: {progress}% complete (road {})\n",
        snapshot.road_version
    );
    for row in &rows {
        use RowState::{Done, Open, Running};
        let state = match row.state {
            Open => "open",
            Running => "running",
            Done => "done",
        };
        let title: String = row
            .title
            .chars()
            .flat_map(char::escape_debug)
            .take(100)
            .collect();
        writeln!(text, "{}  {state}  {}/10  {title}", row.id, row.steps).expect("write to string");
    }
    if let Some(next) = next_after {
        writeln!(text, "More rows available with --after {next}.").expect("write to string");
    }
    Ok(Reply {
        text,
        data: json!({
            "name": name, "road_version": snapshot.road_version, "percent": progress,
            "rows": rows, "next_after": next_after
        }),
    })
}

fn history(store: &Store, name: &str, after: u64) -> io::Result<Reply> {
    let ledger = store.read()?;
    let (records, more) = page(
        ledger
            .records
            .iter()
            .filter(|record| record.entry.sequence > after),
    )?;
    let next_after = more.then(|| records.last().expect("nonempty page").entry.sequence);
    let mut text = format!("{name}: {} history records\n", ledger.snapshot.history_len);
    for record in &records {
        let entry = &record.entry;
        writeln!(
            text,
            "#{}  {}  {}",
            entry.sequence,
            operation(entry.operation),
            entry.row_id
        )
        .expect("write to string");
    }
    if let Some(next) = next_after {
        writeln!(text, "More records available with --after {next}.").expect("write to string");
    }
    Ok(Reply {
        text,
        data: json!({"name": name, "records": records, "next_after": next_after}),
    })
}

fn page<'a, T: Serialize + 'a>(
    values: impl Iterator<Item = &'a T>,
) -> io::Result<(Vec<&'a T>, bool)> {
    let mut page = Vec::new();
    let mut bytes = 0;
    for value in values {
        bytes += serde_json::to_vec(value)?.len() + 1;
        if page.len() == PAGE_ITEMS || bytes > PAGE_BYTES {
            return Ok((page, true));
        }
        page.push(value);
    }
    Ok((page, false))
}

fn operation(op: Operation) -> &'static str {
    match op {
        Operation::Add => "add",
        Operation::Set => "set",
        Operation::Undo => "undo",
    }
}

fn usage() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, HELP)
}
