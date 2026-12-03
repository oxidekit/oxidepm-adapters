//! Run a campaign one call budget at a time.

mod protected;
mod report;
pub mod state;

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Instant;

use oxidepm_adapter_proto::messages::InvokeParams;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::caps::{CapKind, Caps, Ended, MoneyCap};
use crate::exec::{resolve, run_row_with_stop, Env};
use crate::files::{invalid, open_private, private_dir};
use crate::line_judge::{judge_row, FailureCode, RowInput, RowVerdict};
use crate::record::{new_run_id, now_ms, scope_hash, Identity, Record, State, Store};
use crate::skeleton::{self, CampaignLock, Outcome, Phases, Request, RunError, Verdict};
use crate::spec::{Row, Spec, MAX_ROW_SECS};
use crate::summary::SummaryRow;
use crate::verbs::{log_name, log_sha256, usage, Reply};
use crate::STOPPING;

use self::report::{finalize, reply, report};
use self::state::{Campaign, CampaignFiles, RowState, RowStatus, Status};

const USAGE: &str =
    "usage: runs-campaign start SPEC [--budget SECS] [--only AREA[,AREA]] | step NAME [--budget SECS] | resume NAME [--budget SECS] [--only AREA[,AREA]] [--rerun-interrupted] | stop NAME | status NAME | report NAME";
const ROW_VERB: &str = "campaign-row";
const CAMPAIGN_VERB: &str = "runs-campaign";
const DEFAULT_BUDGET: u64 = 3000;

struct Options<'a> {
    action: &'a str,
    budget: u64,
    rerun_interrupted: bool,
    only: Option<&'a str>,
}

impl<'a> Options<'a> {
    fn parse(argv: &'a [String]) -> io::Result<(&'a str, Self)> {
        let [action, name, flags @ ..] = argv else {
            return Err(usage(USAGE));
        };
        let mut options = Self {
            action,
            budget: DEFAULT_BUDGET,
            rerun_interrupted: false,
            only: None,
        };
        let mut flags = flags.iter();
        let mut budget_set = false;
        while let Some(flag) = flags.next() {
            match flag.as_str() {
                "--budget"
                    if !budget_set && matches!(action.as_str(), "start" | "step" | "resume") =>
                {
                    options.budget = flags
                        .next()
                        .and_then(|value| value.parse().ok())
                        .filter(|n| (1..=MAX_ROW_SECS).contains(n))
                        .ok_or_else(|| usage("--budget must be 1 to 3300 seconds"))?;
                    budget_set = true;
                }
                "--only"
                    if matches!(action.as_str(), "start" | "resume") && options.only.is_none() =>
                {
                    options.only = Some(flags.next().ok_or_else(|| usage(USAGE))?);
                }
                "--rerun-interrupted" if action == "resume" && !options.rerun_interrupted => {
                    options.rerun_interrupted = true;
                }
                _ => return Err(usage(USAGE)),
            }
        }
        Ok((name, options))
    }
}

