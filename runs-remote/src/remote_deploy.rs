use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;
use std::time::Duration;

use oxidepm_adapter_proto::messages::{InvokeParams, InvokeResult, OutputStream};
use oxidepm_adapter_proto::text::has_control;
use oxidepm_adapter_proto::Limits;
use oxidepm_adapter_runs::caps::{CapKind, Caps, Ended};
use oxidepm_adapter_runs::record::{self, Identity, State, Store};
use oxidepm_adapter_runs::skeleton::{self, Outcome, Phases, Request, RunError, Verdict};
use oxidepm_adapter_runs_kit::approval::{Approval, Gate, HostCall};
use oxidepm_adapter_runs_kit::plan::Plan;
use serde_json::{json, Value};
use tokio::runtime::Handle;
use tokio::time::{timeout_at, Instant};

use crate::legacy::deploy::{step_action, DeployArgs, CURRENT_BRANCH};
use crate::legacy::service::{check_plan, finish, Emit};
use crate::legacy::shell::{cwd_command, shell_quote, valid_branch};
use crate::legacy::ssh::{SshRunner, Step};
use crate::remote::{invalid, NAME};

const APPROVAL_KIND: &str = "runs.deploy";
const VERB: &str = "runs-remote-deploy";
const SAMPLE_APPROVAL_ID: &str = "apr_00000000000000000000000000000000";
// Leave time for the approval reply and the final record within the manifest's deadline.
const WALL_SECS: u64 = 880;

pub fn run(
    runner: &impl SshRunner,
    host: &dyn HostCall,
    state: &Path,
    call: &InvokeParams,
    emit: &mut Emit<'_>,
) -> io::Result<InvokeResult> {
    let args = DeployArgs::parse(call, true).map_err(invalid)?;
    let preview = Prepared::new(&args, None)?;
    if !args.common.request && args.approval.is_none() {
        preview.print(emit);
        emit(OutputStream::Stdout, "dry run (default); add --request");
        return Ok(finish(0, preview.fields, preview.steps));
    }
    if args.common.dry_run {
        return Err(invalid("approval commands require a live invocation"));
    }

    let gate = Gate {
        host,
        adapter: NAME,
        actor: &call.actor,
        dry_run: call.dry_run,
    };
    let deadline = Instant::now() + Duration::from_secs(WALL_SECS);
    if let Some(id) = args.approval {
        // Each deploy process appends to the same record. Hold the lock from the
        // fresh remote snapshot through the last record so two writers cannot
        // interleave records or use the same stale snapshot.
        let state_lock = File::open(state)?;
        match state_lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::other("another deployment is active"));
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
        let snapshot = Handle::current().block_on(inspect(runner, &args, deadline))?;
        let prepared = Prepared::new(&args, Some(&snapshot))?;
        let approval = gate.consume(&prepared.plan, id)?;
        let store = Store::open(state)?;
        return execute(
            &store,
            campaign(args.common.host),
            runner,
            prepared,
            approval,
            deadline,
            emit,
        );
    }

    let snapshot = Handle::current().block_on(inspect(runner, &args, deadline))?;
    let mut prepared = Prepared::new(&args, Some(&snapshot))?;
    // Budget for the printed command before creating an inbox entry. Gate checks the ID format.
    let command = approval_command(&args);
    if command.len() + SAMPLE_APPROVAL_ID.len() > Limits::PROTOCOL_1.invoke_output_frame {
        return Err(invalid("The approval command is too long to print"));
    }
    set_approval_commands(&mut prepared.fields, &command, SAMPLE_APPROVAL_ID);
    check_plan(&prepared.fields, &prepared.steps).map_err(invalid)?;
    let approval = gate.request(
        &prepared.plan,
        "Pull changes, run any specified post-deploy command, and restart remote processes",
    )?;
    let id = approval["id"]
        .as_str()
        .expect("approval ID checked by the gate");
    set_approval_commands(&mut prepared.fields, &command, id);
    prepared.print(emit);
    emit(OutputStream::Stdout, &format!("Approval ID: {id}"));
    for field in ["approve_command", "deploy_command"] {
        emit(
            OutputStream::Stdout,
            prepared.fields[field].as_str().expect("approval command"),
        );
    }
    Ok(finish(0, prepared.fields, prepared.steps))
}

fn set_approval_commands(fields: &mut Value, command: &str, id: &str) {
    fields["approval_id"] = json!(id);
    fields["approve_command"] = json!(format!("oxidepm approvals approve {id}"));
    fields["deploy_command"] = json!(format!("{command}{id}"));
}

struct Snapshot {
    previous: String,
    resolved_branch: Option<String>,
    dirty: bool,
}

