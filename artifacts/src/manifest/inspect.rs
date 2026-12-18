use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;
use std::ops::Bound::{Excluded, Unbounded};

use oxidepm_adapter_ledger::journal::hash;
use oxidepm_adapter_proto::messages::ActorView;
use serde_json::json;

use super::plan;
use super::rows::{root_relative, token, Kind, Row};
use super::store::{Manifest, Op};
use super::{CommandContext, ResultPage};
use crate::protect::{require_human, usage, Reply};

pub(super) fn list(ctx: CommandContext<'_>) -> io::Result<Reply> {
    let args = &ctx.args;
    args.no_paths("list")?;
    let lane = args.value("--lane");
    let retention_class = args.value("--class");
    let kind: Option<Kind> = args.parse_value("--kind")?;
    let after = args.after()?;
    if let Some(lane) = lane {
        token(lane, "lane", 64)?;
    }
    if let Some(class) = retention_class {
        token(class, "retention class", 32)?;
    }

    let manifest = Manifest::open(ctx.dir, false)?;
    let mut page = ResultPage::default();
    let mut text = String::new();
    let mut last = None;
    let mut next_after = None;
    for row in rows_after(&manifest.snapshot.rows, after.as_deref()).filter(|row| {
        lane.is_none_or(|lane| row.lane == lane)
            && retention_class.is_none_or(|class| row.retention_class == class)
            && kind.is_none_or(|kind| row.kind == kind)
    }) {
        if page.items.len() == 100 || !page.push(serde_json::to_value(row)?) {
            next_after = last;
            break;
        }
        let _ = writeln!(
            text,
            "{:?}  {} bytes  {}  {}  {}",
            row.path, row.size, row.sha256, row.lane, row.retention_class
        );
        last = Some(row.path.as_str());
    }
    if page.items.is_empty() {
        text.push_str("No matching artifacts.\n");
    }
    if let Some(after) = next_after {
        let _ = writeln!(text, "More rows. Continue with --after {after:?}.");
    }
    Ok(Reply::ok(
        text,
        json!({"root": ctx.name, "rows": page.items, "next_after": next_after}),
    ))
}

pub(super) fn show_or_remove(
    ctx: CommandContext<'_>,
    actor: &ActorView,
    remove: bool,
) -> io::Result<Reply> {
    let [path] = ctx.args.paths.as_slice() else {
        return Err(usage("give exactly one path"));
    };
    let path = root_relative(&ctx.relative_cwd, path)?;
    let mut manifest = Manifest::open(ctx.dir, remove && !ctx.dry_run)?;
    let row = manifest
        .snapshot
        .rows
        .get(&path)
        .ok_or_else(|| usage(format!("no artifact at {path:?}")))?;
    if !remove {
        return Ok(Reply::ok(
            format!("{}\n", serde_json::to_string_pretty(row)?),
            json!({"root": ctx.name, "row": row}),
        ));
    }
    if plan::protected_row(row) {
        require_human(actor, "remove a protected or human-verified artifact")?;
    }

    let data = json!({"root": ctx.name, "row": row, "dry_run": ctx.dry_run});
    manifest.change(Op::Remove, row.clone())?;
    let action = if ctx.dry_run {
        "Would remove"
    } else {
        "Removed"
    };
    Ok(Reply::ok(
        format!("{action} {path:?} from the manifest.\n"),
        data,
    ))
}

pub(super) fn head(ctx: CommandContext<'_>) -> io::Result<Reply> {
    ctx.args.no_paths("head")?;
    let manifest = Manifest::open(ctx.dir, false)?;
    let head = &manifest.snapshot.head;
    let sha256 = head.sha256.clone().unwrap_or_else(|| hash(b""));
    let evidence = json!({
        "kind": "manifest",
        "ref": format!("{}/{}", ctx.name, &sha256[..12]),
        "sha256": sha256,
    });
    Ok(Reply::ok(
        format!("{sha256}  {} records\n{evidence}\n", head.records),
        json!({"root": ctx.name, "sha256": sha256, "records": head.records, "evidence": evidence}),
    ))
}

pub(super) fn rows_after<'a>(
    rows: &'a BTreeMap<String, Row>,
    after: Option<&str>,
) -> impl Iterator<Item = &'a Row> {
    rows.range::<str, _>((after.map_or(Unbounded, Excluded), Unbounded))
        .map(|(_, row)| row)
}