pub(crate) fn invoke(state_dir: &Path, call: &InvokeParams) -> io::Result<Reply> {
    let clock = Instant::now();
    let (arg, options) = Options::parse(&call.argv)?;
    let Options { action, budget, .. } = options;
    if matches!(action, "status" | "report") {
        let files = CampaignFiles::new(&state_dir.join("runs"), arg)?;
        return report(state_dir, &files.read()?);
    }
    if action == "stop" {
        return stop(state_dir, arg, call.dry_run);
    }
    if !matches!(action, "start" | "step" | "resume") {
        return Err(usage(USAGE));
    }
    let cwd = PathBuf::from(&call.cwd);
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err(usage("the working directory is not an absolute directory"));
    }
    let cwd = cwd.canonicalize()?;

    if action == "start" {
        let (spec, bytes) = Spec::load(arg, &cwd)?;
        protected::check_scope(&cwd, state_dir, &spec.protect)?;
        let areas = selected_areas(&spec, options.only)?;
        if call.dry_run {
            return plan(&spec, &cwd, budget, areas.as_ref());
        }
        check_programs(&spec, &cwd, areas.as_ref())?;
        let store = Store::open(state_dir)?;
        let files = CampaignFiles::new(store.dir(), &spec.name)?;
        let _lock = step_lock(&store, &spec.name)?;
        let mut campaign = Campaign::new(
            &spec.name,
            &bytes,
            campaign_scope(&spec, &cwd),
            spec.rows.iter().map(|row| row.id.as_str()),
        );
        campaign.spec_path = Some(arg.into());
        campaign.cwd = Some(cwd.clone());
        files.create(&campaign, &bytes)?;
        advance(&store, &files, &spec, &cwd, &mut campaign, clock, &options)
    } else {
        let files = CampaignFiles::new(&state_dir.join("runs"), arg)?;
        let resume = action == "resume";
        if call.dry_run {
            let campaign = files.read()?;
            let spec = match spec_for_call(&files, &campaign, &cwd, resume)? {
                Ok(spec) => spec,
                Err(reason) => return Ok(refused(reason)),
            };
            if resume && !options.rerun_interrupted {
                if let Some(row) = interrupted_row(&campaign) {
                    return Ok(refused(interrupted_reason(row)));
                }
            }
            let areas = selected_areas(&spec, options.only)?;
            return plan(&spec, &cwd, budget, areas.as_ref());
        }
        let store = Store::open(state_dir)?;
        let _lock = step_lock(&store, arg)?;
        let mut campaign = files.read()?;
        let spec = match spec_for_call(&files, &campaign, &cwd, resume)? {
            Ok(spec) => spec,
            Err(reason) => return Ok(refused(reason)),
        };
        advance(&store, &files, &spec, &cwd, &mut campaign, clock, &options)
    }
}

fn stop(state_dir: &Path, name: &str, dry_run: bool) -> io::Result<Reply> {
    let files = CampaignFiles::new(&state_dir.join("runs"), name)?;
    let mut campaign = files.read()?;
    if dry_run {
        return Ok(Reply {
            text: format!("dry run: would request a stop for campaign {name}\n"),
            exit_code: 0,
            data: json!({"dry_run": true, "name": name}),
        });
    }
    if !campaign.status.is_final() {
        files.request_stop()?;
        let store = Store::open(state_dir)?;
        if let Some(_lock) = skeleton::lock_campaign(&store, &format!("{name}.step"))? {
            campaign = files.read()?;
            if !campaign.status.is_final() {
                let spec = Spec::decode(&files.read_spec(&campaign)?)?;
                campaign.status = Status::Stopped;
                finalize(&store, &files, &spec, &mut campaign)?;
            }
        }
    }
    report(state_dir, &campaign)
}

fn stopping(files: &CampaignFiles) -> io::Result<bool> {
    Ok(STOPPING.load(Ordering::Relaxed) || files.stop_requested()?)
}

fn record_stop(
    store: &Store,
    files: &CampaignFiles,
    spec: &Spec,
    campaign: &mut Campaign,
) -> io::Result<Reply> {
    campaign.status = Status::Stopped;
    finalize(store, files, spec, campaign)?;
    reply(campaign, campaign.artifact.as_ref(), false)
}

fn refused(reason: String) -> Reply {
    Reply {
        text: format!("{reason}\n"),
        exit_code: 3,
        data: json!({"error": reason}),
    }
}

