use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use oxidepm_adapter_guard::approvals::{ApprovalError, ApprovalSubject};
use oxidepm_adapter_guard::config::{owner_home_dirs, Config};
use oxidepm_adapter_guard::ledger::clean::{CleanReport, Cleaner, Hooks, Outcome};
use oxidepm_adapter_guard::ledger::lane_states::LaneStates;
use oxidepm_adapter_guard::ledger::plan::{CleanConfig, Plan};
use oxidepm_adapter_guard::ledger::protect::Protection;
use oxidepm_adapter_proto::messages::{ActorView, InvokeResult};
use oxidepm_adapter_proto::permissions::Enforce;
use oxidepm_adapter_proto::{Limits, Permissions};
use oxidepm_adapter_sdk::{Host, Output};
use oxidepm_core::approval::{sanitize_text, Approval};
use oxidepm_core::fsutil::write_atomic;
use oxidepm_time::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tokio::task::{self, JoinHandle};
use tokio::time;

use crate::Guard;

pub(crate) const USAGE: &str = "Usage: oxidepm guard ledger clean [--plan] [--json]\n       oxidepm guard ledger clean --request PLANID\n       oxidepm guard ledger clean --apply PLANID --approval ID\n       oxidepm guard ledger clean --status [JOBID]\n       oxidepm guard ledger clean --grant";
const GRANT_HELP: &str = "Add these parents to permissions.fs.write in a local package. Guard can remove anything beneath them that a plan names. The filesystem sandbox limits write access to those parents and Guard's private state directory.";
const BUSY: &str = "E_GUARD_CLEAN_BUSY: a cleanup job is already running";
const NO_APPROVAL: &str = "Without a matching human approval, cleanup stays a dry run.";
const KIND: &str = "guard.cleanup";
const TTL_SECONDS: u64 = 600;
const HOST_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_RESULT: usize = Limits::PROTOCOL_1.max_line - 1024;
const JOBS_FILE: &str = "clean-jobs.json";
const JOBS_RETAINED: usize = 5;

#[derive(Default)]
pub(crate) struct Cleanup {
    command: Mutex<()>,
    // Only a cleanup command can install a job, and that command holds the mutex above.
    running: std::sync::Mutex<Option<Running>>,
    stopping: Arc<AtomicBool>,
}

impl Cleanup {
    pub(crate) fn stop(&self) {
        self.stopping.store(true, Ordering::Relaxed);
    }

    fn is_running(&self) -> bool {
        self.running
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|job| !job.task.is_finished())
    }
}

