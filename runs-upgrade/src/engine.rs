use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use oxidepm_adapter_proto::messages::OutputStream;
use oxidepm_adapter_runs::caps::{Caps, MAX_WALL_SECS};
use oxidepm_adapter_runs::record::{self, Identity, State, Store};
use oxidepm_adapter_runs_kit::approval::{Approval, HostCall};
use serde_json::{json, Value};

use crate::health;
use crate::journal::{EntryProgress, Journal, Phase, Rollout};
use crate::plan::{Continuation, Instance, Plan};
use crate::project::Project;
use crate::recovery::{files_error, Files, Next};
use crate::swap::{self, previous_path, Swapped};
use crate::{check_stop, report, Emit, NAME};

pub(crate) struct Engine<'a> {
    pub host: &'a dyn HostCall,
    pub project: &'a Project,
    pub plan: &'a Plan,
    pub deadline: Instant,
}

struct Progress<'a> {
    journal: &'a mut Journal,
    run_id: &'a str,
    index: usize,
    instance: &'a Instance,
}

impl Progress<'_> {
    fn append(&mut self, step: &str, mut data: Value) -> io::Result<()> {
        data["step"] = json!(step);
        data["run_id"] = json!(self.run_id);
        data["instance"] = json!(self.index);
        data["app"] = json!(self.instance.app);
        data["target"] = json!(self.instance.target);
        self.journal.append(data)
    }
}

struct Failure {
    state: State,
    reason: String,
    manual: Vec<String>,
}

impl Failure {
    fn failed(reason: impl ToString) -> Self {
        Self {
            state: State::Failed,
            reason: reason.to_string(),
            manual: Vec::new(),
        }
    }

    fn operation(error: io::Error) -> Self {
        let mut failure = Self::failed(&error);
        if error.kind() == io::ErrorKind::Interrupted {
            failure.state = State::Aborted;
        }
        failure
    }
}

