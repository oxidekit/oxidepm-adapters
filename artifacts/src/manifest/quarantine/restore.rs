use std::fmt::Write as _;
use std::fs::File;
use std::io;

use oxidepm_adapter_ledger::files::invalid;
use serde_json::json;

use super::super::rows::normalize_path;
use super::super::store::Manifest;
use super::super::CommandContext;
use super::files::{Check, Location};
use super::history::{Action, Custody, History, Transition};
use super::{complete_move, history, plan, quarantine_path, Outcome, RESULT_ITEMS_BYTES};
use crate::protect::{usage, Reply};
use crate::store::now_ms;

pub(in crate::manifest) fn restore(
    ctx: CommandContext<'_>,
    plan_id: &str,
    path: Option<&str>,
) -> io::Result<Reply> {
    if !plan::valid_id(plan_id) {
        return Err(usage("a quarantine plan id is required"));
    }
    let path = path.map(normalize_path).transpose()?;
    if let Some(path) = &path {
        plan::check_path(path)?;
    }
    let mut manifest = Manifest::open_quarantine(ctx.dir, !ctx.dry_run)?;
    let root = plan::local_root(&ctx.root)?;
    let mut history = history(&mut manifest, &root, ctx.dry_run)?;
    let files = history
        .files
        .get(plan_id)
        .ok_or_else(|| usage("no files in quarantine for that plan"))?;
    let files = if let Some(path) = path {
        vec![files
            .get(&path)
            .ok_or_else(|| usage("the path is not in quarantine for that plan"))?
            .clone()]
    } else {
        files.values().cloned().collect()
    };
    let mut outcome = Outcome::default();
    for file in files {
        let result = restore_file(&mut manifest, &mut history, &root, &file, ctx.dry_run);
        outcome.record(&file.row.path, ctx.dry_run, result)?;
    }
    outcome.reply(plan_id, ctx.dry_run, Action::Restore)
}

fn restore_file(
    manifest: &mut Manifest,
    history: &mut History,
    root: &File,
    file: &Custody,
    dry_run: bool,
) -> Result<(), Check> {
    let path = &file.row.path;
    let target = Location::find(root, path, false, false)?;
    target.vacant()?;
    if manifest.snapshot.rows.contains_key(path) {
        return Err(Check::Skip("manifest row exists"));
    }
    let quarantined = quarantine_path(&file.plan_id, path);
    let source = Location::find(root, &quarantined, true, false)?;
    let checked = source.checked_file(file.expected())?;
    let transition = Transition {
        action: Action::Restore,
        file: file.clone(),
    };
    transition.check_capacity(manifest, history)?;
    if dry_run {
        source.recheck(root, &checked)?;
    } else {
        complete_move(
            manifest,
            history,
            root,
            (&source, &target),
            &checked,
            transition,
        )?;
    }
    Ok(())
}

pub(in crate::manifest) fn list(ctx: CommandContext<'_>) -> io::Result<Reply> {
    let manifest = Manifest::open(ctx.dir, false)?;
    let history = History::read(manifest.dir(), false)?;
    let now = now_ms();
    let mut text = String::new();
    let mut plans = Vec::new();
    for (plan_id, files) in history.files {
        let oldest = files
            .values()
            .map(|file| file.moved_at)
            .min()
            .unwrap_or(now);
        let age_secs = now.saturating_sub(oldest) / 1000;
        let bytes = files.values().try_fold(0u64, |sum, file| {
            sum.checked_add(file.row.size)
                .ok_or_else(|| invalid("quarantine size overflow"))
        })?;
        let _ = writeln!(
            text,
            "{plan_id}  {} files  {bytes} bytes  {age_secs} seconds",
            files.len()
        );
        plans.push(
            json!({"plan_id": plan_id, "files": files.len(), "bytes": bytes, "age_secs": age_secs}),
        );
    }
    if plans.is_empty() {
        text.push_str("No files in quarantine.\n");
    }
    let data = json!({"root": ctx.name, "plans": plans});
    if serde_json::to_vec(&data)?.len() > RESULT_ITEMS_BYTES {
        return Err(invalid("the quarantine list exceeds the result size limit"));
    }
    Ok(Reply::ok(text, data))
}
