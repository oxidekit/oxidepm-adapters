use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use oxidepm_adapter_proto::messages::{InvokeResult, OutputStream};
use oxidepm_adapter_runs::caps::{CapKind, Caps, Ended};
use oxidepm_adapter_runs::record::{self, Identity, State, Store};
use oxidepm_adapter_runs::skeleton::{self, Outcome, Phases, Request, RunError, Verdict};
use oxidepm_adapter_runs_kit::{
    approval::{Approval, Gate},
    plan::Plan,
};
use serde_json::{json, Value};
use tokio::runtime::Handle;
use tokio::time::Instant;

use super::plan::{self, Commands};
use super::process::{require_success, resolve_dest, LOG_BYTES};
use super::{within, WALL_SECS};
use crate::legacy::service::{answer, Emit};
use crate::{PublishRunner, SshRunner};

pub(super) struct Deployment<'a> {
    pub ssh: &'a dyn SshRunner,
    pub tools: &'a dyn PublishRunner,
    pub commands: &'a Commands,
    pub plan: &'a Plan,
    pub state: &'a Path,
    pub base: &'a str,
    pub resolved: &'a str,
    pub name: &'a str,
    pub deadline: Instant,
}

impl Deployment<'_> {
    pub fn apply(self, gate: &Gate<'_>, id: &str, emit: &mut Emit<'_>) -> io::Result<InvokeResult> {
        let approval = gate.consume(self.plan, id)?;
        let store = Store::open(self.state)?;
        let request = Request {
            verb: "runs-remote-device".into(),
            campaign: self.name.into(),
            scope_hash: self.plan.digest(),
            source_id: None,
            tree_hash: self.plan.fields["package"]["sha256"]
                .as_str()
                .map(str::to_owned),
            caps: Caps {
                wall_secs: WALL_SECS,
                money: None,
            },
        };
        let mut worker = Worker {
            device: self,
            store: &store,
            emit,
            approval,
            kernel_log: None,
            previous: None,
            display: None,
        };
        let run = match skeleton::execute(&store, request, &mut worker) {
            Ok(record) => record,
            Err(RunError::Busy(record)) => *record,
            Err(RunError::Io(error)) => return Err(error),
        };
        let mut fields = plan::fields(worker.device.plan);
        fields["dry_run"] = json!(false);
        fields["run"] = record::view(&run);
        fields["kernel_log"] = json!(worker.kernel_log);
        if let Some(previous) = worker.previous {
            fields["previous"] = json!(previous);
        }
        if let Some(display) = worker.display {
            fields["display"] = json!(display);
        }
        let passed = run.state == State::Passed;
        if let Some(reason) = run.detail["reason"].as_str() {
            (worker.emit)(OutputStream::Stderr, reason);
        }
        (worker.emit)(
            if passed {
                OutputStream::Stdout
            } else {
                OutputStream::Stderr
            },
            if passed {
                "Device deploy PASS"
            } else {
                "Device deploy FAIL"
            },
        );
        Ok(answer(i32::from(!passed), fields))
    }
}

struct Worker<'a, 'emit, 'out> {
    device: Deployment<'a>,
    store: &'a Store,
    emit: &'emit mut Emit<'out>,
    approval: Approval,
    kernel_log: Option<PathBuf>,
    previous: Option<&'static str>,
    display: Option<&'static str>,
}