async fn inspect(
    runner: &impl SshRunner,
    args: &DeployArgs<'_>,
    deadline: Instant,
) -> io::Result<Snapshot> {
    let host = args.common.host;
    let cwd = cwd_command(args.common.cwd);
    let head = Step::strict("previous_commit", host, format!("{cwd}git rev-parse HEAD"));
    let previous = read_step(runner, head, deadline).await?;
    let previous = previous.trim_end_matches(['\r', '\n']);
    if !matches!(previous.len(), 40 | 64)
        || !previous
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(io::Error::other(
            "The remote checkout did not report a Git commit ID",
        ));
    }

    let status = Step::strict(
        "working_tree",
        host,
        format!("{cwd}GIT_OPTIONAL_LOCKS=0 git status --porcelain"),
    );
    let dirty = !read_step(runner, status, deadline).await?.is_empty();
    let resolved_branch = if args.branch.is_none() {
        let branch = read_step(runner, args.resolve_branch(Step::strict), deadline).await?;
        let branch = branch.trim_end_matches(['\r', '\n']);
        if branch == "HEAD" || !valid_branch(branch) || has_control(branch, false) {
            return Err(io::Error::other(
                "Could not resolve the remote branch. Pass --branch to select one.",
            ));
        }
        Some(branch.to_string())
    } else {
        None
    };
    Ok(Snapshot {
        previous: previous.into(),
        resolved_branch,
        dirty,
    })
}

async fn read_step(runner: &impl SshRunner, step: Step, deadline: Instant) -> io::Result<String> {
    let output = timeout_at(deadline, runner.run(&step.argv))
        .await
        .map_err(|_| {
            io::Error::new(io::ErrorKind::TimedOut, "Remote checkout check timed out")
        })??;
    if output.exit_code != Some(0) {
        return Err(io::Error::other(format!(
            "Remote checkout check failed ({})",
            step.step
        )));
    }
    Ok(output.stdout)
}

struct Prepared {
    plan: Plan,
    fields: Value,
    steps: Vec<Step>,
}

impl Prepared {
    fn new(args: &DeployArgs<'_>, snapshot: Option<&Snapshot>) -> io::Result<Self> {
        let remote_dir = args.common.cwd.unwrap_or(".");
        if [
            Some(remote_dir),
            args.branch,
            Some(args.restart),
            Some(args.remote_bin),
        ]
        .into_iter()
        .flatten()
        .any(|value| has_control(value, false))
            || args.post.is_some_and(|command| has_control(command, true))
        {
            return Err(invalid("Remote options must be free of control characters"));
        }
        let branch = args
            .branch
            .or_else(|| snapshot.and_then(|remote| remote.resolved_branch.as_deref()));
        let display_branch = branch.unwrap_or(CURRENT_BRANCH);
        let mut steps = args.steps(display_branch, Step::strict);
        if branch.is_none() {
            steps.insert(0, args.resolve_branch(Step::strict));
        }
        let host = args.common.host;
        let plan = Plan::new(
            APPROVAL_KIND,
            format!("deploy {host} {remote_dir}"),
            json!({
                "host": host,
                "cwd": args.common.cwd,
                "branch": display_branch,
                "restart": args.restart,
                "post": args.post,
                "remote_bin": args.remote_bin,
                "previous_commit": snapshot.map(|remote| &remote.previous),
            }),
        )?;
        let mut fields = plan.fields.clone();
        fields["dry_run"] = json!(snapshot.is_none());
        fields["plan_digest"] = json!(plan.digest());
        fields["working_tree_dirty"] = json!(snapshot.map(|remote| remote.dirty));
        check_plan(&fields, &steps).map_err(invalid)?;
        Ok(Self {
            plan,
            fields,
            steps,
        })
    }

    fn print(&self, emit: &mut Emit<'_>) {
        emit(OutputStream::Stdout, &self.plan.subject);
        for step in &self.steps {
            emit(OutputStream::Stdout, &json!(step.argv).to_string());
        }
        if let Some(commit) = self.fields["previous_commit"].as_str() {
            emit(OutputStream::Stdout, &format!("Previous commit: {commit}"));
        }
        if self.fields["working_tree_dirty"] == true {
            emit(OutputStream::Stdout, "The remote working tree has changes");
        }
        let digest = self.fields["plan_digest"].as_str().expect("plan digest");
        emit(OutputStream::Stdout, &format!("Plan digest: {digest}"));
    }
}

fn campaign(host: &str) -> String {
    let host: String = host
        .bytes()
        .take(57)
        .map(|b| match b {
            b if b.is_ascii_alphanumeric() => char::from(b.to_ascii_lowercase()),
            b'-' | b'_' => char::from(b),
            _ => '-',
        })
        .collect();
    format!("deploy-{host}")
}

