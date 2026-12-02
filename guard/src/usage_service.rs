use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, Utc};
use oxidepm_adapter_guard::config::UsageConfig;
use oxidepm_adapter_guard::holds::HoldRule;
use oxidepm_adapter_guard::state::State;
use oxidepm_adapter_guard::usage::{Percent, UsageEvent, UsageStatus, UsageTracker};
use oxidepm_adapter_sdk::Host;
use tokio::sync::mpsc;
use tokio::time;

use crate::admission::Store;

pub(crate) struct UsageService {
    settings: BTreeMap<String, UsageConfig>,
    tracker: Mutex<UsageTracker>,
    notes: mpsc::UnboundedSender<String>,
}

pub(crate) struct UsageChange {
    pub events: Vec<UsageEvent>,
    pub holds: Vec<HoldRule>,
    pub lifted: Vec<HoldRule>,
    pub previous_holds: Vec<HoldRule>,
    pub status: UsageStatus,
}

impl UsageService {
    pub fn new(
        settings: BTreeMap<String, UsageConfig>,
        dir: &Path,
        notes: mpsc::UnboundedSender<String>,
    ) -> Result<Self, String> {
        Ok(Self {
            settings,
            tracker: Mutex::new(read(dir)?),
            notes,
        })
    }

    pub fn reload(&self, dir: &Path) -> Result<(), String> {
        *self.tracker.lock().unwrap() = read(dir)?;
        Ok(())
    }
}

fn read(dir: &Path) -> Result<UsageTracker, String> {
    UsageTracker::read(dir).map_err(|error| format!("usage.json: {error}"))
}

impl Store {
    pub fn usage_status(&self, now: DateTime<Utc>) -> UsageStatus {
        let tracker = self.usage.tracker.lock().unwrap();
        tracker.status(&self.usage.settings, now)
    }

    pub fn rules_and_usage(&self, now: DateTime<Utc>) -> (Vec<HoldRule>, UsageStatus) {
        let tracker = self.usage.tracker.lock().unwrap();
        (
            self.effective_holds(&tracker, now),
            tracker.status(&self.usage.settings, now),
        )
    }

    pub fn active_holds(&self, now: DateTime<Utc>) -> Vec<HoldRule> {
        let tracker = self.usage.tracker.lock().unwrap();
        self.effective_holds(&tracker, now)
    }

    fn effective_holds(&self, tracker: &UsageTracker, now: DateTime<Utc>) -> Vec<HoldRule> {
        let desired = tracker.hold_rules(&self.usage.settings, now);
        // Filter stale rules while their removal is waiting to reach disk.
        self.state
            .lock()
            .unwrap()
            .active_holds(now)
            .filter(|rule| !rule.is_usage_owned() || desired.contains(rule))
            .cloned()
            .collect()
    }

    pub fn refresh_usage(&self) -> Result<bool, String> {
        let mut tracker = self.usage.tracker.lock().unwrap();
        let now = Utc::now();
        let mut next = tracker.clone();
        next.advance(&self.usage.settings, &BTreeMap::new(), now)?;
        let changed = self.save_usage(&mut tracker, next)?;
        let desired = tracker.hold_rules(&self.usage.settings, now);
        let mut state = self.state.lock().unwrap();
        Ok(self.save_usage_holds(&mut state, &desired, now)? || changed)
    }

    pub fn set_usage(
        &self,
        readings: BTreeMap<String, Percent>,
        dry_run: bool,
    ) -> Result<UsageChange, String> {
        let mut tracker = self.usage.tracker.lock().unwrap();
        let now = Utc::now();
        let mut next = tracker.clone();
        let events = next.advance(&self.usage.settings, &readings, now)?;
        let holds = next.hold_rules(&self.usage.settings, now);
        let status = next.status(&self.usage.settings, now);
        let mut state = self.state.lock().unwrap();
        let previous_holds: Vec<_> = state
            .active_holds(now)
            .filter(|rule| rule.is_usage_owned())
            .cloned()
            .collect();
        let lifted = previous_holds
            .iter()
            .filter(|rule| {
                !holds
                    .iter()
                    .any(|hold| hold.owner == rule.owner && hold.tag == rule.tag)
            })
            .cloned()
            .collect();
        if !dry_run {
            // Persist readings first. If the hold write fails, the timer retries from this state.
            self.save_usage(&mut tracker, next)?;
            for note in events.iter().filter_map(UsageEvent::audit_note) {
                if self.usage.notes.send(note).is_err() {
                    eprintln!("guard: could not queue usage audit note");
                }
            }
            self.save_usage_holds(&mut state, &holds, now)
                .map_err(|error| format!("Readings saved. {error}"))?;
        }
        Ok(UsageChange {
            events,
            holds,
            lifted,
            previous_holds,
            status,
        })
    }

    fn save_usage(&self, current: &mut UsageTracker, next: UsageTracker) -> Result<bool, String> {
        if *current == next {
            return Ok(false);
        }
        next.save(&self.dir)
            .map_err(|error| format!("could not save usage.json: {error}"))?;
        *current = next;
        Ok(true)
    }

    fn save_usage_holds(
        &self,
        state: &mut State,
        holds: &[HoldRule],
        now: DateTime<Utc>,
    ) -> Result<bool, String> {
        state
            .sync_usage_holds(&self.dir, holds, now)
            .map_err(|error| format!("could not save usage holds: {error}"))
    }
}

pub(crate) async fn audit_usage(host: Host, mut notes: mpsc::UnboundedReceiver<String>) {
    while let Some(note) = notes.recv().await {
        match time::timeout(Duration::from_secs(2), host.audit_note(note)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("guard: could not send usage audit note: {error}"),
            Err(_) => eprintln!("guard: usage audit note timed out"),
        }
        // Leave room for app hold sync and other traffic during a batch of crossings.
        time::sleep(Duration::from_millis(50)).await;
    }
}