fn spec_for_call(
    files: &CampaignFiles,
    campaign: &Campaign,
    cwd: &Path,
    resume: bool,
) -> io::Result<Result<Spec, String>> {
    if resume && campaign.status.is_final() {
        let status = json!(campaign.status);
        return Ok(Err(format!(
            "campaign {} is {} and cannot be resumed",
            campaign.name,
            status.as_str().unwrap()
        )));
    }
    if campaign.cwd.as_deref().is_some_and(|saved| saved != cwd) {
        let message = "campaign scope differs from the saved state";
        return if resume {
            Ok(Err(message.into()))
        } else {
            Err(usage(message))
        };
    }
    let bytes = files.read_spec(campaign)?;
    if resume {
        let Some(path) = &campaign.spec_path else {
            return Ok(Err(
                "campaign has no original spec path; use step with the saved spec".into(),
            ));
        };
        let sha = (|| {
            let mut hash = Sha256::new();
            io::copy(&mut Spec::open(path, cwd)?, &mut hash)?;
            Ok::<_, io::Error>(format!("{:x}", hash.finalize()))
        })();
        match sha {
            Ok(sha) if sha != campaign.spec_sha256 => {
                return Ok(Err(format!(
                    "scope changed: the spec file differs from the one the campaign started with (old {}, new {}); start a new campaign name to run a different list",
                    &campaign.spec_sha256[..8],
                    &sha[..8]
                )));
            }
            Err(error) => {
                return Ok(Err(format!(
                    "scope changed: cannot read the original spec file ({error})"
                )));
            }
            _ => {}
        }
    }
    let spec = match saved_spec(&bytes, campaign, cwd) {
        Ok(spec) => spec,
        Err(error) if resume && error.kind() == io::ErrorKind::InvalidInput => {
            return Ok(Err(error.to_string()));
        }
        Err(error) => return Err(error),
    };
    Ok(Ok(spec))
}

fn step_lock(store: &Store, name: &str) -> io::Result<CampaignLock> {
    skeleton::lock_campaign(store, &format!("{name}.step"))?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::WouldBlock,
            "another step of this campaign is active",
        )
    })
}

fn campaign_scope(spec: &Spec, cwd: &Path) -> String {
    let argv: Vec<_> = spec
        .rows
        .iter()
        .flat_map(|row| row.argv.iter().cloned())
        .collect();
    scope_hash(CAMPAIGN_VERB, &spec.name, cwd, &argv)
}

fn saved_spec(bytes: &[u8], campaign: &Campaign, cwd: &Path) -> io::Result<Spec> {
    let spec = Spec::parse(bytes, cwd)?;
    if spec.name != campaign.name
        || campaign.scope_hash != campaign_scope(&spec, cwd)
        || !campaign
            .rows
            .iter()
            .map(|row| &row.id)
            .eq(spec.rows.iter().map(|row| &row.id))
    {
        return Err(usage("campaign scope differs from the saved state"));
    }
    Ok(spec)
}

fn row_program(row: &Row, cwd: &Path) -> io::Result<PathBuf> {
    resolve(&row.argv[0], cwd).map_err(|error| usage(&format!("row {}: {error}", row.id)))
}

fn selected_areas<'a>(spec: &Spec, only: Option<&'a str>) -> io::Result<Option<BTreeSet<&'a str>>> {
    let Some(only) = only else { return Ok(None) };
    let declared = spec.areas.as_deref().unwrap_or_default();
    let selected: BTreeSet<_> = only.split(',').collect();
    for area in &selected {
        if area.is_empty() || !declared.iter().any(|declared| declared == area) {
            return Err(usage(&format!("area {area:?} is not declared in the spec")));
        }
    }
    if !spec
        .rows
        .iter()
        .any(|row| area_selected(row, Some(&selected)))
    {
        return Err(usage("no rows are assigned to the selected areas"));
    }
    Ok(Some(selected))
}

fn area_selected(row: &Row, areas: Option<&BTreeSet<&str>>) -> bool {
    areas.is_none_or(|areas| row.area.as_deref().is_some_and(|area| areas.contains(area)))
}

fn check_programs(spec: &Spec, cwd: &Path, areas: Option<&BTreeSet<&str>>) -> io::Result<()> {
    for row in spec.rows.iter().filter(|row| area_selected(row, areas)) {
        row_program(row, cwd)?;
    }
    Ok(())
}