impl Worker<'_, '_, '_> {
    fn step<T>(&mut self, run: &Identity, name: &str, result: io::Result<T>) -> io::Result<T> {
        let mut detail = json!({"step": name, "ok": result.is_ok()});
        if let Err(error) = &result {
            let text = error.to_string();
            detail["error"] = json!(&text[..text.floor_char_boundary(512)]);
        }
        self.store.append(run, State::Running, detail.clone())?;
        (self.emit)(OutputStream::Status, &detail.to_string());
        result
    }

    async fn check_path(&mut self, run: &Identity, step: &str) -> io::Result<()> {
        let result = async {
            let resolved = resolve_dest(
                self.device.ssh,
                self.device.base,
                &self.device.commands.guard.argv,
            )
            .await?;
            if resolved != self.device.resolved {
                return Err(io::Error::other(
                    "device destination changed after the preview",
                ));
            }
            Ok(())
        }
        .await;
        self.step(run, step, result)
    }

    async fn deploy(&mut self, run: &Identity) -> io::Result<()> {
        let commands = self.device.commands;
        if let Some(command) = &commands.stop {
            self.check_path(run, "path_before_stop").await?;
            let stop = async {
                let output = self.device.ssh.run(&command.argv).await?;
                require_success("stop previous program", &output)?;
                match output.stdout.strip_suffix('\n') {
                    Some("stopped") => Ok("stopped"),
                    Some("not stopped (no valid pid record)") => {
                        Ok("not stopped (no valid pid record)")
                    }
                    _ => Err(io::Error::other("unexpected result from stop command")),
                }
            }
            .await;
            let previous = self.step(run, command.step, stop)?;
            self.previous = Some(previous);
            (self.emit)(OutputStream::Stdout, &format!("previous: {previous}"));
        }

        self.check_path(run, "path_before_transfer").await?;
        let transfer = self
            .device
            .tools
            .rsync(&commands.transfer)
            .await
            .and_then(|output| require_success("rsync", &output));
        // Re-check even if rsync failed after performing a partial transfer.
        let transfer = self.step(run, "rsync", transfer);
        let after = self.check_path(run, "path_after_transfer").await;
        after?;
        transfer?;

        if let Some(command) = &commands.chown {
            let result = self
                .device
                .ssh
                .run(&command.argv)
                .await
                .and_then(|output| require_success("chown", &output));
            self.step(run, command.step, result)?;
        }

        self.launch_and_capture(run).await?;

        let result = self
            .device
            .ssh
            .run(&commands.display.argv)
            .await
            .and_then(|output| match output.exit_code {
                Some(0) => Ok(true),
                Some(1) => Ok(false),
                _ => Err(io::Error::other(format!(
                    "display check failed (exit {:?})",
                    output.exit_code
                ))),
            });
        let healthy = self.step(run, commands.display.step, result)?;
        if healthy {
            self.display = Some("healthy");
        } else {
            self.display = Some("dead");
            let restart = commands.restart.as_ref().ok_or_else(|| {
                io::Error::other("display is dead and no restart command is configured")
            })?;
            let result = self
                .device
                .ssh
                .run(&restart.argv)
                .await
                .and_then(|output| require_success("display restart", &output));
            self.step(run, restart.step, result)?;
            self.display = Some("restarted");
        }
        Ok(())
    }

    async fn launch_and_capture(&mut self, run: &Identity) -> io::Result<()> {
        let command = &self.device.commands.launch;
        const CAPTURE_HEADER_BYTES: usize = 96;
        let result = self
            .device
            .ssh
            .capture(&command.argv, LOG_BYTES + CAPTURE_HEADER_BYTES)
            .await;
        let (exit, data) = self.step(run, "capture_connection", result)?;
        let Some(data) = data.strip_prefix(b"capture_started\n") else {
            return self.step(
                run,
                "capture_start",
                Err(io::Error::other("could not start kernel log capture")),
            );
        };
        self.step(run, "capture_start", Ok(()))?;
        let mut parts = data.splitn(2, |&byte| byte == b'\n');
        let launcher = parts.next().expect("first capture field");
        let Some(data) = parts.next() else {
            return self.step(
                run,
                "launcher",
                Err(io::Error::other("launcher did not report an exit status")),
            );
        };
        let launch = if launcher == b"launcher:0" {
            Ok(())
        } else {
            Err(io::Error::other("launcher failed"))
        };
        let launch = self.step(run, "launcher", launch);
        let wait = data
            .strip_prefix(b"waited\n")
            .ok_or_else(|| io::Error::other("kernel log capture wait failed"));
        let data = self.step(run, "capture_wait", wait)?;
        let log = data
            .strip_prefix(b"capture_ready\n")
            .filter(|body| body.len() <= LOG_BYTES && exit == Some(0))
            .ok_or_else(|| io::Error::other("kernel log capture failed"));
        let log = self.step(run, "capture_read", log)?;
        let path = self
            .device
            .state
            .join("device")
            .join(&run.run_id)
            .join("kernel.log");
        let write = write_log(&path, log);
        self.step(run, "kernel_log", write)?;
        self.kernel_log = Some(path);
        launch
    }
}

fn private_dir(path: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::other("device log directory must be private"));
    }
    Ok(())
}

fn write_log(path: &Path, data: &[u8]) -> io::Result<()> {
    let dir = File::open(path.parent().expect("device run directory"))?;
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    let result = file
        .write_all(data)
        .and_then(|()| file.sync_all())
        .and_then(|()| dir.sync_all());
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

impl Phases for Worker<'_, '_, '_> {
    fn preflight(&mut self, run: &Identity) -> Result<(), String> {
        let dir = self.device.state.join("device");
        private_dir(&dir)
            .and_then(|()| private_dir(&dir.join(&run.run_id)))
            .map_err(|error| error.to_string())
    }

    fn run(&mut self, run: &Identity) -> io::Result<Outcome> {
        let deadline = self.device.deadline;
        let result = Handle::current().block_on(within(deadline, self.deploy(run)));
        let mut detail = json!({
            "approval_id": self.approval.id,
            "approved_by": self.approval.decider,
            "deleted": self.device.plan.fields["deleted"],
            "deleted_directories": self.device.plan.fields["deleted_directories"],
            "kernel_log": self.kernel_log,
            "previous": self.previous,
            "display": self.display,
        });
        let ended = match result {
            Ok(()) => Ended::Exited(0),
            Err(error) => {
                let text = error.to_string();
                detail["reason"] = Value::String(text[..text.floor_char_boundary(1024)].into());
                if error.kind() == io::ErrorKind::TimedOut {
                    Ended::Capped(CapKind::Wall)
                } else {
                    Ended::Exited(1)
                }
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
                    .unwrap_or("device deploy failed")
                    .into(),
            )
        }
    }
}
