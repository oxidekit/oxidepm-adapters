mod files;
mod history;
mod restore;

pub(super) use restore::{list, restore};

use std::fmt::Write as _;
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use oxidepm_adapter_ledger::files::invalid;
use oxidepm_adapter_sdk::Host;
use serde::Serialize;
use serde_json::json;

use super::plan::{self, Plan, SavedPlan, QUARANTINE};
use super::roots::{lock, MANIFEST_LOCK};
use super::store::Manifest;
use super::{CommandContext, RESULT_ITEMS_BYTES};
use crate::approvals::{valid_id, Binding};
use crate::protect::{usage, Judge, Reply};
use crate::resolve::resolve;
use crate::store::{now_ms, Store};
use files::{Check, CheckedFile, Expected, Location};
use history::{Action, Custody, History, Transition};

pub(super) use history::INTENT;

const KIND: &str = "artifacts.prune";

pub(super) fn request(ctx: CommandContext<'_>, host: &Host, plan_id: &str) -> io::Result<Reply> {
    if ctx.dry_run {
        return Err(usage("prune request requires a live invocation"));
    }
    let _lock = lock(&ctx.dir, MANIFEST_LOCK, false, false)?
        .ok_or_else(|| invalid("manifest lock is missing"))?;
    let saved = plan::read(&ctx.dir, &ctx.root, ctx.name, plan_id)?;
    saved.plan.check_age(now_ms())?;
    let approval =
        binding(&saved)?.request(host, "Move the files in this prune plan to quarantine")?;
    let approval_id = approval["id"].as_str().unwrap_or_default();
    Ok(Reply::ok(
        format!("Requested {approval_id} for {plan_id}. Use `oxidepm approvals approve {approval_id}` to approve it.\n"),
        json!({"plan_id": plan_id, "approval": approval}),
    ))
}

fn binding(saved: &SavedPlan) -> io::Result<Binding<'_>> {
    Ok(Binding {
        kind: KIND,
        subject: saved.plan.subject()?,
        digest: &saved.digest,
    })
}

pub(super) fn apply(
    ctx: CommandContext<'_>,
    state: &Path,
    host: &Host,
    plan_id: &str,
    approval_id: &str,
) -> io::Result<Reply> {
    if !valid_id(approval_id) {
        return Err(usage("a valid approval id is required"));
    }
    let mut manifest = Manifest::open_quarantine(ctx.dir, !ctx.dry_run)?;
    let saved = plan::read(manifest.dir(), &ctx.root, ctx.name, plan_id)?;
    saved.plan.check_age(now_ms())?;
    let binding = binding(&saved)?;
    if ctx.dry_run {
        binding.check_approved(host, approval_id)?;
    } else {
        binding.consume(host, approval_id)?;
    }

    let mut outcome = Outcome::default();
    let result = apply_plan(
        &mut manifest,
        state,
        &ctx.root,
        ctx.dry_run,
        plan_id,
        &saved.plan,
        &mut outcome,
    );
    let summary = format!(
        "Artifact prune apply. Planned {}. Moved {}. Would move {}. Skipped {}. Failed {}.",
        saved.plan.entries.len(),
        outcome.done,
        outcome.preview,
        outcome.skipped.len(),
        u8::from(result.is_err())
    );
    let audit = tokio::runtime::Handle::current().block_on(async {
        tokio::time::timeout(Duration::from_secs(5), host.audit_note(summary)).await
    });
    result?;
    audit.map_err(io::Error::other)?.map_err(io::Error::other)?;
    outcome.reply(plan_id, ctx.dry_run, Action::Move)
}

fn apply_plan(
    manifest: &mut Manifest,
    state: &Path,
    root_path: &Path,
    dry_run: bool,
    plan_id: &str,
    plan: &Plan,
    outcome: &mut Outcome,
) -> io::Result<()> {
    let (_protection_lock, protections) = Store::open(state).locked_list(!dry_run)?;
    let judge = Judge::new(&protections)?;
    for entry in &plan.entries {
        let resolved = resolve(root_path, &entry.path)?;
        if manifest
            .snapshot
            .rows
            .get(&entry.path)
            .is_some_and(plan::protected_row)
            || !plan::check_unprotected(&judge, &resolved)?
        {
            return Err(usage("the prune plan contains a protected artifact"));
        }
    }
    let root = plan::local_root(root_path)?;
    let root_device = root.metadata()?.dev();
    let mut history = history(manifest, &root, dry_run)?;
    for entry in &plan.entries {
        let result = (|| {
            let row = manifest
                .snapshot
                .rows
                .get(&entry.path)
                .ok_or(Check::Skip("missing"))?;
            if row.sha256 != entry.sha256
                || row.size != entry.size
                || row.retention_class != entry.rule
            {
                return Err(Check::Skip("changed"));
            }
            if entry.dev != root_device {
                return Err(Check::Skip("shared"));
            }
            let source = Location::find(&root, &entry.path, false, false)?;
            let checked = source.checked_file(Expected {
                dev: entry.dev,
                ino: entry.ino,
                size: entry.size,
                sha256: &row.sha256,
                mtime: Some((entry.mtime, entry.mtime_nsec)),
            })?;
            let destination = quarantine_path(plan_id, &entry.path);
            let transition = Transition {
                action: Action::Move,
                file: Custody {
                    plan_id: plan_id.into(),
                    dev: entry.dev,
                    ino: entry.ino,
                    moved_at: now_ms(),
                    row: row.clone(),
                },
            };
            transition.check_capacity(manifest, &history)?;
            if dry_run {
                source.recheck(&root, &checked)?;
            }
            let target = match Location::find(&root, &destination, true, !dry_run) {
                Ok(target) => target,
                Err(Check::Skip("missing")) if dry_run => return Ok(()),
                Err(error) => return Err(error),
            };
            target.vacant()?;
            if !dry_run {
                complete_move(
                    manifest,
                    &mut history,
                    &root,
                    (&source, &target),
                    &checked,
                    transition,
                )?;
            }
            Ok(())
        })();
        outcome.record(&entry.path, dry_run, result)?;
    }
    Ok(())
}

