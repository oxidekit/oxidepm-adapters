use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use oxidepm_adapter_guard::config::Config;
use oxidepm_adapter_guard::floors::{GuardLevel, Status};
use oxidepm_adapter_guard::gate::override_mode::{OverrideTime, Overrides};
use oxidepm_adapter_guard::gate::{Env, Gate, JobLog, Ticket, Yields};
use oxidepm_adapter_guard::holds::HoldRule;
use oxidepm_adapter_guard::ledger::lane_states::LaneStates;
use oxidepm_adapter_guard::ledger::Report as LedgerReport;
use oxidepm_adapter_guard::publish::{
    sample_max_age_seconds, PublicGate, PublicOverride, PublicStatus, Publisher,
};
use tokio::sync::{watch, Notify};
use tokio::task;
use tokio::time::{self, MissedTickBehavior};

use crate::admission::Store;
use crate::explain;
use crate::verbs::{GateCommand, GateReply, YieldCommand};

/// The shortest interval between periodic status writes. Gate changes publish immediately.
const PUBLISH_PERIOD: Duration = Duration::from_secs(1);

pub(crate) struct Machine {
    pub status: Status,
    pub sampled_at: Option<Instant>,
}

impl Machine {
    fn is_fresh(&self, interval_seconds: u32) -> bool {
        let max_age = Duration::from_secs(sample_max_age_seconds(interval_seconds));
        self.sampled_at
            .is_some_and(|sampled| sampled.elapsed() <= max_age)
    }
}

pub(crate) struct GateService {
    scheduler: Mutex<Scheduler>,
    store: Store,
    machine: watch::Receiver<Arc<Machine>>,
    ledger: watch::Receiver<LedgerReport>,
    publisher: Mutex<Publisher>,
    job_log: JobLog,
    interval_seconds: u32,
    pub wake: Notify,
}

struct Scheduler {
    gate: Gate,
    yields: Yields,
    overrides: Overrides,
}

impl Scheduler {
    fn expire_override(&mut self, dir: &Path, now: OverrideTime) {
        if self.overrides.expire(now) {
            if let Err(error) = self.overrides.save(dir) {
                eprintln!("guard: could not save expired override state: {error}");
            }
        }
    }

    fn active_yields(&self, now: DateTime<Utc>) -> Yields {
        let mut yields = self.yields.clone();
        yields.expire(&self.gate, now);
        yields
    }

    fn expire(&mut self, dir: &Path, now: DateTime<Utc>) -> Result<bool, String> {
        let mut next = self.yields.clone();
        let ended = next.expire(&self.gate, now);
        self.commit_yields(dir, next, ended)
    }

    fn commit_yields(
        &mut self,
        dir: &Path,
        next: Yields,
        ended: Vec<(String, &'static str)>,
    ) -> Result<bool, String> {
        if next == self.yields {
            return Ok(false);
        }
        // Save an ended yield before a new ticket can make its project busy again.
        next.save(dir).map_err(|error| {
            format!("E_GUARD_GATE_UNAVAILABLE: could not save yield state: {error}")
        })?;
        self.yields = next;
        for (project, reason) in ended {
            eprintln!("guard: yield for {project} ended: {reason}");
        }
        Ok(true)
    }
}

impl GateService {
    pub fn new(
        gate: Gate,
        store: Store,
        machine: watch::Receiver<Arc<Machine>>,
        ledger: watch::Receiver<LedgerReport>,
        interval_seconds: u32,
        job_log_bytes: i64,
    ) -> Self {
        Self {
            scheduler: Mutex::new(Scheduler {
                gate,
                yields: Yields::read(&store.dir),
                overrides: Overrides::read(&store.dir, OverrideTime::now()),
            }),
            publisher: Mutex::new(Publisher::new(&store.dir, interval_seconds, PUBLISH_PERIOD)),
            job_log: JobLog::new(&store.dir, job_log_bytes),
            store,
            machine,
            ledger,
            interval_seconds,
            wake: Notify::new(),
        }
    }

