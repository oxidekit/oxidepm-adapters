use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io;

use oxidepm_adapter_proto::messages::ActorView;
use serde_json::json;

use super::hash_file::{self, Failure};
use super::rows::{check_note, root_relative, token, Kind, ProofClass, Row};
use super::store::{Manifest, Op, MAX_ROWS};
use super::{Arguments, CommandContext, RESULT_ITEMS_BYTES};
use crate::protect::{require_human, usage, Reply};
use crate::store::now_ms;

const MAX_PATHS: usize = 64;
const MAX_HASH_BYTES: u64 = 16 * 1024 * 1024 * 1024;

pub(super) fn execute(ctx: CommandContext<'_>, actor: &ActorView) -> io::Result<Reply> {
    let args = &ctx.args;
    if args.paths.is_empty() || args.paths.len() > MAX_PATHS {
        return Err(usage(format!("give 1 to {MAX_PATHS} paths")));
    }
    let kind: Kind = args.parse_value("--kind")?.unwrap_or_default();
    let proof_class: ProofClass = args.parse_value("--proof")?.unwrap_or_default();
    if matches!(proof_class, ProofClass::PlayerSeen | ProofClass::OwnerSeen) {
        require_human(actor, "set a human proof class")?;
    }
    let lane = args.value("--lane").unwrap_or("default");
    let retention_class = args.value("--class").unwrap_or("default");
    let note = args.value("--note");
    token(lane, "lane", 64)?;
    token(retention_class, "retention class", 32)?;
    check_note(note)?;

    let inputs = paths(args, &ctx)?;
    let mut manifest = Manifest::open(ctx.dir, !ctx.dry_run)?;
    let root = hash_file::open_root(&ctx.root)?;
    let mut bytes_hashed = 0;
    let mut result_bytes = RESULT_ITEMS_BYTES;
    let mut rows = Vec::new();
    let mut stop = None;
    for (supplied, path) in inputs {
        // The result includes the path, operation, size and SHA-256 for each completed file.
        let result_size = serde_json::to_string(&path)?.len() + 160;
        if result_size > result_bytes {
            stop = Some((supplied, "result size limit reached"));
            break;
        }
        let (sha256, size) =
            match hash_file::hash(&root, &path, None, MAX_HASH_BYTES - bytes_hashed, || true) {
                Ok(result) => result,
                Err(Failure::Limit) => {
                    stop = Some((supplied, "16 GiB hashing limit reached"));
                    break;
                }
                Err(error) => return Err(error.error(&path)),
            };
        result_bytes -= result_size;
        bytes_hashed += size;
        rows.push(Row {
            path,
            sha256,
            size,
            kind,
            lane: lane.into(),
            created: now_ms(),
            retention_class: retention_class.into(),
            proof_class,
            protected: args.flag("--protected"),
            note: note.map(str::to_owned),
        });
    }

    let current = &manifest.snapshot.rows;
    let mut new_rows = 0;
    let mut pending = Vec::new();
    for mut row in rows {
        let op = match current.get(&row.path) {
            Some(previous) if previous.sha256 == row.sha256 => None,
            Some(previous) if args.flag("--update") => {
                if matches!(
                    previous.proof_class,
                    ProofClass::PlayerSeen | ProofClass::OwnerSeen
                ) && row.proof_class != previous.proof_class
                {
                    require_human(actor, "change a human proof class")?;
                }
                row.created = previous.created;
                row.protected |= previous.protected;
                Some(Op::Update)
            }
            Some(_) => {
                return Err(usage(format!(
                    "{:?} changed. Use --update to record the new bytes.",
                    row.path
                )))
            }
            None => {
                new_rows += 1;
                Some(Op::Add)
            }
        };
        pending.push((op, row));
    }
    if current.len() + new_rows > MAX_ROWS {
        return Err(usage(format!("the manifest holds at most {MAX_ROWS} rows")));
    }

    let mut text = String::new();
    let mut changes = Vec::new();
    for (op, row) in pending {
        let label = op.map_or("unchanged", Op::as_str);
        let prefix = if ctx.dry_run && op.is_some() {
            "would "
        } else {
            ""
        };
        let _ = writeln!(
            text,
            "{prefix}{label} {:?}  {} bytes  {}",
            row.path, row.size, row.sha256
        );
        changes
            .push(json!({"op": label, "path": row.path, "sha256": row.sha256, "size": row.size}));
        if let Some(op) = op {
            manifest.change(op, row)?;
        }
    }
    if let Some((path, reason)) = stop {
        let _ = writeln!(text, "{reason}. The first unprocessed path is {path:?}.");
    }
    Ok(Reply {
        text,
        data: json!({
            "root": ctx.name,
            "dry_run": ctx.dry_run,
            "changes": changes,
            "bytes_hashed": bytes_hashed,
            "next_path": stop.map(|(path, _)| path),
            "limit": stop.map(|(_, reason)| reason),
        }),
        exit_code: i32::from(stop.is_some()),
    })
}

fn paths<'a>(args: &Arguments<'a>, ctx: &CommandContext<'a>) -> io::Result<Vec<(&'a str, String)>> {
    let mut seen = BTreeSet::new();
    let mut paths = Vec::new();
    for raw in &args.paths {
        let path = root_relative(&ctx.relative_cwd, raw)?;
        if seen.insert(path.clone()) {
            paths.push((*raw, path));
        }
    }
    Ok(paths)
}
