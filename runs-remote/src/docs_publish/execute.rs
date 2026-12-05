use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;
use std::time::Duration;

use oxidepm_adapter_proto::messages::{InvokeResult, OutputStream};
use oxidepm_adapter_runs::caps::{Caps, Ended};
use oxidepm_adapter_runs::record::{self, Identity, State, Store};
use oxidepm_adapter_runs::skeleton::{self, Outcome, Phases, Request, RunError, Verdict};
use oxidepm_adapter_runs_kit::approval::{Approval, Gate};
use serde_json::json;
use tokio::runtime::Handle;
use tokio::time::{timeout_at, Instant};

use super::live::check_site;
use super::plan::{Command, Prepared};
use super::process::PublishRunner;
use super::site::Site;
use super::spec::Spec;
use crate::legacy::service::{answer, Emit};
use crate::SshRunner;

// Keep time for both rollback commands and the final record.
const WALL_SECS: u64 = 880;
const ROLLBACK_SECS: u64 = 60;

pub(super) struct Publish<'a> {
    pub ssh: &'a dyn SshRunner,
    pub tools: &'a dyn PublishRunner,
    pub spec: &'a Spec,
    pub source: &'a Site,
    pub cwd: &'a Path,
    pub prepared: &'a Prepared<'a>,
}

impl Publish<'_> {
    pub fn apply(
        self,
        gate: &Gate<'_>,
        id: &str,
        state: &Path,
        emit: &mut Emit<'_>,
    ) -> io::Result<InvokeResult> {
        // Share the remote deployment lock so approvals cannot start interleaved swaps.
        let lock = File::open(state)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::other("another deployment is active"));
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
        let approval = gate.consume(&self.prepared.plan, id)?;
        let store = Store::open(state)?;
        let prepared = self.prepared;
        let request = Request {
            verb: "runs-remote-docs-publish".into(),
            campaign: self.spec.name.clone(),
            scope_hash: prepared.digest.clone(),
            source_id: None,
            tree_hash: Some(
                prepared.plan.fields["tree_hash"]
                    .as_str()
                    .expect("plan tree")
                    .into(),
            ),
            caps: Caps {
                wall_secs: WALL_SECS,
                money: None,
            },
        };
        let deadline = Instant::now() + Duration::from_secs(WALL_SECS);
        let mut deployment = Deployment {
            publish: self,
            deadline,
            work_deadline: deadline - Duration::from_secs(ROLLBACK_SECS),
            emit,
            approval,
            previous_kept: false,
            activated: false,
            failed_step: "site",
        };
        let record = match skeleton::execute(&store, request, &mut deployment) {
            Ok(record) => record,
            Err(RunError::Busy(record)) => *record,
            Err(RunError::Io(error)) => return Err(error),
        };
        let passed = record.state == State::Passed;
        let rolled_back = record.state == State::RolledBack;
        if let Some(reason) = record.detail["reason"].as_str() {
            (deployment.emit)(OutputStream::Stderr, reason);
        }
        if let Some(error) = record.detail["rollback_error"].as_str() {
            (deployment.emit)(OutputStream::Stderr, &format!("Rollback failed: {error}"));
        }
        (deployment.emit)(
            if passed {
                OutputStream::Stdout
            } else {
                OutputStream::Stderr
            },
            match (passed, rolled_back) {
                (true, _) => "Documentation publish PASS",
                (_, true) => "Documentation publish FAIL (rolled_back)",
                _ => "Documentation publish FAIL",
            },
        );
        let mut fields = prepared.fields(false);
        fields["verdict"] = json!(if passed { "PASS" } else { "FAIL" });
        fields["rolled_back"] = json!(rolled_back);
        fields["run"] = record::view(&record);
        Ok(answer(i32::from(!passed), fields))
    }
}

struct Deployment<'a, 'emit, 'out> {
    publish: Publish<'a>,
    deadline: Instant,
    work_deadline: Instant,
    emit: &'emit mut Emit<'out>,
    approval: Approval,
    previous_kept: bool,
    activated: bool,
    failed_step: &'static str,
}