    /// Reload after acquiring the writer lock and end any rules that elapsed offline.
    pub fn reload(&self, config: &Config) -> io::Result<()> {
        let mut live = self.scheduler.lock().unwrap();
        let now = OverrideTime::now();
        *live = Scheduler {
            gate: Gate::load(&self.store.dir, config)?,
            yields: Yields::load(&self.store.dir),
            overrides: Overrides::read(&self.store.dir, now),
        };
        live.expire_override(&self.store.dir, now);
        if let Err(error) = live.expire(&self.store.dir, now.wall) {
            eprintln!("guard: {error}");
        }
        Ok(())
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

    pub async fn invoke_yield(
        self: &Arc<Self>,
        command: YieldCommand,
        permit: Option<Arc<File>>,
    ) -> Result<GateReply, String> {
        let service = self.clone();
        task::spawn_blocking(move || {
            let dry_run = permit.is_none();
            let _permit = permit;
            let mut live = service.scheduler.lock().unwrap();
            let now = Utc::now();
            let mut next = live.yields.clone();
            let ended = next.expire(&live.gate, now);
            let writing = !dry_run && !matches!(command, YieldCommand::List);
            let reply = command.apply(&mut next, now, dry_run)?;
            if writing && live.commit_yields(&service.store.dir, next, ended)? {
                service.wake.notify_one();
            }
            Ok(reply)
        })
        .await
        .map_err(|error| format!("E_GUARD_GATE_UNAVAILABLE: yield command stopped: {error}"))?
    }

    pub async fn edit_overrides<T>(
        self: &Arc<Self>,
        permit: Option<Arc<File>>,
        edit: impl FnOnce(&mut Overrides, OverrideTime) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String>
    where
        T: Send + 'static,
    {
        let service = self.clone();
        task::spawn_blocking(move || {
            let mut live = service.scheduler.lock().unwrap();
            let mut next = live.overrides.clone();
            let reply = edit(&mut next, OverrideTime::now())?;
            if next != live.overrides {
                let _permit = permit.ok_or("E_GUARD_OVERRIDE_STATE: no state writer")?;
                next.save(&service.store.dir).map_err(|error| {
                    format!("E_GUARD_OVERRIDE_STATE: could not save override state: {error}")
                })?;
                live.overrides = next;
                service.wake.notify_one();
            }
            Ok(reply)
        })
        .await
        .map_err(|error| format!("E_GUARD_OVERRIDE_STATE: override command stopped: {error}"))?
    }

    pub async fn explain_ticket(self: &Arc<Self>, id: String) -> Result<String, String> {
        let service = self.clone();
        task::spawn_blocking(move || {
            let live = service.scheduler.lock().unwrap();
            let now = OverrideTime::now();
            let machine = service.machine.borrow();
            let slots = if !machine.is_fresh(service.interval_seconds) {
                None
            } else if machine.status.state == GuardLevel::Freeze {
                live.overrides.active_slots(&machine.status, now)
            } else {
                Some(&machine.status.slots)
            };
            let holds = service.store.active_holds(now.wall);
            explain::ticket(&id, live.gate.snapshot(), slots, &holds)
        })
        .await
        .map_err(|error| format!("E_GUARD_GATE_UNAVAILABLE: could not read ticket: {error}"))?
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
        let live = self.scheduler.lock().unwrap();
        let now = OverrideTime::now();
        let machine = self.machine.borrow().clone();
        let (holds, usage) = self.store.rules_and_usage(now.wall);
        let base = PublicStatus::new(&machine.status, &holds, self.interval_seconds, now.wall)
            .with_usage(usage);
        self.add_public_sections(base, &live, now, &live.active_yields(now.wall))
    }

    fn add_public_sections(
        &self,
        base: PublicStatus,
        live: &Scheduler,
        now: OverrideTime,
        yields: &Yields,
    ) -> PublicStatus {
        let mut public = base
            .with_gate(PublicGate::new(live.gate.snapshot(), now.wall))
            .with_yields(yields.active());
        public.overrides = live.overrides.active(now).map(|active| PublicOverride {
            expires_at: active.expires_at(),
        });
        if !self.ledger.borrow().lanes.is_empty() {
            let states = LaneStates::load(&self.store.dir).unwrap_or_default();
            public = public.with_ledger(&self.ledger.borrow(), &states);
        }
        public
    }

    fn update(
        &self,
        command: Option<GateCommand>,
        dry_run: bool,
    ) -> Result<Option<GateReply>, String> {
        // Serialize state commits and publication so an older snapshot cannot replace a newer one.
        let mut live = self.scheduler.lock().unwrap();
        let machine = self.machine.borrow().clone();
        let fresh = machine.is_fresh(self.interval_seconds);
        if !dry_run && machine.sampled_at.is_none() && command.is_none() {
            return Ok(None);
        }

        let override_time = OverrideTime::now();
        let now = override_time.wall;
        let (yields, expired) = if dry_run {
            (live.active_yields(now), false)
        } else {
            live.expire_override(&self.store.dir, override_time);
            let expired = live.expire(&self.store.dir, now)?;
            (live.yields.clone(), expired)
        };
        let project_caps = yields.project_caps();
        let (holds, usage) = self.store.rules_and_usage(now);
        let hold_reason =
            |ticket: &Ticket| ticket_hold(&holds, ticket).map(|rule| rule.reason.clone());
        let lane_hold_reason =
            |lane: &str| machine.status.paused_lanes.get(lane).map(String::as_str);
        let no_slots = BTreeMap::new();
        let env = Env {
            project_caps: &project_caps,
            slots: if fresh || dry_run {
                &machine.status.slots
            } else {
                &no_slots
            },
            frozen: machine.status.state == GuardLevel::Freeze,
            hold_reason: &hold_reason,
            lane_hold_reason: &lane_hold_reason,
        };
        let env = if fresh {
            live.overrides.gate_env(env, &machine.status, override_time)
        } else {
            env
        };
        let mut next = live.gate.clone();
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

        next.record_yield_finishes(&yields);
        let changed = live.gate != next;
        if changed {
            next.save(&self.store.dir).map_err(|error| {
                format!("E_GUARD_GATE_UNAVAILABLE: could not save gate state: {error}")
            })?;
            live.gate = next;
        }
        let published = if fresh {
            let base = PublicStatus::new(&machine.status, &holds, self.interval_seconds, now)
                .with_usage(usage);
            let public = self.add_public_sections(base, &live, override_time, &yields);
            let mut publisher = self.publisher.lock().unwrap();
            let publish_time = Instant::now();
            if changed || expired {
                publisher.publish_now(public, publish_time)
            } else {
                publisher.publish(public, publish_time).map(drop)
            }
        } else {
            // The wrapper uses the age of the last publication to detect stale samples.
            Ok(())
        };
        let logged = live.gate.flush_history(&self.store.dir, &self.job_log);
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

pub(crate) fn ticket_hold<'a>(holds: &'a [HoldRule], ticket: &Ticket) -> Option<&'a HoldRule> {
    holds.iter().find(|rule| ticket.tags.contains(&rule.tag))
}
