use std::collections::BTreeMap;
use std::fs::File;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use oxidepm_adapter_guard::floors::{GuardLevel, Status};
use oxidepm_adapter_guard::gate::{Env, Gate, JobLog, ProjectCaps, Ticket};
use oxidepm_adapter_guard::publish::{PublicGate, PublicStatus, Publisher};
use tokio::sync::{watch, Notify};
use tokio::task;
use tokio::time::{self, MissedTickBehavior};

use crate::admission::Store;
use crate::verbs::{GateCommand, GateReply};

/// The shortest interval between periodic status writes. Gate changes publish immediately.
const PUBLISH_PERIOD: Duration = Duration::from_secs(1);

pub(crate) struct Machine {
    pub status: Status,
    pub sampled_at: Option<Instant>,
}

pub(crate) struct GateService {
    pub gate: Arc<Mutex<Gate>>,
    store: Store,
    machine: watch::Receiver<Arc<Machine>>,
    publisher: Mutex<Publisher>,
    job_log: JobLog,
    interval_seconds: u32,
    pub wake: Notify,
}

impl GateService {
    pub fn new(
        gate: Gate,
        store: Store,
        machine: watch::Receiver<Arc<Machine>>,
        interval_seconds: u32,
        job_log_bytes: i64,
    ) -> Self {
        Self {
            gate: Arc::new(Mutex::new(gate)),
            publisher: Mutex::new(Publisher::new(&store.dir, interval_seconds, PUBLISH_PERIOD)),
            job_log: JobLog::new(&store.dir, job_log_bytes),
            store,
            machine,
            interval_seconds,
            wake: Notify::new(),
        }
    }

    pub async fn run(
        self: Arc<Self>,
        mut writer: watch::Receiver<Option<Arc<File>>>,
        period: Duration,
    ) {
        let permit = match writer.wait_for(Option::is_some).await {
            Ok(lock) => lock.clone().expect("writer lock"),
            Err(_) => return,
        };
        let mut machine = self.machine.clone();
        let mut timer = time::interval(period);
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut last_error = None;
        loop {
            tokio::select! {
                _ = timer.tick() => {}
                _ = self.wake.notified() => {}
                result = machine.changed() => {
                    if result.is_err() {
                        return;
                    }
                }
            }
            let service = self.clone();
            let permit = permit.clone();
            let result = task::spawn_blocking(move || {
                let _permit = permit;
                service.update(None, false)
            })
            .await;
            match result {
                Ok(Ok(_)) => last_error = None,
                Ok(Err(error)) => {
                    if last_error.as_ref() != Some(&error) {
                        eprintln!("guard: {error}");
                        last_error = Some(error);
                    }
                }
                Err(error) => {
                    eprintln!("guard: gate timer stopped: {error}");
                    return;
                }
            }
        }
    }

    pub async fn invoke(
        self: &Arc<Self>,
        command: GateCommand,
        permit: Option<Arc<File>>,
    ) -> Result<GateReply, String> {
        let service = self.clone();
        task::spawn_blocking(move || {
            let dry_run = permit.is_none();
            let _permit = permit;
            service.update(Some(command), dry_run)
        })
        .await
        .map_err(|error| format!("E_GUARD_GATE_UNAVAILABLE: gate command stopped: {error}"))?
        .map(|reply| reply.expect("gate command reply"))
    }

    pub async fn public(self: &Arc<Self>) -> Result<PublicStatus, String> {
        let service = self.clone();
        task::spawn_blocking(move || service.snapshot())
            .await
            .map_err(|error| {
                format!("E_GUARD_GATE_UNAVAILABLE: could not read gate status: {error}")
            })
    }

    fn snapshot(&self) -> PublicStatus {
        let gate = self.gate.lock().unwrap();
        let now = Utc::now();
        let machine = self.machine.borrow();
        let state = self.store.state.lock().unwrap();
        let holds = state.active_holds(now).cloned().collect::<Vec<_>>();
        PublicStatus::new(&machine.status, &holds, self.interval_seconds, now)
            .with_gate(PublicGate::new(gate.snapshot(), now))
    }

    fn update(
        &self,
        command: Option<GateCommand>,
        dry_run: bool,
    ) -> Result<Option<GateReply>, String> {
        // Serialize state commits and publication so an older snapshot cannot replace a newer one.
        let mut live = self.gate.lock().unwrap();
        let machine = self.machine.borrow().clone();
        let fresh = machine.sampled_at.is_some_and(|sampled| {
            sampled.elapsed() <= Duration::from_secs(3 * u64::from(self.interval_seconds))
        });
        if !dry_run && machine.sampled_at.is_none() && command.is_none() {
            return Ok(None);
        }

        let now = Utc::now();
        let holds: Vec<_> = self
            .store
            .state
            .lock()
            .unwrap()
            .active_holds(now)
            .cloned()
            .collect();
        let hold_reason = |ticket: &Ticket| {
            holds
                .iter()
                .find(|rule| ticket.tags.contains(&rule.tag))
                .map(|rule| rule.reason.clone())
        };
        let no_slots = BTreeMap::new();
        let env = Env {
            project_caps: &ProjectCaps::default(),
            slots: if fresh || dry_run {
                &machine.status.slots
            } else {
                &no_slots
            },
            frozen: machine.status.state == GuardLevel::Freeze,
            hold_reason: &hold_reason,
        };
        let mut next = live.clone();
        let advance_first = command
            .as_ref()
            .is_none_or(|command| matches!(command, GateCommand::Acquire(_) | GateCommand::Queue));
        if advance_first {
            next.tick(now, &env);
        }
        let reply = command.map(|command| {
            if !fresh && !dry_run && matches!(&command, GateCommand::Acquire(_)) {
                Err("E_GUARD_GATE_UNAVAILABLE: no current machine sample".into())
            } else {
                command.apply(&mut next, now, &env, dry_run)
            }
        });
        if !advance_first {
            next.tick(now, &env);
        }
        if dry_run {
            return reply.transpose();
        }

        let changed = *live != next;
        if changed {
            next.save(&self.store.dir).map_err(|error| {
                format!("E_GUARD_GATE_UNAVAILABLE: could not save gate state: {error}")
            })?;
            *live = next;
        }
        let published = if fresh {
            let public = PublicStatus::new(&machine.status, &holds, self.interval_seconds, now)
                .with_gate(PublicGate::new(live.snapshot(), now));
            let mut publisher = self.publisher.lock().unwrap();
            let publish_time = Instant::now();
            if changed {
                publisher.publish_now(public, publish_time)
            } else {
                publisher.publish(public, publish_time).map(drop)
            }
        } else {
            // The wrapper uses the age of the last publication to detect stale samples.
            Ok(())
        };
        let logged = live.flush_history(&self.store.dir, &self.job_log);
        let maintenance = published.and(logged);
        if let Err(error) = maintenance {
            let message = format!("could not publish gate status or save job history: {error}");
            if reply.is_none() {
                return Err(message);
            }
            // A committed ticket stays valid even if its status or history cannot be written yet.
            eprintln!("guard: {message}");
        }
        reply.transpose()
    }
}