struct Running {
    job_id: String,
    progress: Arc<Progress>,
    task: JoinHandle<()>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum JobState {
    Running,
    Completed,
    Failed,
    Interrupted,
}

#[derive(Serialize, Deserialize)]
struct Job {
    job_id: String,
    plan_id: String,
    state: JobState,
    total_items: usize,
    completed_items: usize,
    report: Option<CleanReport>,
    error: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Jobs {
    jobs: Vec<Job>,
}

impl Jobs {
    fn load(dir: &Path) -> io::Result<Self> {
        match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(dir.join(JOBS_FILE))
        {
            Ok(file) => {
                let info = file.metadata()?;
                if !info.is_file()
                    || info.uid() != fs::metadata(dir)?.uid()
                    || info.mode() & 0o077 != 0
                    || info.nlink() != 1
                {
                    return Err(io::Error::other("cleanup jobs need a private regular file"));
                }
                Ok(serde_json::from_reader(BufReader::new(file))?)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    fn save(&self, dir: &Path) -> io::Result<()> {
        write_atomic(&dir.join(JOBS_FILE), &serde_json::to_vec(self)?, true)
    }

    fn interrupt(&mut self) {
        for job in &mut self.jobs {
            if job.state == JobState::Running {
                job.state = JobState::Interrupted;
            }
        }
    }
}

struct Worker {
    host: Host,
    dir: PathBuf,
    homes: Vec<PathBuf>,
    protection: Protection,
    plan: Plan,
    jobs: Jobs,
    progress: Arc<Progress>,
    _writer: Arc<File>,
}

struct Progress {
    completed: AtomicUsize,
    stopping: Arc<AtomicBool>,
}

impl Hooks for Progress {
    fn cancelled(&self) -> bool {
        self.stopping.load(Ordering::Relaxed)
    }
}

impl Worker {
    async fn run(self) {
        let Self {
            host,
            dir,
            homes,
            protection,
            plan,
            mut jobs,
            progress,
            _writer,
        } = self;
        let job = jobs.jobs.last_mut().expect("a cleanup job was recorded");
        let ids = format!("plan={} job={}", job.plan_id, job.job_id);
        // The verb enqueues its reply before this task runs. Wait for the start note to
        // reach the daemon before opening any cleanup target for removal.
        if let Err(error) = audit(&host, format!("Guard cleanup started {ids}")).await {
            job.error = Some(error);
        } else if progress.cancelled() {
            job.state = JobState::Interrupted;
        } else {
            let state = dir.clone();
            let updates = progress.clone();
            match task::spawn_blocking(move || {
                Cleaner::with_homes(&state, homes).execute_audited(
                    &plan,
                    &protection,
                    updates.as_ref(),
                    |count| {
                        updates.completed.store(count, Ordering::Relaxed);
                    },
                )
            })
            .await
            {
                Ok(report) => {
                    job.completed_items = progress.completed.load(Ordering::Relaxed);
                    job.error = report.audit_error.clone();
                    let removed = report
                        .items
                        .iter()
                        .filter(|item| item.outcome == Outcome::Removed)
                        .count();
                    let remaining = job.total_items - removed;
                    let note = format!("Guard cleanup ended {ids} removed={removed} remaining={remaining} reported={}", job.completed_items);
                    if let Err(error) = audit(&host, note).await {
                        eprintln!("guard: {error}");
                        job.error.get_or_insert(error);
                    }
                    job.report = Some(report);
                    job.state = if progress.cancelled() {
                        JobState::Interrupted
                    } else {
                        JobState::Completed
                    };
                }
                Err(error) => job.error = Some(format!("cleanup worker stopped: {error}")),
            }
        }
        if job.error.is_some() {
            job.state = JobState::Failed;
        }
        if let Err(error) = jobs.save(&dir) {
            eprintln!("guard: could not save cleanup job: {error}");
        }
    }
}

impl Guard {
    pub(crate) async fn dispatch_cleanup(
        &self,
        args: &[&str],
        actor: &ActorView,
        dry_run: bool,
        out: Output,
    ) -> InvokeResult {
        match self.cleanup_command(args, actor, dry_run).await {
            Ok((text, result)) => {
                // Leave room for the JSON encoding of the notification and of its text.
                let mut remaining = text.as_str();
                while !remaining.is_empty() {
                    let (chunk, rest) = remaining.split_at(remaining.floor_char_boundary(8192));
                    out.stdout(chunk);
                    remaining = rest;
                }
                InvokeResult {
                    exit_code: 0,
                    result: Some(result),
                }
            }
            Err(error) => super::verbs::refuse(out, error),
        }
    }

    async fn cleanup_command(
        &self,
        args: &[&str],
        actor: &ActorView,
        dry_run: bool,
    ) -> Result<(String, Value), String> {
        if actor.class != "human" {
            if let Err(error) =
                audit(&self.host, "Guard cleanup refused a non-human actor".into()).await
            {
                eprintln!("guard: {error}");
            }
            return Err("E_POLICY_DENIED: only a person may use Guard cleanup".into());
        }

        match args {
            ["--status"] => return self.cleanup_status(None, dry_run),
            ["--status", id] => return self.cleanup_status(Some(id), dry_run),
            ["--help" | "help"] => return Ok((format!("{USAGE}\n"), Value::Null)),
            ["--apply", _] | ["--apply", _, "--approval"] | ["--apply", _, "--approval", ""] => {
                return Err(NO_APPROVAL.into());
            }
            ["--apply", _, "--approval", _] if !dry_run && self.cleanup.is_running() => {
                return Err(BUSY.into());
            }
            _ => {}
        }

        let dir = &self.store.dir;
        let home = oxidepm_home(dir)?;
        let homes = owner_home_dirs(Some(home)).map_err(|error| error.to_string())?;
        if args == ["--grant"] {
            let config = Config::load(dir).map_err(|error| error.to_string())?;
            let policy = CleanConfig::for_ledger_homes(&config.ledger, &homes)
                .map_err(|error| error.to_string())?;
            let mut entries = vec!["$STATE".to_owned()];
            for path in &policy.allowed_parents {
                entries.push(
                    path.to_str()
                        .ok_or("a cleanup grant path is not valid UTF-8")?
                        .to_owned(),
                );
            }
            let result = json!({"fs_write": &entries[1..]});
            check_size(&result)?;
            return Ok((
                format!("{GRANT_HELP}\nfs.write = {}\n", json!(entries)),
                result,
            ));
        }

        let _command = self.cleanup.command.lock().await;
        match args {
            [] | ["--plan"] | ["--json"] | ["--plan", "--json"] | ["--json", "--plan"] => {
                let _writer = if dry_run {
                    None
                } else {
                    Some(self.wait_for_writer().await?)
                };
                let report = self.ledger.borrow().clone();
                let config = Config::load(dir).map_err(|error| error.to_string())?;
                let states = LaneStates::load(dir).map_err(state_error)?;
                let mut protection = (*self.protection).clone();
                let mut protected_paths = config.protected_paths.clone();
                protected_paths.push(home.to_owned());
                protection.refresh(&protected_paths, &config.protected_names);
                let plan = Plan::build_with_homes(
                    &report,
                    &states,
                    &config.ledger,
                    &protection,
                    &homes,
                    Timestamp::now(),
                )
                .map_err(|error| error.to_string())?;
                let digest = plan.digest();
                let result = plan_result(&plan, &digest, dry_run)?;
                let text = if args.contains(&"--json") {
                    format!("{result}\n")
                } else {
                    plan_text(&plan, &digest)
                };
                if !dry_run {
                    plan.save(dir).map_err(state_error)?;
                    let note = format!(
                        "Guard cleanup planned plan={} items={}",
                        plan.plan_id,
                        plan.items.len()
                    );
                    if let Err(error) = audit(&self.host, note).await {
                        eprintln!("guard: {error}");
                    }
                }
                Ok((text, result))
            }
            ["--request", id] => {
                let plan = unused_plan(dir, id)?;
                let digest = plan.digest();
                let mut result = plan_result(&plan, &digest, dry_run)?;
                let details = plan_text(&plan, &digest);
                if dry_run {
                    return Ok((
                        format!("Would request approval for cleanup.\n{details}"),
                        result,
                    ));
                }
                let _writer = self.wait_for_writer().await?;
                let approval = self
                    .approval
                    .request(&binding(&plan, digest), &purpose(&plan), TTL_SECONDS)
                    .await
                    .map_err(approval_error)?;
                result["approval_id"] = json!(approval.id);
                Ok((
                    format!(
                        "approval={}\noxidepm approvals approve {}\n{details}",
                        approval.id, approval.id
                    ),
                    result,
                ))
            }
            ["--apply", id, "--approval", approval] => {
                let plan = unused_plan(dir, id)?;
                if dry_run {
                    let digest = plan.digest();
                    return Ok((
                        format!(
                            "Would apply cleanup with a matching human approval.\n{}",
                            plan_text(&plan, &digest)
                        ),
                        plan_result(&plan, &digest, true)?,
                    ));
                }
                self.start_cleanup(plan, approval, home, homes).await
            }
            _ => Err(USAGE.into()),
        }
    }

    async fn start_cleanup(
        &self,
        plan: Plan,
        approval_id: &str,
        home: &Path,
        homes: Vec<PathBuf>,
    ) -> Result<(String, Value), String> {
        if self.cleanup.is_running() {
            return Err(BUSY.into());
        }
        let writer = self.wait_for_writer().await?;
        let dir = &self.store.dir;
        let mut jobs = Jobs::load(dir).map_err(state_error)?;
        if jobs.jobs.iter().any(|job| job.plan_id == plan.plan_id) {
            return Err("E_GUARD_CLEAN_PLAN_USED: a job was already recorded for this plan".into());
        }
        let binding = binding(&plan, plan.digest());
        let approval = self
            .approval
            .show(approval_id)
            .await
            .map_err(approval_error)?;
        if !owns_cleanup(&approval, &binding) {
            return Err(approval_error(ApprovalError::Conflict));
        }
        ApprovalError::require_approved(approval.state).map_err(approval_error)?;
        check_grant(&self.host, &plan).await?;
        if Plan::load(dir, &plan.plan_id).map_err(state_error)? != plan {
            return Err(approval_error(ApprovalError::Conflict));
        }
        let claim = self
            .approval
            .consume(approval_id, &binding)
            .await
            .map_err(approval_error)?;
        if !owns_cleanup(&claim, &binding) || self.cleanup.stopping.load(Ordering::Relaxed) {
            return Err(approval_error(ApprovalError::Conflict));
        }

        let job_id = plan.mark_started(dir).map_err(state_error)?;
        jobs.interrupt();
        if jobs.jobs.len() >= JOBS_RETAINED {
            jobs.jobs.drain(..jobs.jobs.len() + 1 - JOBS_RETAINED);
        }
        jobs.jobs.push(Job {
            job_id: job_id.clone(),
            plan_id: plan.plan_id.clone(),
            state: JobState::Running,
            total_items: plan.items.len(),
            completed_items: 0,
            report: None,
            error: None,
        });
        jobs.save(dir).map_err(state_error)?;
        let progress = Arc::new(Progress {
            completed: AtomicUsize::new(0),
            stopping: self.cleanup.stopping.clone(),
        });
        let mut protection = (*self.protection).clone();
        protection.refresh(&[home.to_owned()], &[]);
        let worker = Worker {
            host: self.host.clone(),
            dir: dir.clone(),
            homes,
            protection,
            plan,
            jobs,
            progress: progress.clone(),
            _writer: writer,
        };
        let task = tokio::spawn(worker.run());
        *self.cleanup.running.lock().unwrap() = Some(Running {
            job_id: job_id.clone(),
            progress,
            task,
        });
        Ok((
            format!("job={job_id} started\n"),
            json!({"job_id":job_id, "state":"running"}),
        ))
    }

    fn cleanup_status(&self, id: Option<&str>, dry_run: bool) -> Result<(String, Value), String> {
        let jobs = Jobs::load(&self.store.dir).map_err(state_error)?;
        let selected = if let Some(id) = id {
            jobs.jobs.into_iter().find(|job| job.job_id == id)
        } else {
            jobs.jobs.into_iter().last()
        };
        let Some(mut job) = selected else {
            return if id.is_some() {
                Err("E_GUARD_CLEAN_JOB_NOT_FOUND: cleanup job not found".into())
            } else {
                Ok(("No cleanup jobs recorded.\n".into(), json!({})))
            };
        };
        // A rehearsal runs in a short-lived service and has only the recorded job state.
        if job.state == JobState::Running && !dry_run {
            let running = self.cleanup.running.lock().unwrap();
            match running.as_ref().filter(|run| run.job_id == job.job_id) {
                Some(run) if !run.task.is_finished() => {
                    job.completed_items = run.progress.completed.load(Ordering::Relaxed);
                }
                Some(run) => {
                    job.completed_items = run.progress.completed.load(Ordering::Relaxed);
                    job.state = JobState::Failed;
                    job.error = Some("could not record the final cleanup result".into());
                }
                None => job.state = JobState::Interrupted,
            }
        }
        let mut result = json!(job);
        let mut text = format!(
            "job={} plan={} {} {}/{} items reported\n",
            job.job_id,
            job.plan_id,
            result["state"].as_str().expect("job state"),
            job.completed_items,
            job.total_items
        );
        if let Some(error) = &job.error {
            let _ = writeln!(text, "{error}");
        }
        if check_size(&result).is_err() {
            result["report"] = Value::Null;
            result["report_file"] = json!(self.store.dir.join(JOBS_FILE));
            let _ = writeln!(
                text,
                "Read the full cleanup report in {:?}.",
                self.store.dir.join(JOBS_FILE)
            );
        } else if let Some(report) = job.report {
            if let Some(refusal) = report.refused {
                let _ = writeln!(text, "Cleanup refused: {refusal}");
            }
            for item in report.items {
                let outcome = json!(item.outcome);
                let _ = writeln!(
                    text,
                    "{:?} {} free_before={} free_after={} freed_bytes={} expected_bytes={}{}",
                    item.path,
                    outcome.as_str().expect("item outcome"),
                    bytes(item.free_before),
                    bytes(item.free_after),
                    bytes(item.freed_bytes),
                    item.expected_bytes,
                    if item.reclaimed_less_than_expected {
                        " reclaimed_less_than_expected"
                    } else {
                        ""
                    }
                );
                for mount in item.skipped_mounts {
                    let _ = writeln!(text, "  skipped mount {mount:?}");
                }
                for failure in item.failures {
                    let _ = writeln!(text, "  {:?}: {}", failure.path, failure.error);
                }
            }
        }
        Ok((text, result))
    }
}

fn oxidepm_home(state: &Path) -> Result<&Path, String> {
    if state.is_absolute() && state.ends_with("adapters/state/guard") {
        if let Some(home) = state
            .ancestors()
            .nth(3)
            .filter(|path| path.parent().is_some())
        {
            return Ok(home);
        }
    }
    Err("E_GUARD_CLEAN_STATE: could not identify the OxidePM home".into())
}

fn unused_plan(dir: &Path, id: &str) -> Result<Plan, String> {
    let plan = Plan::load(dir, id).map_err(state_error)?;
    if plan.job_id.is_some() {
        return Err("E_GUARD_CLEAN_PLAN_USED: a job was already recorded for this plan".into());
    }
    if plan.items.is_empty() {
        return Err("E_GUARD_CLEAN_EMPTY: the plan contains no cleanup items".into());
    }
    Ok(plan)
}

fn plan_result(plan: &Plan, digest: &str, dry_run: bool) -> Result<Value, String> {
    let mut result = json!(plan);
    for (shown, item) in result["items"]
        .as_array_mut()
        .expect("plan items")
        .iter_mut()
        .zip(&plan.items)
    {
        let path = item.path();
        shown["path"] = match path.to_str() {
            Some(text) => json!(text),
            None => json!(path.as_os_str()),
        };
    }
    result["digest"] = json!(digest);
    result["dry_run"] = json!(dry_run);
    check_size(&result)?;
    Ok(result)
}

fn check_size(result: &Value) -> Result<(), String> {
    if result.to_string().len() > MAX_RESULT {
        return Err("E_GUARD_CLEAN_OUTPUT: cleanup result exceeds the relay limit".into());
    }
    Ok(())
}

fn plan_text(plan: &Plan, digest: &str) -> String {
    let mut text = format!(
        "plan={} digest={} expected_bytes={}\n",
        plan.plan_id, digest, plan.total_expected_bytes
    );
    for item in &plan.items {
        let _ = writeln!(
            text,
            "{} {:?} expected_bytes={}",
            sanitize_text(&item.lane),
            item.path(),
            item.expected_bytes
        );
    }
    for lane in &plan.skipped {
        let _ = writeln!(
            text,
            "skipped {}: {}",
            sanitize_text(&lane.lane),
            sanitize_text(&lane.reason)
        );
    }
    text
}

fn binding(plan: &Plan, digest: String) -> ApprovalSubject {
    let subject = format!(
        "cleanup {}: {} lanes, {} B",
        plan.plan_id,
        plan.items.len(),
        plan.total_expected_bytes
    );
    ApprovalSubject::new(KIND, &subject, Some(digest))
}

fn owns_cleanup(approval: &Approval, binding: &ApprovalSubject) -> bool {
    approval.requester == "adapter:guard" && approval.handler.is_none() && binding.matches(approval)
}

fn purpose(plan: &Plan) -> String {
    const LIMIT: usize = 512;
    let mut text = "Remove build outputs from".to_owned();
    let mut length = text.chars().count();
    for (index, item) in plan.items.iter().enumerate() {
        let lane = sanitize_text(&item.lane);
        let remaining = plan.items.len() - index - 1;
        let separator = if index == 0 { " " } else { ", " };
        let more = format!(" and {remaining} more");
        let next = length + separator.len() + lane.chars().count();
        if next + more.len() * usize::from(remaining != 0) > LIMIT {
            let count = remaining + 1;
            if index == 0 {
                let _ = write!(text, " {count} lanes");
            } else {
                let _ = write!(text, " and {count} more");
            }
            break;
        }
        text.push_str(separator);
        text.push_str(&lane);
        length = next;
    }
    text
}

fn bytes(value: Option<u64>) -> String {
    value.map_or_else(|| "unknown".into(), |n| n.to_string())
}

fn state_error(error: io::Error) -> String {
    format!("E_GUARD_CLEAN_STATE: {error}")
}

fn approval_error(error: ApprovalError) -> String {
    if matches!(
        error,
        ApprovalError::Unsupported | ApprovalError::Unavailable
    ) {
        format!("{error}. {NO_APPROVAL}")
    } else {
        error.to_string()
    }
}

async fn audit(host: &Host, note: String) -> Result<(), String> {
    time::timeout(HOST_TIMEOUT, host.audit_note(note))
        .await
        .map_err(|_| "Guard cleanup audit note timed out".to_owned())?
        .map_err(|error| format!("could not send Guard cleanup audit note: {error}"))
}

async fn check_grant(host: &Host, plan: &Plan) -> Result<(), String> {
    let response = time::timeout(
        HOST_TIMEOUT,
        host.request(json!({
            "type":"adapter", "op":"info", "name":"guard",
        })),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .ok_or_else(|| {
        "E_GUARD_CLEAN_GRANT: could not verify the installed grant. Until a grant can be verified, cleanup stays a dry run."
            .to_owned()
    })?;
    let adapter = &response["adapter"];
    let grant = adapter["grant_json"]
        .as_str()
        .and_then(|value| serde_json::from_str::<Permissions>(value).ok());
    let enforced = adapter["enforced_json"]
        .as_str()
        .and_then(|value| serde_json::from_str::<Enforcement>(value).ok());
    if adapter["enabled"] != true
        || !enforced.is_some_and(|record| record.enforced.contains(&Enforce::FsWrite))
    {
        return Err("E_GUARD_CLEAN_GRANT: filesystem write enforcement is required. Without it, cleanup stays a dry run.".into());
    }
    for item in &plan.items {
        if !grant.as_ref().is_some_and(|grant| {
            grant
                .fs
                .write
                .iter()
                .any(|path| Path::new(path) == item.parent)
        }) {
            return Err(format!(
                "E_GUARD_CLEAN_GRANT: no write grant for {:?}. Without it, cleanup stays a dry run.",
                item.parent
            ));
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct Enforcement {
    enforced: Vec<Enforce>,
}