impl Deployment<'_, '_, '_> {
    fn check_site_digest(&self) -> io::Result<()> {
        let current = Site::read(self.publish.cwd, &self.publish.spec.site_dir)?;
        if current.digest != self.publish.source.digest {
            return Err(io::Error::other("site_dir changed during publish"));
        }
        Ok(())
    }

    async fn deploy(&mut self) -> io::Result<()> {
        let commands = &self.publish.prepared.commands;
        self.check_site_digest()?;
        self.failed_step = "preflight";
        self.ssh(
            "Check the remote folders",
            &commands.preflight,
            self.work_deadline,
        )
        .await?;

        self.failed_step = "transfer";
        (self.emit)(
            OutputStream::Stdout,
            "Transfer documentation to the staging folder",
        );
        let transfer = timeout_at(
            self.work_deadline,
            self.publish.tools.rsync(&commands.transfer.args),
        )
        .await
        .map_err(|_| io::Error::other("rsync timed out"))??;
        command_result("rsync", transfer)?;

        self.failed_step = "site";
        self.check_site_digest()?;

        self.failed_step = "clear_previous";
        self.ssh(
            "Clear an older previous folder",
            &commands.clear_previous,
            self.work_deadline,
        )
        .await?;
        self.failed_step = "keep_previous";
        let previous = self
            .ssh(
                "Keep the previous live folder",
                &commands.keep_previous,
                self.work_deadline,
            )
            .await?;
        self.previous_kept = previous.lines().last() == Some("kept");

        self.failed_step = "activate";
        self.ssh(
            "Activate the new folder",
            &commands.activate,
            self.work_deadline,
        )
        .await?;
        self.activated = true;

        self.failed_step = "live";
        (self.emit)(OutputStream::Stdout, "Check the live documentation site");
        check_site(
            self.publish.tools,
            &self.publish.prepared.live,
            self.publish.spec.live_wait_secs,
            self.work_deadline,
        )
        .await
    }

    async fn ssh(
        &mut self,
        label: &str,
        command: &Command,
        deadline: Instant,
    ) -> io::Result<String> {
        (self.emit)(OutputStream::Stdout, label);
        let output = timeout_at(deadline, self.publish.ssh.run(&command.args))
            .await
            .map_err(|_| io::Error::other(format!("{label} timed out")))?
            .map_err(|error| io::Error::other(format!("{label}: {error}")))?;
        command_result(label, output)
    }

    async fn restore(&mut self) -> io::Result<bool> {
        let commands = &self.publish.prepared.commands;
        if self.activated {
            self.ssh(
                "Keep the failed site in the quarantine folder",
                &commands.quarantine,
                self.deadline,
            )
            .await?;
        }
        if self.previous_kept {
            self.ssh(
                "Restore the previous site",
                &commands.restore,
                self.deadline,
            )
            .await?;
        }
        Ok(self.activated || self.previous_kept)
    }
}

impl Phases for Deployment<'_, '_, '_> {
    fn preflight(&mut self, _: &Identity) -> Result<(), String> {
        Ok(())
    }

    fn run(&mut self, _: &Identity) -> io::Result<Outcome> {
        let result = Handle::current().block_on(self.deploy());
        let mut detail = json!({
            "approval_id": self.approval.id,
            "approved_by": self.approval.decider,
            "host": self.publish.spec.host,
            "remote_dir": self.publish.spec.remote_dir,
            "previous_kept": self.previous_kept,
        });
        let ended = match result {
            Ok(()) => Ended::Exited(0),
            Err(error) => {
                detail["failed_step"] = json!(self.failed_step);
                detail["reason"] = json!(error.to_string());
                Ended::Exited(1)
            }
        };
        Ok(Outcome { ended, detail })
    }

    fn judge(&mut self, _: &Identity, outcome: &Outcome) -> Verdict {
        if outcome.ended == Ended::Exited(0) {
            Verdict::Pass
        } else {
            Verdict::Fail(
                outcome.detail["reason"]
                    .as_str()
                    .unwrap_or("Publish failed")
                    .into(),
            )
        }
    }

    fn rollback(&mut self, _: &Identity, _: &str) -> io::Result<bool> {
        Handle::current().block_on(self.restore())
    }
}

fn command_result(label: &str, output: crate::SshOutput) -> io::Result<String> {
    if output.exit_code == Some(0) {
        return Ok(output.stdout);
    }
    let message: String = output
        .stderr
        .chars()
        .filter(|c| !c.is_control())
        .take(512)
        .collect();
    Err(io::Error::other(format!(
        "{label} failed (exit {:?}): {message}",
        output.exit_code
    )))
}