fn plan(spec: &Spec, cwd: &Path, budget: u64, areas: Option<&BTreeSet<&str>>) -> io::Result<Reply> {
    let mut rows = Vec::with_capacity(spec.rows.len());
    let mut text = format!("campaign {} dry run, budget {budget} seconds\n", spec.name);
    for row in spec.rows.iter().filter(|row| area_selected(row, areas)) {
        let program = row_program(row, cwd)?;
        let dir = row.work_dir(cwd)?;
        text.push_str(&format!("{} ({}s) {program:?}\n", row.id, row.timeout_secs));
        rows.push(json!({
            "id": row.id,
            "program": program.to_string_lossy(),
            "dir": dir.to_string_lossy(),
            "timeout_secs": row.timeout_secs,
        }));
    }
    Ok(Reply {
        text,
        exit_code: 0,
        data: json!({"dry_run": true, "name": spec.name, "budget_secs": budget, "rows": rows}),
    })
}

fn interrupted_row(campaign: &Campaign) -> Option<&RowState> {
    campaign
        .rows
        .iter()
        .find(|row| matches!(row.status, RowStatus::Interrupted | RowStatus::Running))
}

fn interrupted_reason(row: &RowState) -> String {
    let pgid = row
        .pgid
        .map_or_else(|| "unknown".into(), |pid| pid.to_string());
    format!(
        "row {} was interrupted and may have left processes (pgid {pgid}); check `oxidepm reap --all --list`, then resume with --rerun-interrupted",
        row.id
    )
}

fn recover_running_row(
    store: &Store,
    files: &CampaignFiles,
    spec: &Spec,
    cwd: &Path,
    campaign: &mut Campaign,
) -> io::Result<()> {
    let Some(index) = campaign
        .rows
        .iter()
        .position(|row| row.status == RowStatus::Running)
    else {
        return Ok(());
    };
    let spec_row = &spec.rows[index];
    if campaign.rows[index].run_id.is_none() {
        campaign.rows[index].run_id = Some(new_run_id());
        files.save(campaign)?;
    }
    let row = &mut campaign.rows[index];
    let run_id = row.run_id.as_deref().expect("a running row has a run id");
    let last = store.history(run_id)?.pop();
    if last
        .as_ref()
        .is_some_and(|record| record.run.verb != ROW_VERB || record.run.campaign != campaign.name)
    {
        return Err(invalid("saved run does not match the campaign"));
    }
    if let Some(record) = &last {
        if record.state.is_final() && record.detail["interrupted"] != true {
            if let Some(summary) = record.detail.get("summary_row") {
                row.summary = serde_json::from_value(summary.clone())?;
            } else if record.state == State::Passed {
                let log = log_name(&record.run);
                let log_path = store
                    .dir()
                    .parent()
                    .expect("runs directory has a parent")
                    .join(&log);
                let mut summary = SummaryRow::new(
                    row.id.clone(),
                    &RowVerdict::Pass,
                    log,
                    log_sha256(&log_path)?,
                    record.at_ms,
                );
                summary.area.clone_from(&spec_row.area);
                row.summary = Some(summary);
            }
            let status = apply_record(campaign, index, record);
            finish_row(campaign, index, status);
            return files.save(campaign);
        }
    }
    if !last
        .as_ref()
        .is_some_and(|record| record.detail["interrupted"] == true)
    {
        let run = last.map(|record| record.run).unwrap_or_else(|| Identity {
            run_id: run_id.into(),
            verb: ROW_VERB.into(),
            campaign: campaign.name.clone(),
            scope_hash: scope_hash(ROW_VERB, &campaign.name, cwd, &spec_row.argv),
            source_id: None,
            tree_hash: None,
            caps: Caps {
                wall_secs: spec_row.timeout_secs,
                money: spec.money.as_ref().map(MoneyCap::from),
            },
        });
        store.append(
            &run,
            State::Aborted,
            json!({
                "row": row.id,
                "reason": "campaign row was interrupted",
                "interrupted": true,
                "pgid": row.pgid,
            }),
        )?;
    }
    row.status = RowStatus::Interrupted;
    campaign.status = Status::Paused;
    files.save(campaign)
}

