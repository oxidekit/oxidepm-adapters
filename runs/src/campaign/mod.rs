//! Run a campaign one call budget at a time.

pub mod state;

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Instant;

use oxidepm_adapter_proto::messages::InvokeParams;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::caps::{Caps, Ended, MoneyCap};
use crate::exec::{resolve, run_row, Env};
use crate::files::{invalid, open_private, private_dir};
use crate::line_judge::{judge_row, RowInput, RowVerdict};
use crate::record::{new_run_id, now_ms, scope_hash, Identity, State, Store};
use crate::skeleton::{self, CampaignLock, Outcome, Phases, Request, RunError, Verdict};
use crate::spec::{Row, Spec, MAX_ROW_SECS};
use crate::summary::{write_summary, Summary, SummaryRow};
use crate::verbs::{log_name, log_sha256, usage, Reply};
use crate::STOPPING;

use self::state::{Campaign, CampaignFiles, RowStatus, Status};

const USAGE: &str =
    "usage: runs-campaign start SPEC [--budget SECS] | step NAME [--budget SECS] | resume NAME [--budget SECS] | status NAME";
const ROW_VERB: &str = "campaign-row";
const CAMPAIGN_VERB: &str = "runs-campaign";
const DEFAULT_BUDGET: u64 = 3000;

