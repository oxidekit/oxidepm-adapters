use std::fmt::Write as _;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::json;

use super::hash_file::{self, Failure};
use super::inspect::rows_after;
use super::rows::token;
use super::store::Manifest;
use super::{CommandContext, ResultPage};
use crate::protect::{usage, Reply};

const DEFAULT_BUDGET: u64 = 120;
const MAX_BUDGET: u64 = 240;
const EXIT_MISMATCH: i32 = 4;

pub(super) fn execute(ctx: CommandContext<'_>) -> io::Result<Reply> {
    ctx.args.no_paths("verify")?;
    let lane = ctx.args.value("--lane");
    if let Some(lane) = lane {
        token(lane, "lane", 64)?;
    }
    let after = ctx.args.after()?;
    let budget = ctx
        .args
        .value("--budget-secs")
        .map_or(Some(DEFAULT_BUDGET), |value| value.parse::<u64>().ok())
        .filter(|&value| value <= MAX_BUDGET)
        .ok_or_else(|| {
            usage(format!(
                "--budget-secs must be an integer from 0 to {MAX_BUDGET}"
            ))
        })?;
    let mut report = Report::default();
    let manifest = match Manifest::open(ctx.dir, false) {
        Ok(manifest) => manifest,
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            report.chain_error = Some(error.to_string());
            return Ok(report.reply(ctx.name));
        }
        Err(error) => return Err(error),
    };
    let rows = manifest.into_rows();
    let root = hash_file::open_root(&ctx.root)?;
    let deadline = Instant::now() + Duration::from_secs(budget);
    let within_time = || Instant::now() < deadline;

    let mut last_checked = after.as_deref();
    for row in
        rows_after(&rows, last_checked).filter(|row| lane.is_none_or(|lane| row.lane == lane))
    {
        if !within_time() {
            report.stop(last_checked, &row.path, "time budget reached");
            break;
        }
        let status = if Path::new(&row.path).starts_with(&ctx.relative_cwd) {
            match hash_file::hash(&root, &row.path, Some(row.size), u64::MAX, within_time) {
                Ok((actual, _)) if actual == row.sha256 => None,
                Ok(_) | Err(Failure::Changed) => Some("hash_changed"),
                Err(Failure::Missing) => Some("missing"),
                Err(Failure::NotRegular) => Some("not_regular"),
                Err(Failure::SizeChanged) => Some("size_changed"),
                Err(Failure::Unreadable(_)) => Some("unreadable"),
                Err(Failure::Limit) => {
                    report.stop(last_checked, &row.path, "time budget reached");
                    break;
                }
            }
        } else {
            Some("unreadable")
        };
        if let Some(status) = status {
            if !report
                .mismatches
                .push(json!({"path": row.path, "status": status}))
            {
                report.stop(last_checked, &row.path, "result size limit reached");
                break;
            }
            let _ = writeln!(report.text, "{status}  {:?}", row.path);
        } else {
            report.matched += 1;
        }
        report.checked += 1;
        last_checked = Some(row.path.as_str());
    }
    Ok(report.reply(ctx.name))
}

#[derive(Default)]
struct Report {
    checked: usize,
    matched: usize,
    mismatches: ResultPage,
    next_after: Option<String>,
    next_path: Option<String>,
    stop_reason: Option<&'static str>,
    chain_error: Option<String>,
    text: String,
}

impl Report {
    fn stop(&mut self, last: Option<&str>, next: &str, reason: &'static str) {
        self.next_after = last.map(str::to_owned);
        self.next_path = Some(next.to_owned());
        self.stop_reason = Some(reason);
        let _ = writeln!(self.text, "{reason}. The first unchecked path is {next:?}.");
        if let Some(last) = last {
            let _ = writeln!(self.text, "Continue with --after {last:?}.");
        } else {
            self.text.push_str("Continue without --after.\n");
        }
    }

    fn reply(mut self, root: &str) -> Reply {
        let count = self.mismatches.items.len();
        let complete = self.stop_reason.is_none() && self.chain_error.is_none();
        if let Some(error) = &self.chain_error {
            let _ = writeln!(self.text, "{error}");
        }
        let _ = writeln!(
            self.text,
            "Checked {}. Matched {}. Mismatches {count}.",
            self.checked, self.matched,
        );
        Reply {
            text: self.text,
            data: json!({
                "root": root,
                "complete": complete,
                "checked": self.checked,
                "matched": self.matched,
                "mismatch_count": count,
                "mismatches": self.mismatches.items,
                "next_after": self.next_after,
                "next_path": self.next_path,
                "stop_reason": self.stop_reason,
                "chain_error": self.chain_error,
            }),
            exit_code: if count > 0 || self.chain_error.is_some() {
                EXIT_MISMATCH
            } else {
                i32::from(!complete)
            },
        }
    }
}

pub(crate) fn required_entries_match(
    state: &Path,
    cwd: &Path,
    name: &str,
    paths: &[String],
) -> io::Result<crate::judge::ManifestCheck> {
    use crate::judge::ManifestCheck;

    let (root, relative_cwd, dir) = super::roots::select(state, cwd, name, false)?;
    let manifest = Manifest::open(dir, false)?;
    let root = hash_file::open_root(&root)?;
    let deadline = Instant::now() + Duration::from_secs(DEFAULT_BUDGET);
    for path in paths {
        let Some(row) = manifest.snapshot.rows.get(path) else {
            return Ok(ManifestCheck::Missing);
        };
        if !Path::new(path).starts_with(&relative_cwd) {
            return Ok(ManifestCheck::Unavailable);
        }
        match hash_file::hash(&root, path, Some(row.size), u64::MAX, || {
            Instant::now() < deadline
        }) {
            Ok((actual, _)) if actual == row.sha256 => {}
            Err(Failure::Missing) => return Ok(ManifestCheck::Missing),
            Err(Failure::Unreadable(_) | Failure::Limit) => return Ok(ManifestCheck::Unavailable),
            _ => return Ok(ManifestCheck::Mismatch),
        }
    }
    Ok(ManifestCheck::Matches)
}
