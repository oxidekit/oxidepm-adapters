use std::time::Duration;

use oxidepm_adapter_kit::approval::ApprovalError;
use oxidepm_adapter_sdk::{HostError, Output};
use oxidepm_core::approval::ApprovalState;
use serde_json::{json, Value};

use crate::confine::{Confined, View};
use crate::decide::{binding_digest, Recipient, KIND};
use crate::exec::{self, Approved, Outcome, Stream};
use crate::uses::{Batch, Uses};
use crate::{Error, Flow, Policy, Secret, Target};

impl Flow<'_> {
    pub async fn consume_once(
        &self,
        uses: &mut Uses,
        id: &str,
        out: &Output,
    ) -> Result<Value, Error> {
        let result = self.claim(uses, id, out).await;
        if result.as_ref().is_err_and(|error| {
            !matches!(
                error,
                Error::UsesFile | Error::PolicyChanged | Error::StartFailed
            )
        }) {
            self.record(
                uses,
                format!("use refused (approval {})", crate::audit_id(id)),
            )
            .await?;
        }
        result
    }

    async fn claim(&self, uses: &mut Uses, id: &str, out: &Output) -> Result<Value, Error> {
        let (batch_index, grant_index) = uses.locate(id)?;
        if matches!(uses.batches[batch_index].target, Recipient::Rotate { .. }) {
            return Err(Error::Binding);
        }
        if uses.batches[batch_index]
            .grants
            .iter()
            .any(|grant| grant.claiming && grant.id != id)
        {
            return Err(Error::ClaimInProgress);
        }
        self.check_approved(uses, batch_index, grant_index).await?;
        // Everything that can fail without the value leaving this process happens before the
        // claim, so a missing program or an unreadable value leaves the approval unused.
        let delivery = match uses.batches[batch_index].target {
            Recipient::Run => Some(self.prepare_run(&uses.batches[batch_index])?),
            Recipient::App { .. } => None,
            Recipient::Rotate { .. } => return Err(Error::Binding),
        };
        uses.batches[batch_index].grants[grant_index].claiming = true;
        uses.save(self.state)?;
        let batch = &uses.batches[batch_index];
        if let Err(error) = self
            .approvals
            .consume(id, KIND, &batch.subject(), &batch.digest)
            .await
        {
            if is_immediate_refusal(&error) {
                uses.batches[batch_index].grants[grant_index].claiming = false;
                let _ = uses.save(self.state);
            }
            return Err(Error::from_approval(error));
        }
        let name = batch.name.clone();
        // The use is durably counted before the command starts. From here on the approval is
        // spent, even if the command cannot start or fails.
        let mut result = self.record_claim(uses, batch_index, grant_index).await?;
        if let Some((command, secret)) = delivery {
            self.deliver(uses, &name, id, command, secret, out, &mut result)
                .await?;
        }
        Ok(result)
    }

    /// Check the approved command and read its value. Nothing is claimed yet.
    fn prepare_run(&self, batch: &Batch) -> Result<(Approved, Secret), Error> {
        let policy = Policy::load(self.state)?;
        if binding_digest(&policy, &batch.name, &batch.target).as_ref() != Some(&batch.digest) {
            return Err(Error::PolicyChanged);
        }
        self.prepare_run_for_policy(&policy, &batch.name)
    }

    /// Check the policy command and read its value without claiming any approval.
    pub(crate) fn prepare_run_for_policy(
        &self,
        policy: &Policy<'_>,
        name: &str,
    ) -> Result<(Approved, Secret), Error> {
        let entry = policy.entry(name).ok_or(Error::PolicyChanged)?;
        let (program, args) = entry
            .exec
            .as_deref()
            .and_then(<[String]>::split_first)
            .ok_or(Error::PolicyChanged)?;
        if !exec::runnable(self.state, program) {
            return Err(Error::ExecRefused);
        }
        let secret = policy
            .read_envfile(name, &entry.purpose, Target::Run)
            .map_err(Error::Backend)?;
        let cwd = exec::fresh_run_dir(self.state).ok_or(Error::RunDirectory)?;
        // The restrictions are in place before the approval is used, so a kernel that cannot
        // enforce them leaves it unused.
        let confined = Confined::new(View {
            program: program.into(),
            cwd: cwd.clone(),
        })
        .map_err(|_| {
            exec::clear_run_dir(self.state);
            Error::Confinement
        })?;
        let command = Approved {
            program: program.into(),
            args: args.to_vec(),
            cwd,
            limit: Duration::from_secs(entry.ttl_secs.into()).min(exec::MAX_RUN),
            confined,
        };
        Ok((command, secret))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn deliver(
        &self,
        uses: &mut Uses,
        name: &str,
        id: &str,
        command: Approved,
        secret: Secret,
        out: &Output,
        result: &mut Value,
    ) -> Result<(), Error> {
        let sink = out.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            let mut show = |stream, text| match stream {
                Stream::Stdout => sink.stdout(text),
                Stream::Stderr => sink.stderr(text),
            };
            // The value is cleared when `secret` is dropped at the end of this closure.
            exec::run(command, &secret, &mut show)
        })
        .await;
        exec::clear_run_dir(self.state);
        let outcome = match outcome {
            Ok(Ok(outcome)) => outcome,
            _ => {
                let note = format!("run of {name} could not start (approval {id})");
                let _ = self.record(uses, note).await;
                return Err(Error::StartFailed);
            }
        };
        let note = format!("ran {name} (approval {id}): {}", ending(&outcome));
        // The use is already recorded. A failure to save this note must not hide the outcome.
        let _ = self.record(uses, note).await;
        let fields = json!({
            "exit_code": outcome.exit_code,
            "signal": outcome.signal,
            "timed_out": outcome.timed_out,
            "duration_ms": u64::try_from(outcome.duration.as_millis()).unwrap_or(u64::MAX),
            "output_bytes": outcome.output_bytes,
            "truncated": outcome.truncated,
        });
        if let (Some(result), Value::Object(fields)) = (result.as_object_mut(), fields) {
            result.extend(fields);
        }
        Ok(())
    }

    pub(crate) async fn record_claim(
        &self,
        uses: &mut Uses,
        batch_index: usize,
        grant_index: usize,
    ) -> Result<Value, Error> {
        let batch = &mut uses.batches[batch_index];
        let id = batch.grants[grant_index].id.clone();
        batch.used += 1;
        let note = format!(
            "used {} by {} (approval {id}, use {} of {})",
            batch.name,
            batch.target.label(),
            batch.used,
            batch.total
        );
        let result = json!({
            "id": id, "name": batch.name, "target": batch.target.label(),
            "state": "consumed", "use": batch.used, "total": batch.total,
        });
        uses.remove(batch_index, grant_index);
        self.record(uses, note).await?;
        Ok(result)
    }

    pub async fn reconcile_claims(&self, uses: &mut Uses) -> Result<(), Error> {
        // A restart can occur after the core consumes but before this adapter
        // records the use. The durable intent lets us recover the count once.
        let claiming: Vec<_> = uses
            .batches
            .iter()
            .flat_map(|batch| &batch.grants)
            .filter(|grant| grant.claiming)
            .map(|grant| grant.id.clone())
            .collect();
        for id in claiming {
            let (batch_index, grant_index) = uses.locate(&id)?;
            let batch = &uses.batches[batch_index];
            let approval = match self.show(batch, &batch.grants[grant_index]).await {
                Ok(approval) => approval,
                Err(Error::UnknownGrant | Error::Binding) => {
                    uses.remove(batch_index, grant_index);
                    uses.save(self.state)?;
                    continue;
                }
                Err(error) => return Err(error),
            };
            match approval.state {
                ApprovalState::Consumed => {
                    if matches!(batch.target, Recipient::Rotate { .. }) {
                        let name = batch.name.clone();
                        uses.remove(batch_index, grant_index);
                        self.record(
                            uses,
                            format!("rotation claim resolved: {name} (approval {id})"),
                        )
                        .await?;
                    } else {
                        self.record_claim(uses, batch_index, grant_index).await?;
                    }
                }
                ApprovalState::Approved => {
                    uses.batches[batch_index].grants[grant_index].claiming = false;
                    uses.save(self.state)?;
                }
                _ => {
                    uses.remove(batch_index, grant_index);
                    uses.save(self.state)?;
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn is_immediate_refusal(error: &ApprovalError) -> bool {
    matches!(
        error,
        ApprovalError::InvalidInput(_)
            | ApprovalError::Daemon { .. }
            | ApprovalError::Host(HostError::Refused(_))
    )
}

fn ending(outcome: &Outcome) -> String {
    match (outcome.timed_out, outcome.exit_code, outcome.signal) {
        (true, _, _) => "stopped at the time limit".into(),
        (false, Some(code), _) => format!("exit code {code}"),
        (false, None, Some(signal)) => format!("ended by signal {signal}"),
        (false, None, None) => "ended".into(),
    }
}