fn approval_command(args: &DeployArgs<'_>) -> String {
    let mut command = format!(
        "oxidepm runs-remote deploy {}",
        shell_quote(args.common.host)
    );
    for (flag, value) in [
        ("--cwd", args.common.cwd),
        ("--branch", args.branch),
        ("--restart", Some(args.restart)),
        ("--post", args.post),
        ("--remote-bin", Some(args.remote_bin)),
    ] {
        if let Some(value) = value {
            command.push_str(&format!(" {flag} {}", shell_quote(value)));
        }
    }
    command.push_str(" --approval ");
    command
}

fn execute(
    store: &Store,
    campaign: String,
    runner: &impl SshRunner,
    mut prepared: Prepared,
    approval: Approval,
    deadline: Instant,
    emit: &mut Emit<'_>,
) -> io::Result<InvokeResult> {
    let previous = prepared.fields["previous_commit"]
        .as_str()
        .expect("live plan commit");
    let rollback = Step::strict(
        "recover",
        prepared.fields["host"].as_str().expect("plan host"),
        format!(
            "{}git reset --keep {previous}",
            cwd_command(prepared.fields["cwd"].as_str()),
        ),
    );
    let recovery = format!(
        "ssh {}",
        rollback
            .argv
            .iter()
            .map(|arg| shell_quote(arg))
            .collect::<Vec<_>>()
            .join(" ")
    );

    let request = Request {
        verb: VERB.into(),
        campaign,
        scope_hash: prepared.plan.digest(),
        source_id: Some(previous.into()),
        tree_hash: None,
        caps: Caps {
            wall_secs: WALL_SECS,
            money: None,
        },
    };
    let mut deploy = Deploy {
        runner,
        steps: &mut prepared.steps,
        emit,
        deadline,
        approval,
        completed: 0,
        exit_code: 0,
    };
    let record = match skeleton::execute(store, request, &mut deploy) {
        Ok(record) => record,
        Err(RunError::Busy(record)) => *record,
        Err(RunError::Io(error)) => {
            if deploy.completed > 0 {
                (deploy.emit)(
                    OutputStream::Stderr,
                    &format!("Manual recovery: {recovery}"),
                );
            }
            return Err(error);
        }
    };

    let code = if record.state == State::Passed {
        (deploy.emit)(OutputStream::Stdout, "Deploy complete");
        0
    } else {
        if let Some(reason) = record.detail["reason"].as_str() {
            (deploy.emit)(OutputStream::Stderr, reason);
        }
        (deploy.emit)(
            OutputStream::Stderr,
            &format!("Manual recovery: {recovery}"),
        );
        prepared.fields["manual_rollback"] = json!(recovery);
        deploy.exit_code.max(1)
    };
    let completed = deploy.completed;
    prepared.fields["run"] = record::view(&record);
    prepared.steps.truncate(completed);
    Ok(finish(code, prepared.fields, prepared.steps))
}

struct Deploy<'a, 'output, R> {
    runner: &'a R,
    steps: &'a mut [Step],
    emit: &'a mut Emit<'output>,
    deadline: Instant,
    approval: Approval,
    completed: usize,
    exit_code: i32,
}

impl<R: SshRunner> Phases for Deploy<'_, '_, R> {
    fn preflight(&mut self, _: &Identity) -> Result<(), String> {
        Ok(())
    }

    fn run(&mut self, run: &Identity) -> io::Result<Outcome> {
        let mut detail = json!({
            "previous_commit": run.source_id,
            "approval_id": self.approval.id,
            "approved_by": self.approval.decider,
        });
        let mut ended = Ended::Exited(0);
        for step in &mut *self.steps {
            let (label, failure, code) = step_action(step.step);
            if Instant::now() >= self.deadline {
                ended = Ended::Capped(CapKind::Wall);
                break;
            }
            let timed_out = Handle::current().block_on(async {
                timeout_at(
                    self.deadline,
                    step.run(label, false, self.runner, self.emit),
                )
                .await
                .is_err()
            });
            self.completed += 1;
            if timed_out {
                step.ok = Some(false);
                detail["failed_step"] = json!(step.step);
                ended = Ended::Capped(CapKind::Wall);
                break;
            }
            if step.failed() {
                self.exit_code = code;
                detail["failed_step"] = json!(step.step);
                detail["reason"] = json!(failure);
                ended = Ended::Exited(code);
                break;
            }
        }
        Ok(Outcome { ended, detail })
    }

    fn judge(&mut self, _: &Identity, outcome: &Outcome) -> Verdict {
        if outcome.ended == Ended::Exited(0) {
            Verdict::Pass
        } else {
            Verdict::Fail(
                outcome.detail["reason"]
                    .as_str()
                    .unwrap_or("Deploy failed")
                    .into(),
            )
        }
    }
}