pub(crate) fn invoke(state_dir: &Path, call: &InvokeParams) -> io::Result<Reply> {
    let clock = Instant::now();
    let (action, arg, budget) = match call.argv.as_slice() {
        [action, arg] => (action.as_str(), arg, DEFAULT_BUDGET),
        [action, arg, flag, value]
            if matches!(action.as_str(), "start" | "step" | "resume") && flag == "--budget" =>
        {
            let budget = value
                .parse::<u64>()
                .ok()
                .filter(|n| (1..=MAX_ROW_SECS).contains(n));
            (
                action.as_str(),
                arg,
                budget.ok_or_else(|| usage("--budget must be 1 to 3300 seconds"))?,
            )
        }
        _ => return Err(usage(USAGE)),
    };
    if action == "status" {
        let files = CampaignFiles::new(&state_dir.join("runs"), arg)?;
        return reply(&files.read()?, None, true);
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
        if call.dry_run {
            return plan(&spec, &cwd, budget);
        }
        check_programs(&spec, &cwd)?;
        let store = Store::open(state_dir)?;
        let files = CampaignFiles::new(store.dir(), &spec.name)?;
        let _lock = step_lock(&store, &spec.name)?;
        let mut campaign = Campaign::new(
            &spec.name,
            &bytes,
            campaign_scope(&spec, &cwd),
            spec.rows.iter().map(|row| row.id.as_str()),
        );
        campaign.spec_path = Some(arg.clone());
        campaign.cwd = Some(cwd.clone());
        files.create(&campaign, &bytes)?;
        advance(&store, &files, &spec, &cwd, &mut campaign, clock, budget)
    } else {
        let files = CampaignFiles::new(&state_dir.join("runs"), arg)?;
        let resume = action == "resume";
        if call.dry_run {
            let campaign = files.read()?;
            let spec = match spec_for_call(&files, &campaign, &cwd, resume)? {
                Ok(spec) => spec,
                Err(reason) => return Ok(refused(reason)),
            };
            return plan(&spec, &cwd, budget);
        }
        let store = Store::open(state_dir)?;
        let _lock = step_lock(&store, arg)?;
        let mut campaign = files.read()?;
        let spec = match spec_for_call(&files, &campaign, &cwd, resume)? {
            Ok(spec) => spec,
            Err(reason) => return Ok(refused(reason)),
        };
        advance(&store, &files, &spec, &cwd, &mut campaign, clock, budget)
    }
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

fn check_programs(spec: &Spec, cwd: &Path) -> io::Result<()> {
    for row in &spec.rows {
        row_program(row, cwd)?;
    }
    Ok(())
}

fn plan(spec: &Spec, cwd: &Path, budget: u64) -> io::Result<Reply> {
    let mut rows = Vec::with_capacity(spec.rows.len());
    let mut text = format!("campaign {} dry run, budget {budget} seconds\n", spec.name);
    for row in &spec.rows {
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

struct Evidence {
    path: PathBuf,
    sha: String,
    verdict: crate::summary::SummaryVerdict,
}

fn reply(campaign: &Campaign, evidence: Option<Evidence>, status_only: bool) -> io::Result<Reply> {
    let mut data = serde_json::to_value(campaign)?;
    let mut text = format!(
        "campaign {} {}\n",
        campaign.name,
        data["status"].as_str().unwrap()
    );
    let mut warnings = Vec::new();
    for (row, saved) in data["rows"].as_array().unwrap().iter().zip(&campaign.rows) {
        text.push_str(&format!("{} {}", saved.id, row["status"].as_str().unwrap()));
        if let Some(pgid) = saved.pgid {
            text.push_str(&format!(" (pgid {pgid})"));
        }
        text.push('\n');
        if saved.status == RowStatus::Interrupted {
            warnings.push(format!(
                "row {} may have left processes; check `oxidepm reap --all --list`",
                saved.id
            ));
        }
    }
    if campaign.rows.iter().any(|row| row.pgid.is_some()) {
        warnings.push(
            "Processes in a new session are not ended by the campaign. Check `oxidepm reap --all --list`."
                .into(),
        );
    }
    for warning in &warnings {
        text.push_str(warning);
        text.push('\n');
    }
    if !warnings.is_empty() {
        data["warnings"] = json!(warnings);
    }
    if let Some(evidence) = evidence {
        data["summary"] = json!(evidence.path);
        data["summary_sha256"] = json!(evidence.sha);
        data["verdict"] = json!(evidence.verdict);
        text.push_str(&format!(
            "{}\n{{\"kind\":\"gate\",\"ref\":{},\"checksum\":{}}}\n",
            data["verdict"].as_str().unwrap(),
            data["summary"],
            data["summary_sha256"]
        ));
    }
    let exit_code = if status_only || matches!(campaign.status, Status::Paused | Status::Passed) {
        0
    } else {
        1
    };
    Ok(Reply {
        text,
        exit_code,
        data,
    })
}

fn advance(
    store: &Store,
    files: &CampaignFiles,
    spec: &Spec,
    cwd: &Path,
    campaign: &mut Campaign,
    clock: Instant,
    budget: u64,
) -> io::Result<Reply> {
    if campaign.status.is_final() {
        let evidence = (campaign.status == Status::Passed)
            .then(|| publish_summary(store, campaign, spec))
            .transpose()?;
        return reply(campaign, evidence, false);
    }
    let mut recovered = false;
    for row in &mut campaign.rows {
        if row.status == RowStatus::Running {
            row.status = RowStatus::Interrupted;
            recovered = true;
        }
    }
    if recovered {
        campaign.status = Status::Paused;
        files.save(campaign)?;
    }
    if campaign
        .rows
        .iter()
        .any(|row| row.status == RowStatus::Interrupted)
    {
        return reply(campaign, None, false);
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
        if STOPPING.load(Ordering::Relaxed)
            || row.timeout_secs > budget.saturating_sub(clock.elapsed().as_secs())
        {
            campaign.status = Status::Paused;
            files.save(campaign)?;
            return reply(campaign, None, false);
        }
        let caps = remaining_caps(campaign, spec, row);
        let status = if let Some(caps) = caps {
            let mut runner = RowRun {
                row,
                work_dir: row.work_dir(cwd)?,
                cwd,
                state_dir: store.dir().parent().expect("runs directory has a parent"),
                files,
                campaign,
                call_id: &call_id,
                index,
                env: Env::clean(&row.env, &home, &tmp).map_err(|e| usage(&e))?,
                rules: row.rules()?,
                judgement: None,
            };
            runner.execute(store, caps)?
        } else {
            RowStatus::Capped
        };
        campaign.rows[index].status = status;
        campaign.status = match status {
            RowStatus::Passed => Status::Active,
            RowStatus::Capped => Status::Capped,
            RowStatus::Aborted => Status::Stopped,
            _ => Status::Failed,
        };
        if matches!(campaign.status, Status::Failed | Status::Capped) {
            for later in &mut campaign.rows[index + 1..] {
                later.status = RowStatus::Skipped;
            }
        }
        files.save(campaign)?;
        if campaign.status.is_final() {
            return reply(campaign, None, false);
        }
    }

    let evidence = publish_summary(store, campaign, spec)?;
    campaign.status = Status::Passed;
    files.save(campaign)?;
    reply(campaign, Some(evidence), false)
}

fn remaining_caps(campaign: &Campaign, spec: &Spec, row: &Row) -> Option<Caps> {
    let wall_secs = spec.total_wall_secs.map_or(row.timeout_secs, |limit| {
        row.timeout_secs
            .min(limit.saturating_sub(campaign.spent_secs))
    });
    let money = spec.money.as_ref().map(|money| MoneyCap {
        cap: money.cap.saturating_sub(campaign.spent_units),
        unit_cost: money.unit_cost,
        unit_secs: money.unit_secs,
    });
    if wall_secs == 0 || money.is_some_and(|money| money.cap < money.unit_cost) {
        return None;
    }
    Some(Caps { wall_secs, money })
}

struct RowRun<'a> {
    row: &'a Row,
    work_dir: PathBuf,
    cwd: &'a Path,
    state_dir: &'a Path,
    rules: crate::line_judge::Row,
    judgement: Option<RowVerdict>,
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
        let elapsed_ms = record.detail["elapsed_ms"].as_u64().unwrap_or(0);
        self.campaign.spent_secs = self
            .campaign
            .spent_secs
            .saturating_add(elapsed_ms.div_ceil(1000));
        self.campaign.spent_units = self
            .campaign
            .spent_units
            .saturating_add(record.detail["spent"].as_u64().unwrap_or(0));
        let row = &mut self.campaign.rows[self.index];
        row.run_id = Some(record.run.run_id);
        row.ended_ms = Some(row.ended_ms.unwrap_or(record.at_ms));
        Ok(match record.state {
            State::Passed => RowStatus::Passed,
            State::Capped => RowStatus::Capped,
            State::Aborted => RowStatus::Aborted,
            _ => RowStatus::Failed,
        })
    }
}

impl Phases for RowRun<'_> {
    fn preflight(&mut self, _: &Identity) -> Result<(), String> {
        private_dir(&self.state_dir.join("runs/logs")).map_err(|e| e.to_string())
    }

    fn run(&mut self, run: &Identity) -> io::Result<Outcome> {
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

        let result = run_row(&argv, &self.work_dir, &self.env, &run.caps, &log, |pid| {
            let row = &mut self.campaign.rows[self.index];
            row.pgid = Some(pid);
            row.leader_pid = Some(pid);
            row.spawned_ms = Some(now_ms().max(started_ms));
            row.adapter_call_id = Some(self.call_id.into());
            self.files.save(self.campaign)
        })?;
        self.campaign.rows[self.index].ended_ms = Some(now_ms().max(started_ms));

        let spent = run
            .caps
            .money
            .map(|money| result.spent.unwrap_or(0).max(money.unit_cost));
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
                "spent": spent,
                "log": log_name(run),
                "log_bytes": log.metadata().map(|m| m.len()).unwrap_or(0),
            }),
        })
    }

    fn judge(&mut self, run: &Identity, outcome: &Outcome) -> Verdict {
        let judgement = judge_row(&self.rules, &self.input(run, outcome));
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
            .unwrap_or_else(|| judge_row(&self.rules, &input));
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
        row.summary = Some(summary);
        Ok(())
    }
}