fn advance(
    store: &Store,
    files: &CampaignFiles,
    spec: &Spec,
    cwd: &Path,
    campaign: &mut Campaign,
    clock: Instant,
    options: &Options,
) -> io::Result<Reply> {
    let state_dir = store.dir().parent().expect("runs directory has a parent");
    protected::check_scope(cwd, state_dir, &spec.protect)?;
    let areas = selected_areas(spec, options.only)?;
    recover_running_row(store, files, spec, cwd, campaign)?;
    if campaign.status.is_final() {
        finalize(store, files, spec, campaign)?;
        return reply(campaign, campaign.artifact.as_ref(), false);
    }
    if stopping(files)? {
        return record_stop(store, files, spec, campaign);
    }
    if let Some(row) = interrupted_row(campaign) {
        if options.action != "resume" {
            return reply(campaign, None, false);
        }
        if !options.rerun_interrupted {
            return Ok(refused(interrupted_reason(row)));
        }
        for row in &mut campaign.rows {
            if row.status == RowStatus::Interrupted {
                *row = RowState::new(&row.id);
            }
        }
        files.save(campaign)?;
    }
    if let Some(areas) = &areas {
        for (state, row) in campaign.rows.iter_mut().zip(&spec.rows) {
            if matches!(state.status, RowStatus::Pending | RowStatus::Skipped) {
                state.status = if area_selected(row, Some(areas)) {
                    RowStatus::Pending
                } else {
                    RowStatus::Skipped
                };
            }
        }
        files.save(campaign)?;
    }
    let home = files.dir().join("home");
    let tmp = files.dir().join("tmp");
    private_dir(&home)?;
    private_dir(&tmp)?;
    let call_id = new_run_id();

    for (index, row) in spec.rows.iter().enumerate() {
        if campaign.rows[index].status != RowStatus::Pending {
            continue;
        }
        if stopping(files)? {
            return record_stop(store, files, spec, campaign);
        }
        if row.timeout_secs > options.budget.saturating_sub(clock.elapsed().as_secs()) {
            campaign.status = Status::Paused;
            files.save(campaign)?;
            return reply(campaign, None, false);
        }
        let (caps, blocked) = remaining_caps(campaign, spec, row);
        let status = if let Some(kind) = blocked {
            let key = scope_hash(
                "campaign-cap",
                &campaign.name,
                cwd,
                &[row.id.clone(), campaign.created_ms.to_string()],
            );
            let run = Identity {
                run_id: format!("cap-{}", &key[..32]),
                verb: ROW_VERB.into(),
                campaign: campaign.name.clone(),
                scope_hash: scope_hash(ROW_VERB, &campaign.name, &row.work_dir(cwd)?, &row.argv),
                source_id: None,
                tree_hash: None,
                caps,
            };
            let record = match store.history(&run.run_id)?.pop() {
                Some(record) => record,
                None => store.append(
                    &run,
                    State::Capped,
                    json!({
                        "row": row.id,
                        "reason": cap_reason(kind),
                        "started": false,
                    }),
                )?,
            };
            apply_record(campaign, index, &record)
        } else {
            let mut runner = RowRun {
                row,
                work_dir: row.work_dir(cwd)?,
                cwd,
                state_dir,
                files,
                campaign,
                call_id: &call_id,
                index,
                env: Env::clean(&row.env, &home, &tmp).map_err(|e| usage(&e))?,
                rules: row.rules()?,
                judgement: None,
                protect: &spec.protect,
                protected_failure: None,
            };
            runner.execute(store, caps)?
        };
        finish_row(campaign, index, status);
        if campaign.status.is_final() {
            finalize(store, files, spec, campaign)?;
            return reply(campaign, campaign.artifact.as_ref(), false);
        }
        files.save(campaign)?;
    }

    if stopping(files)? {
        return record_stop(store, files, spec, campaign);
    }
    campaign.status = Status::Passed;
    finalize(store, files, spec, campaign)?;
    reply(campaign, campaign.artifact.as_ref(), false)
}

