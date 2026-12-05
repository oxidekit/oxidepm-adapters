use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use oxidepm_adapter_proto::messages::OutputStream;
use oxidepm_adapter_runs::caps::{Caps, MAX_WALL_SECS};
use oxidepm_adapter_runs::record::{self, Identity, State, Store};
use oxidepm_adapter_runs_kit::approval::{Approval, HostCall};
use serde_json::{json, Value};

use crate::health;
use crate::journal::Journal;
use crate::plan::{Instance, Plan};
use crate::project::Project;
use crate::swap::{self, previous_path, Swapped};
use crate::{Emit, NAME};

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
}

impl Engine<'_> {
    pub fn run_from(
        &self,
        first: usize,
        state: &Path,
        approval: &Approval,
        emit: &mut Emit<'_>,
    ) -> io::Result<(State, Value)> {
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
        let mut result = json!({"name": self.plan.name, "run_id": run.run_id});
        let mut retained = Vec::new();
        let mut final_state = State::Passed;
        for (index, instance) in self.plan.instances.iter().enumerate().skip(first) {
            let mut progress = Progress {
                journal: &mut journal,
                run_id: &run.run_id,
                index,
                instance,
            };
            if let Err(failure) = self.upgrade(&mut progress) {
                final_state = failure.state;
                result["app"] = json!(instance.app);
                result["reason"] = json!(failure.reason);
                emit(
                    OutputStream::Stderr,
                    &format!("{}: {}", instance.app, failure.reason),
                );
                for line in &failure.manual {
                    emit(OutputStream::Stderr, line);
                }
                if !failure.manual.is_empty() {
                    result["manual"] = json!(failure.manual);
                }
                break;
            }
            if instance.skipped {
                emit(
                    OutputStream::Stdout,
                    &format!("{}: skipped, target is already current", instance.app),
                );
            } else {
                let previous = previous_path(self.plan, instance);
                let remove = format!("rm -- {}", shell_quote(&previous.to_string_lossy()));
                emit(OutputStream::Stdout, &format!(
                    "{}: passed (gate: {}). When you no longer need the previous file, remove it with {remove}",
                    instance.app, instance.gate.label()
                ));
                retained.push(
                    json!({"app": instance.app, "previous": previous, "remove_command": remove, "gate": instance.gate}),
                );
            }
        }
        result["state"] = json!(final_state);
        result["retained"] = json!(retained);
        let reason = result["reason"]
            .as_str()
            .map(|text| &text[..text.floor_char_boundary(2048)]);
        store.append(
            &run,
            final_state,
            json!({
                "app": result["app"],
                "reason": reason,
                "retained_count": result["retained"].as_array().map_or(0, Vec::len),
            }),
        )?;
        Ok((final_state, result))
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
        if let Err(error) = progress.append("swapped", json!({})) {
            return Err(self.rollback(progress, &swapped, false, &error.to_string()));
        }

        let deadline = Instant::now() + Duration::from_secs(self.plan.gate_secs);
        let (gated, restart_again) =
            match health::restart(self.host, instance, deadline, std::thread::sleep) {
                Ok(()) => {
                    let first = health::sample(self.host, instance);
                    let gate = progress.append("restarted", json!({})).and_then(|()| {
                        health::wait(self.host, instance, first?, deadline, self.plan.stable_secs)
                    });
                    (gate, true)
                }
                Err(failure) => (Err(failure.error), !failure.refused),
            };
        let reason = match gated {
            Ok(()) => {
                match progress.append("gated", json!({"outcome": "pass", "gate": instance.gate})) {
                    Ok(()) => return Ok(()),
                    Err(error) => error.to_string(),
                }
            }
            Err(error) => {
                let mut reason = error.to_string();
                if let Err(error) = progress.append(
                    "gated",
                    json!({
                        "outcome": "fail", "gate": instance.gate, "reason": reason,
                    }),
                ) {
                    reason.push_str(&format!("; could not journal the failed gate: {error}"));
                }
                reason
            }
        };
        Err(self.rollback(progress, &swapped, restart_again, &reason))
    }

    fn rollback(
        &self,
        progress: &mut Progress<'_>,
        swapped: &Swapped,
        restart_again: bool,
        reason: &str,
    ) -> Failure {
        let instance = progress.instance;
        let restored = swapped.restore(instance).and_then(|()| {
            if !restart_again {
                return Ok(());
            }
            let deadline = Instant::now() + Duration::from_secs(self.plan.gate_secs);
            health::restart(self.host, instance, deadline, std::thread::sleep)
                .map_err(|failure| failure.error)?;
            let first = health::sample(self.host, instance)?;
            health::wait(self.host, instance, first, deadline, self.plan.stable_secs)
        });
        match restored {
            Ok(()) => {
                let failure = Failure {
                    state: State::RolledBack,
                    reason: reason.into(),
                    manual: Vec::new(),
                };
                let event =
                    json!({"reason": reason, "gate": instance.gate, "restarted": restart_again});
                with_journal_result(progress.append("rolled_back", event), failure)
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