impl RowRun<'_> {
    fn input(&self, run: &Identity, outcome: &Outcome) -> RowInput {
        RowInput {
            exit: outcome.ended,
            log_path: self.state_dir.join(log_name(run)),
        }
    }
}

fn publish_summary(store: &Store, campaign: &Campaign, spec: &Spec) -> io::Result<Evidence> {
    let rows: Vec<_> = campaign
        .rows
        .iter()
        .map(|row| {
            row.summary
                .clone()
                .ok_or_else(|| invalid("passing row is missing its summary"))
        })
        .collect::<io::Result<_>>()?;
    let last = campaign
        .rows
        .last()
        .ok_or_else(|| invalid("campaign has no rows"))?;
    let run_id = last
        .run_id
        .clone()
        .filter(|id| skeleton::valid_campaign(id))
        .ok_or_else(|| invalid("campaign is missing a valid final run id"))?;
    let covered: Vec<_> = rows
        .iter()
        .filter_map(|row| row.area.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let declared = spec.areas.clone().unwrap_or_else(|| covered.clone());
    let summary = Summary::new(
        &Identity {
            run_id,
            verb: CAMPAIGN_VERB.into(),
            campaign: campaign.name.clone(),
            scope_hash: campaign.scope_hash.clone(),
            source_id: None,
            tree_hash: None,
            caps: Caps {
                wall_secs: spec.rows.last().unwrap().timeout_secs,
                money: None,
            },
        },
        rows,
        declared,
        covered,
        last.ended_ms
            .ok_or_else(|| invalid("campaign is missing its end time"))?,
    );
    let existing = store
        .dir()
        .join("summaries")
        .join(format!("{}.json", summary.run_id));
    let (path, sha) = match write_summary(store.dir(), &summary) {
        Ok(evidence) => evidence,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let mut file = open_private(&existing, OpenOptions::new().read(true))?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            let saved: Summary = serde_json::from_slice(&bytes)?;
            if saved != summary {
                return Err(invalid(
                    "saved campaign summary does not match the campaign",
                ));
            }
            (existing, format!("{:x}", Sha256::digest(&bytes)))
        }
        Err(error) => return Err(error),
    };
    let path = Path::new("runs").join(path.strip_prefix(store.dir()).map_err(io::Error::other)?);
    Ok(Evidence {
        path,
        sha,
        verdict: summary.verdict,
    })
}