fn finish_row(campaign: &mut Campaign, index: usize, status: RowStatus) {
    campaign.rows[index].status = status;
    campaign.status = match status {
        RowStatus::Passed => Status::Active,
        RowStatus::Capped => Status::Capped,
        RowStatus::Aborted => Status::Stopped,
        _ => Status::Failed,
    };
    if status == RowStatus::Capped {
        campaign.reason.clone_from(&campaign.rows[index].reason);
    }
    if matches!(campaign.status, Status::Failed | Status::Capped) {
        for later in &mut campaign.rows[index + 1..] {
            later.status = RowStatus::Skipped;
        }
    }
}

fn cap_reason(kind: CapKind) -> String {
    format!("{} cap", kind.name())
}

fn remaining_caps(campaign: &Campaign, spec: &Spec, row: &Row) -> (Caps, Option<CapKind>) {
    let money = spec.money.as_ref().map(|money| MoneyCap {
        cap: money.cap.saturating_sub(campaign.spent_units),
        unit_cost: money.unit_cost,
        unit_secs: money.unit_secs,
    });
    let blocked = if spec
        .total_wall_secs
        .is_some_and(|limit| row.timeout_secs > limit.saturating_sub(campaign.spent_secs))
    {
        Some(CapKind::Wall)
    } else if money.is_some_and(|money| money.cap < money.unit_cost) {
        Some(CapKind::Money)
    } else {
        None
    };
    (
        Caps {
            wall_secs: row.timeout_secs,
            money,
        },
        blocked,
    )
}

struct RowRun<'a> {
    row: &'a Row,
    work_dir: PathBuf,
    cwd: &'a Path,
    state_dir: &'a Path,
    rules: crate::line_judge::Row,
    judgement: Option<RowVerdict>,
    protect: &'a [String],
    protected_failure: Option<RowVerdict>,
    files: &'a CampaignFiles,
    campaign: &'a mut Campaign,
    call_id: &'a str,
    index: usize,
    env: Env,
}

impl RowRun<'_> {
    fn execute(&mut self, store: &Store, caps: Caps) -> io::Result<RowStatus> {
        let request = Request {
            verb: ROW_VERB.into(),
            campaign: self.campaign.name.clone(),
            scope_hash: scope_hash(
                ROW_VERB,
                &self.campaign.name,
                &self.work_dir,
                &self.row.argv,
            ),
            source_id: None,
            tree_hash: None,
            caps,
        };
        let record = match skeleton::execute(store, request, self) {
            Ok(record) => record,
            Err(RunError::Io(error)) => return Err(error),
            Err(RunError::Busy(_)) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "another run of this campaign is active",
                ))
            }
        };
        Ok(apply_record(self.campaign, self.index, &record))
    }
}

fn apply_record(campaign: &mut Campaign, index: usize, record: &Record) -> RowStatus {
    let elapsed_ms = record.detail["elapsed_ms"].as_u64().unwrap_or(0);
    campaign.spent_secs = campaign
        .spent_secs
        .saturating_add(elapsed_ms.div_ceil(1000));
    campaign.spent_units = campaign
        .spent_units
        .saturating_add(record.detail["spent"].as_u64().unwrap_or(0));
    let row = &mut campaign.rows[index];
    row.spent_secs = Some(elapsed_ms.div_ceil(1000));
    row.reason = record.detail["reason"].as_str().map(str::to_owned);
    row.run_id = Some(record.run.run_id.clone());
    row.ended_ms = Some(row.ended_ms.unwrap_or(record.at_ms));
    match record.state {
        State::Passed => RowStatus::Passed,
        State::Capped => RowStatus::Capped,
        State::Aborted => RowStatus::Aborted,
        _ => RowStatus::Failed,
    }
}