impl Engine<'_> {
    pub fn run(
        &self,
        state: &Path,
        approval: &Approval,
        emit: &mut Emit<'_>,
    ) -> io::Result<(i32, Value)> {
        let run = Identity {
            run_id: record::new_run_id(),
            verb: NAME.into(),
            campaign: self.plan.name.clone(),
            scope_hash: self.plan.approval.digest(),
            source_id: Some(self.plan.new_sha256.clone()),
            tree_hash: None,
            caps: Caps {
                wall_secs: MAX_WALL_SECS,
                money: None,
            },
        };
        let store = Store::open(state)?;
        let mut journal = Journal::open(state, &self.plan.name)?;
        store.append(
            &run,
            State::Preflight,
            json!({"approval_id": approval.id, "decider": approval.decider}),
        )?;
        store.append(&run, State::Running, Value::Null)?;
        if self.plan.continuation.is_empty() {
            journal.append(json!({
            "step": "started",
            "run_id": run.run_id,
            "rollout": Rollout {
                root: self.project.root().to_owned(),
                new_sha256: self.plan.new_sha256.clone(),
                instances: self.plan.instances.clone(),
            },
            }))?;
        }
        let mut detail = json!({"run_id": run.run_id});
        let mut error_lines = Vec::new();
        let mut retained = Vec::new();
        let mut final_state = State::Passed;
        for (index, instance) in self.plan.instances.iter().enumerate() {
            let mut progress = Progress {
                journal: &mut journal,
                run_id: &run.run_id,
                index,
                instance,
            };
            let outcome = check_stop().map_err(Failure::operation).and_then(|()| {
                match self.plan.continuation.get(index) {
                    Some(step) => self.continue_instance(&mut progress, step),
                    None => self.upgrade(&mut progress),
                }
            });
            if let Err(failure) = outcome {
                final_state = failure.state;
                detail["app"] = json!(instance.app);
                detail["reason"] = json!(failure.reason);
                error_lines.push(format!("{}: {}", instance.app, failure.reason));
                error_lines.extend(failure.manual.iter().cloned());
                if !failure.manual.is_empty() {
                    detail["manual"] = json!(failure.manual);
                }
                break;
            }
            let previous = previous_path(self.plan, instance);
            if !instance.skipped && previous.is_file() {
                let remove = format!("rm -- {}", shell_quote(&previous.to_string_lossy()));
                retained.push(
                    json!({"app": instance.app, "previous": previous, "remove_command": remove, "gate": instance.gate}),
                );
            }
        }
        if final_state == State::Aborted {
            journal.append(json!({
                "step": "interrupted",
                "run_id": run.run_id,
                "app": detail["app"],
                "reason": detail["reason"],
            }))?;
        }
        let (code, mut result) = report::build(self.host, state, &self.plan.name)?;
        if code != 0 && final_state == State::Passed {
            final_state = State::Failed;
        }
        detail["state"] = json!(final_state);
        detail["retained"] = json!(retained);
        let reason = detail["reason"]
            .as_str()
            .map(|text| &text[..text.floor_char_boundary(2048)]);
        store.append(
            &run,
            final_state,
            json!({
                "app": detail["app"],
                "reason": reason,
                "retained_count": detail["retained"].as_array().map_or(0, Vec::len),
            }),
        )?;
        report::print(&result, emit);
        for line in error_lines {
            emit(OutputStream::Stderr, &line);
        }
        for item in retained {
            emit(
                OutputStream::Stdout,
                &format!(
                    "{}: keep the previous file until you no longer need it, then run {}",
                    item["app"].as_str().unwrap_or_default(),
                    item["remove_command"].as_str().unwrap_or_default(),
                ),
            );
        }
        result
            .as_object_mut()
            .unwrap()
            .extend(detail.as_object_mut().unwrap().clone());
        Ok((i32::from(code != 0 || final_state != State::Passed), result))
    }

    fn continue_instance(
        &self,
        progress: &mut Progress<'_>,
        step: &Continuation,
    ) -> Result<(), Failure> {
        let item = progress.instance;
        if step.next == Next::Done {
            return Ok(());
        }
        let verify = || {
            let entry = self.project.entry(&item.target)?;
            let files = Files::read(&entry, &self.plan.name, step.progress.phase)?;
            if step.files != files {
                return Err(io::Error::other("files changed since resume preflight"));
            }
            Ok(())
        };
        verify().map_err(|error| Failure::failed(files_error(item, &self.plan.name, error)))?;
        match step.next {
            Next::Start => {
                if let Some(staged) = &step.files.staged {
                    swap::discard_stage(self.project, self.plan, item, staged)
                        .map_err(Failure::failed)?;
                }
                self.upgrade(progress)
            }
            Next::Gate | Next::InstallStaged => {
                let swapped = swap::recover(
                    self.project,
                    self.plan,
                    item,
                    step.next == Next::InstallStaged,
                )
                .map_err(|error| Failure::failed(files_error(item, &self.plan.name, error)))?;
                if step.progress.phase == Phase::Planned {
                    progress
                        .append("swapped", json!({}))
                        .map_err(Failure::failed)?;
                }
                self.gate(progress, &swapped, &step.progress)
            }
            Next::RollBack => {
                let swapped =
                    if step.files.target.as_deref() == Some(&self.plan.new_sha256) {
                        Some(swap::recover(self.project, self.plan, item, false).map_err(
                            |error| Failure::failed(files_error(item, &self.plan.name, error)),
                        )?)
                    } else {
                        None
                    };
                let reason = step
                    .progress
                    .reason
                    .as_deref()
                    .unwrap_or("the previous gate failed");
                Err(self.rollback(progress, swapped.as_ref(), &step.progress, reason))
            }
            Next::Done => Ok(()),
        }
    }

    fn upgrade(&self, progress: &mut Progress<'_>) -> Result<(), Failure> {
        let instance = progress.instance;
        if instance.skipped {
            return progress
                .append("skipped", json!({"old_sha256": instance.old_sha256}))
                .map_err(Failure::failed);
        }
        let reserve = Duration::from_secs(2 * self.plan.gate_secs + 30);
        let swap_by = self.deadline - reserve;
        if Instant::now() >= swap_by {
            return Err(Failure::failed(
                "insufficient time left to restart and roll back",
            ));
        }
        progress
            .append(
                "planned",
                json!({
                    "artifact": instance.artifact,
                    "previous": previous_path(self.plan, instance),
                    "old_sha256": instance.old_sha256,
                    "new_sha256": self.plan.new_sha256,
                    "gate": instance.gate,
                }),
            )
            .map_err(Failure::failed)?;

        let swapped = match swap::swap(self.project, self.plan, instance, swap_by) {
            Ok(value) => value,
            Err(failure) => {
                let result = Failure::failed(failure.error);
                return Err(if failure.recovery_needed {
                    self.rollback_failed(progress, &result.reason)
                } else {
                    note_failure(progress, "swap_failed", result)
                });
            }
        };
        progress
            .append("swapped", json!({}))
            .map_err(Failure::failed)?;
        self.gate(progress, &swapped, &EntryProgress::default())
    }

    fn gate(
        &self,
        progress: &mut Progress<'_>,
        swapped: &Swapped,
        saved: &EntryProgress,
    ) -> Result<(), Failure> {
        let deadline = Instant::now() + Duration::from_secs(self.plan.gate_secs);
        let result = self.restart_and_wait(progress, saved, deadline, false);
        let (reason, restart_after_restore) = match result {
            Ok(()) => {
                return progress
                    .append(
                        "gated",
                        json!({"outcome": "pass", "gate": progress.instance.gate}),
                    )
                    .map_err(Failure::failed);
            }
            Err(failure) => {
                check_stop().map_err(Failure::operation)?;
                (failure.error.to_string(), !failure.refused)
            }
        };
        progress
            .append(
                "gated",
                json!({
                    "outcome": "fail", "gate": progress.instance.gate, "reason": reason,
                    "restart_after_restore": restart_after_restore,
                }),
            )
            .map_err(Failure::failed)?;
        let rollback = EntryProgress {
            restart_after_restore,
            ..EntryProgress::default()
        };
        Err(self.rollback(progress, Some(swapped), &rollback, &reason))
    }

    fn restart_and_wait(
        &self,
        progress: &mut Progress<'_>,
        saved: &EntryProgress,
        deadline: Instant,
        rollback: bool,
    ) -> Result<(), health::RestartFailure> {
        let instance = progress.instance;
        let (intent, restarted, confirmed) = if rollback {
            (
                "rollback_restarting",
                "rollback_restarted",
                Phase::RollbackRestarted,
            )
        } else {
            ("restarting", "restarted", Phase::Restarted)
        };
        check_stop()?;
        let first = health::sample(self.host, instance)?;
        let recovering_restart =
            matches!(saved.phase, Phase::Restarting | Phase::RollbackRestarting);
        if saved.phase != confirmed {
            let current = first.mark();
            if !recovering_restart {
                progress.append(intent, json!({"before": current}))?;
            }
            // A restart may have reached the daemon before the adapter could journal
            // its reply. If the app changed since the intent, gate the current process.
            if !recovering_restart || saved.restart == Some(current) {
                health::restart(self.host, instance, deadline, health::pause)?;
            }
            progress.append(restarted, json!({}))?;
            let first = health::sample(self.host, instance)?;
            return Ok(health::wait(
                self.host,
                instance,
                first,
                deadline,
                self.plan.stable_secs,
            )?);
        }
        Ok(health::wait(
            self.host,
            instance,
            first,
            deadline,
            self.plan.stable_secs,
        )?)
    }

    fn rollback(
        &self,
        progress: &mut Progress<'_>,
        swapped: Option<&Swapped>,
        saved: &EntryProgress,
        reason: &str,
    ) -> Failure {
        let restored = (|| -> io::Result<()> {
            check_stop()?;
            if let Some(swapped) = swapped {
                swapped.restore(progress.instance)?;
            }
            if saved.restart_after_restore {
                let deadline = Instant::now() + Duration::from_secs(self.plan.gate_secs);
                self.restart_and_wait(progress, saved, deadline, true)
                    .map_err(|failure| failure.error)?;
            }
            Ok(())
        })();
        match restored {
            Ok(()) => {
                let failure = Failure {
                    state: State::RolledBack,
                    reason: reason.into(),
                    manual: Vec::new(),
                };
                let event = json!({
                    "reason": reason, "gate": progress.instance.gate, "restarted": saved.restart_after_restore,
                });
                with_journal_result(progress.append("rolled_back", event), failure)
            }
            Err(error) if check_stop().is_err() && error.kind() == io::ErrorKind::Interrupted => {
                Failure::operation(error)
            }
            Err(error) => {
                self.rollback_failed(progress, &format!("{reason}; rollback failed: {error}"))
            }
        }
    }

    fn rollback_failed(&self, progress: &mut Progress<'_>, reason: &str) -> Failure {
        let instance = progress.instance;
        let old = shell_quote(&previous_path(self.plan, instance).to_string_lossy());
        let target = shell_quote(&instance.target.to_string_lossy());
        let mut failure = Failure::failed(reason);
        failure.manual = vec![
            format!("Inspect the journal with oxidepm runs-upgrade status {}.", self.plan.name),
            format!("If {old} matches SHA-256 {} and the old file is still held there, restore it with mv -- {old} {target}.", instance.old_sha256),
            format!("Once {target} matches that SHA-256, run oxidepm restart {} and check oxidepm status.", shell_quote(&instance.app)),
        ];
        note_failure(progress, "rollback_failed", failure)
    }
}

fn note_failure(progress: &mut Progress<'_>, step: &str, failure: Failure) -> Failure {
    with_journal_result(
        progress.append(step, json!({"reason": failure.reason})),
        failure,
    )
}

fn with_journal_result(result: io::Result<()>, mut failure: Failure) -> Failure {
    if let Err(error) = result {
        failure
            .reason
            .push_str(&format!("; could not append to the journal: {error}"));
    }
    failure
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}