fn quarantine_path(plan_id: &str, path: &str) -> String {
    format!("{QUARANTINE}/{plan_id}/{path}")
}

fn complete_move(
    manifest: &mut Manifest,
    history: &mut History,
    root: &File,
    (from, to): (&Location<'_>, &Location<'_>),
    checked: &CheckedFile,
    transition: Transition,
) -> Result<(), Check> {
    transition.stage(manifest.dir())?;
    match from.move_to(root, to, checked) {
        Ok(()) => transition.finish(manifest, history)?,
        Err(error @ Check::Skip(_)) => {
            Transition::clear(manifest.dir())?;
            return Err(error);
        }
        Err(error) => return Err(error),
    }
    Ok(())
}

fn history(manifest: &mut Manifest, root: &File, dry_run: bool) -> io::Result<History> {
    let intent = Transition::intent(manifest.dir())?;
    if dry_run && intent.is_some() {
        return Err(invalid(
            "an interrupted quarantine operation needs a live invocation",
        ));
    }
    let mut history = History::read(manifest.dir(), intent.is_some())?;
    if let Some(intent) = intent {
        recover(manifest, &mut history, root, intent)?;
    }
    Ok(history)
}

fn recover(
    manifest: &mut Manifest,
    history: &mut History,
    root: &File,
    intent: Transition,
) -> io::Result<()> {
    let path = &intent.file.row.path;
    let quarantined = quarantine_path(&intent.file.plan_id, path);
    let expected = intent.file.expected();
    let contains = |path, private| match Location::find(root, path, private, false)
        .and_then(|location| location.contains(expected))
    {
        Ok(matches) => Ok(matches),
        Err(Check::Skip(_)) => Ok(false),
        Err(Check::Error(error)) => Err(error),
    };
    let (original, quarantine) = (contains(path, false)?, contains(&quarantined, true)?);
    match (&intent.action, original, quarantine) {
        (Action::Move, false, true) | (Action::Restore, true, false) => {
            intent.finish(manifest, history)
        }
        (Action::Move, true, false) | (Action::Restore, false, true) => {
            Transition::clear(manifest.dir())
        }
        _ => Err(invalid(
            "could not locate the file from an interrupted quarantine operation",
        )),
    }
}

#[derive(Serialize)]
struct Skipped {
    path: String,
    reason: &'static str,
}

#[derive(Default)]
struct Outcome {
    done: usize,
    preview: usize,
    skipped: Vec<Skipped>,
}

impl Outcome {
    fn record(&mut self, path: &str, dry_run: bool, result: Result<(), Check>) -> io::Result<()> {
        match result {
            Ok(()) if dry_run => self.preview += 1,
            Ok(()) => self.done += 1,
            Err(Check::Skip(reason)) => self.skipped.push(Skipped {
                path: path.into(),
                reason,
            }),
            Err(Check::Error(error)) => return Err(io::Error::other(format!("{path:?}: {error}"))),
        }
        Ok(())
    }

    fn reply(&self, plan_id: &str, dry_run: bool, action: Action) -> io::Result<Reply> {
        let (done, preview, verb, past) = match action {
            Action::Move => ("moved", "would_move", "move", "Moved"),
            Action::Restore => ("restored", "would_restore", "restore", "Restored"),
        };
        let mut text = if dry_run {
            format!("Dry run. Would {verb} {} files.\n", self.preview)
        } else {
            format!("{past} {} files.\n", self.done)
        };
        for item in &self.skipped {
            let _ = writeln!(text, "Skipped {:?}: {}", item.path, item.reason);
        }
        let data = json!({
            "plan_id": plan_id, "dry_run": dry_run, (done): self.done,
            (preview): self.preview, "skipped": self.skipped,
        });
        if serde_json::to_vec(&data)?.len() > RESULT_ITEMS_BYTES {
            return Err(invalid(
                "the quarantine result exceeds the result size limit",
            ));
        }
        Ok(Reply::ok(text, data))
    }
}