impl Phases for RowRun<'_> {
    fn preflight(&mut self, _: &Identity) -> Result<(), String> {
        private_dir(&self.state_dir.join("runs/logs")).map_err(|e| e.to_string())
    }

    fn run(&mut self, run: &Identity) -> io::Result<Outcome> {
        let before = protected::Snapshot::capture(self.cwd, self.protect)?;
        let path = self.state_dir.join(log_name(run));
        let log = open_private(&path, OpenOptions::new().write(true).create_new(true))?;
        let program = row_program(self.row, self.cwd)?;
        let argv: Vec<_> = std::iter::once(program.into_os_string())
            .chain(self.row.argv.iter().skip(1).map(OsString::from))
            .collect();

        let row = &mut self.campaign.rows[self.index];
        row.status = RowStatus::Running;
        let started_ms = now_ms();
        row.started_ms = Some(started_ms);
        row.run_id = Some(run.run_id.clone());
        self.campaign.status = Status::Active;
        self.files.save(self.campaign)?;

        let result = run_row_with_stop(
            &argv,
            &self.work_dir,
            &self.env,
            &run.caps,
            &log,
            |pid| {
                let row = &mut self.campaign.rows[self.index];
                row.pgid = Some(pid);
                row.leader_pid = Some(pid);
                row.spawned_ms = Some(now_ms().max(started_ms));
                row.adapter_call_id = Some(self.call_id.into());
                self.files.save(self.campaign)
            },
            || self.files.stop_requested(),
        )?;
        self.campaign.rows[self.index].ended_ms = Some(now_ms().max(started_ms));

        let after = protected::Snapshot::capture(self.cwd, self.protect)?;
        let changed = before.changed(&after);
        if !changed.is_empty() {
            self.protected_failure = Some(RowVerdict::Fail {
                code: FailureCode::ProtectedPathChanged,
                text: format!("protected files changed: {}", changed.join(", ")),
            });
        }
        let (exit_code, signal) = match result.ended {
            Ended::Exited(code) => (Some(code), None),
            Ended::Signaled(signal) => (None, Some(signal)),
            _ => (None, None),
        };
        Ok(Outcome {
            ended: result.ended,
            detail: json!({
                "row": self.row.id,
                "exit_code": exit_code,
                "signal": signal,
                "elapsed_ms": result.elapsed.as_millis().max(1) as u64,
                "spent": result.spent,
                "group_swept": true,
                "group_signals": result.group_signals,
                "protected_changed": changed,
                "protected_unreadable_before": before.unreadable_paths(),
                "protected_unreadable_before_count": before.unreadable_count(),
                "protected_unreadable_after": after.unreadable_paths(),
                "protected_unreadable_after_count": after.unreadable_count(),
                "reason": match result.ended {
                    Ended::Capped(kind) => Some(cap_reason(kind)),
                    _ => None,
                },
                "log": log_name(run),
                "log_bytes": log.metadata().map(|m| m.len()).unwrap_or(0),
            }),
        })
    }

    fn judge(&mut self, run: &Identity, outcome: &Outcome) -> Verdict {
        let judgement = self.evaluate(&self.input(run, outcome));
        let verdict = match &judgement {
            RowVerdict::Pass => Verdict::Pass,
            RowVerdict::Fail { text, .. } => Verdict::Fail(text.clone()),
        };
        self.judgement = Some(judgement);
        verdict
    }

    fn record_evidence(&mut self, run: &Identity, outcome: &mut Outcome) -> io::Result<()> {
        let input = self.input(run, outcome);
        let judgement = self
            .judgement
            .take()
            .unwrap_or_else(|| self.evaluate(&input));
        let row = &mut self.campaign.rows[self.index];
        let mut summary = SummaryRow::new(
            self.row.id.clone(),
            &judgement,
            log_name(run),
            log_sha256(&input.log_path)?,
            row.ended_ms.unwrap_or_else(now_ms),
        );
        summary.area.clone_from(&self.row.area);
        outcome.detail["judgement"] = json!(summary.code);
        outcome.detail["summary_row"] = json!(summary);
        row.summary = Some(summary);
        Ok(())
    }
}

impl RowRun<'_> {
    fn evaluate(&self, input: &RowInput) -> RowVerdict {
        self.protected_failure
            .clone()
            .unwrap_or_else(|| judge_row(&self.rules, input))
    }

    fn input(&self, run: &Identity, outcome: &Outcome) -> RowInput {
        RowInput {
            exit: outcome.ended,
            log_path: self.state_dir.join(log_name(run)),
        }
    }
}
