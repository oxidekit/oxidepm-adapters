use std::collections::BTreeMap;
use std::fs::{File, TryLockError};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use oxidepm_adapter_guard::holds::{AppHold, HoldRule};
use oxidepm_adapter_guard::state::State;
use oxidepm_adapter_sdk::Host;
use oxidepm_time::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{watch, Notify};
use tokio::time::{self, Instant, MissedTickBehavior};

use crate::gate_service::GateService;
use crate::usage_service::UsageService;
use crate::{explain, Guard};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const RATE_LIMIT_DELAY: Duration = Duration::from_secs(12);
const LEASE_LIMIT: SignedDuration = SignedDuration::from_hours(24);
const RENEW_BEFORE: SignedDuration = SignedDuration::from_hours(1);
const OTHER_OWNER: &str = "active hold belongs to another actor";

#[derive(Clone)]
pub struct Store {
    pub dir: PathBuf,
    pub state: Arc<Mutex<State>>,
    pub(crate) usage: Arc<UsageService>,
}

#[derive(Clone, Default, Serialize)]
pub struct HoldStatus {
    pub app_holds: BTreeMap<u32, AppHold>,
    pub hold_issues: BTreeMap<u32, HoldIssue>,
    pub hold_sync_error: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct HoldIssue {
    pub name: String,
    pub message: String,
}

#[derive(Deserialize)]
struct AppStatus {
    id: u32,
    name: String,
    hold_reason: Option<String>,
    hold_until: Option<Timestamp>,
    wait_reason: Option<String>,
}

impl AppStatus {
    fn shows(&self, hold: &AppHold) -> bool {
        self.hold_reason.as_ref() == Some(&hold.reason) && self.hold_until == Some(hold.expires_at)
    }

    fn issue(&self, message: &str) -> HoldIssue {
        HoldIssue {
            name: self.name.clone(),
            message: message.to_owned(),
        }
    }
}

#[derive(Deserialize)]
struct AppDetails {
    state: AppIdentity,
    spec: AppSpec,
}

#[derive(Deserialize)]
struct AppIdentity {
    app_id: u32,
}

#[derive(Deserialize)]
struct AppSpec {
    name: String,
    tags: Vec<String>,
    instance_id: Option<u32>,
    protected: bool,
    #[serde(default)]
    adapters: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct Apps<T> {
    apps: Vec<T>,
}

enum Change {
    Applied,
    Gone,
    NotOurs,
    Refused,
}

pub struct Admission {
    pub host: Host,
    pub store: Store,
    pub tags: Arc<BTreeMap<String, Vec<String>>>,
    pub wake: Arc<Notify>,
    pub status: watch::Sender<HoldStatus>,
}

impl Admission {
    pub async fn acquire_state(&self) -> Result<Option<File>, String> {
        let dir = File::open(&self.store.dir).map_err(|error| error.to_string())?;
        loop {
            match dir.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                Err(TryLockError::Error(error)) => return Err(error.to_string()),
            }
            // Rehearsals have the same initialize grant fields as the service. The daemon
            // denies admission on their channel. A hold request for "all" is always invalid,
            // even on a writable channel, so this check cannot change any app.
            match self
                .request(json!({"type":"clear_hold", "app":{"by":"all"}}))
                .await
            {
                Ok(reply) if reply["code"] == "E_INVALID_SELECTOR" => {
                    *self.store.state.lock().unwrap() =
                        State::read(&self.store.dir).map_err(|error| error.to_string())?;
                    return Ok(Some(dir));
                }
                Ok(reply) if reply["code"] == "E_POLICY_DENIED" => return Ok(None),
                Ok(reply) if reply["code"] == "E_RATE_LIMITED" => {
                    dir.unlock().map_err(|error| error.to_string())?;
                    time::sleep(RATE_LIMIT_DELAY).await;
                }
                Ok(reply) => return Err(format!("unexpected admission check response: {reply}")),
                Err(_) => {
                    dir.unlock().map_err(|error| error.to_string())?;
                    time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
    }

    pub async fn run(self, interval: Duration, gate: Arc<GateService>) {
        let mut timer = time::interval(interval);
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut view = HoldStatus::default();
        let mut retry_at = Instant::now();
        let mut usage_error = None;
        loop {
            tokio::select! {
                _ = timer.tick() => {},
                _ = self.wake.notified() => {},
            }
            let error = match self.store.refresh_usage() {
                Ok(changed) => {
                    if changed {
                        gate.wake.notify_one();
                    }
                    None
                }
                Err(error) => Some(error),
            };
            if error != usage_error {
                if let Some(error) = &error {
                    eprintln!("guard: {error}");
                }
                usage_error = error;
            }
            if Instant::now() < retry_at {
                continue;
            }
            let error = self.sync(&mut view).await.err();
            if error != view.hold_sync_error {
                if let Some(error) = &error {
                    eprintln!("guard: hold sync: {error}");
                }
                view.hold_sync_error = error;
            }
            let delay = match view.hold_sync_error.as_deref() {
                Some("the daemon is rate limiting app hold changes") => RATE_LIMIT_DELAY,
                Some(_) => Duration::from_millis(500),
                None => Duration::from_millis(50),
            };
            retry_at = Instant::now() + delay;
            self.status.send_replace(view.clone());
        }
    }

    async fn sync(&self, view: &mut HoldStatus) -> Result<(), String> {
        let now = Timestamp::now();
        let tracked = {
            let mut state = self.store.state.lock().unwrap();
            state
                .expire_holds(&self.store.dir, now)
                .map_err(|err| err.to_string())?;
            state.app_holds().clone()
        };
        let rules = self.store.active_holds(now);
        if rules.is_empty() && tracked.is_empty() && view.hold_issues.is_empty() {
            view.app_holds.clear();
            return Ok(());
        }

        let details: Vec<AppDetails> = apps(&self.host, "status").await?;
        let snapshot: Vec<AppStatus> = apps(&self.host, "status_snapshot").await?;
        let mut details: BTreeMap<_, _> = details
            .into_iter()
            .filter(|app| app.spec.instance_id.is_none())
            .map(|app| (app.state.app_id, app.spec))
            .collect();
        for (id, hold) in &tracked {
            // A saved app can be absent from the registry until the daemon restores it.
            if hold.expires_at <= now && !snapshot.iter().any(|app| app.id == *id) {
                self.record(*id, None)?;
            }
        }

        view.app_holds.clear();
        let previous_issues = std::mem::take(&mut view.hold_issues);
        let mut work = Vec::new();
        for app in snapshot {
            let previous = tracked.get(&app.id);
            if let Some(previous) = previous.filter(|hold| app.shows(hold)) {
                view.app_holds.insert(app.id, previous.clone());
            }
            let Some(spec) = details.remove(&app.id).filter(|spec| spec.name == app.name) else {
                continue;
            };
            let rule = self.rule_for(&app, &spec, &rules, &mut view.hold_issues);
            if rule.is_some() || previous.is_some() {
                work.push((app, previous, rule));
            } else if let Some(issue) = previous_issues.get(&app.id) {
                if issue.message == OTHER_OWNER && app.hold_reason.is_some() {
                    view.hold_issues
                        .entry(app.id)
                        .or_insert_with(|| issue.clone());
                }
            }
        }

        // Unpark waiting launches before spending the host's write budget on other apps.
        work.sort_by_key(|(_, _, rule)| rule.is_some());
        for (app, previous, rule) in work {
            self.sync_app(&app, previous, rule, view).await?;
        }
        Ok(())
    }

    fn rule_for<'a>(
        &self,
        app: &AppStatus,
        spec: &AppSpec,
        rules: &'a [HoldRule],
        issues: &mut BTreeMap<u32, HoldIssue>,
    ) -> Option<&'a HoldRule> {
        let rule = matching_rule(spec, &self.tags, rules)?;
        let refusal = if spec.protected {
            "app is protected"
        } else if !spec.adapters.contains_key("guard") {
            "app has not opted in to Guard"
        } else {
            return Some(rule);
        };
        issues.insert(app.id, app.issue(refusal));
        None
    }

    async fn sync_app(
        &self,
        app: &AppStatus,
        previous: Option<&AppHold>,
        rule: Option<&HoldRule>,
        view: &mut HoldStatus,
    ) -> Result<(), String> {
        let Some(rule) = rule.filter(|rule| rule.expires_at > Timestamp::now()) else {
            if previous.is_none() {
                return Ok(());
            }
            if app.hold_reason.is_some() {
                let request = json!({"type":"clear_hold", "app":{"by":"id", "value":app.id}});
                if matches!(self.change(app, request, view).await?, Change::Refused) {
                    return Ok(());
                }
            }
            view.app_holds.remove(&app.id);
            return self.record(app.id, None);
        };
        if previous.is_none() && app.hold_reason.is_some() {
            view.hold_issues.insert(app.id, app.issue(OTHER_OWNER));
            return Ok(());
        }
        let now = Timestamp::now();
        if previous.is_some_and(|hold| app.shows(hold) && lease_covers(hold, rule, now)) {
            return Ok(());
        }

        let hold = AppHold {
            name: app.name.clone(),
            tag: rule.tag.clone(),
            reason: rule.reason.clone(),
            expires_at: rule.expires_at.min(now + LEASE_LIMIT),
        };
        if hold.expires_at <= now {
            return Ok(());
        }
        // Remember the ID before the first request so a lost reply or restart can still
        // reconcile a hold the daemon committed. The daemon checks ownership on every change.
        if previous.is_none() {
            self.record(app.id, Some(hold.clone()))?;
        }
        let request = json!({
            "type":"set_hold", "app":{"by":"id", "value":app.id},
            "reason":hold.reason, "expires":hold.expires_at, "gate_crash_restarts":true
        });
        match self.change(app, request, view).await? {
            Change::Applied => {
                self.record(app.id, Some(hold.clone()))?;
                view.app_holds.insert(app.id, hold);
            }
            Change::Refused if previous.is_some() => {}
            Change::Gone | Change::NotOurs | Change::Refused => {
                view.app_holds.remove(&app.id);
                self.record(app.id, None)?;
            }
        }
        Ok(())
    }

    async fn change(
        &self,
        app: &AppStatus,
        request: Value,
        view: &mut HoldStatus,
    ) -> Result<Change, String> {
        let reply = self.request(request).await?;
        match reply["type"].as_str() {
            Some("ok") => Ok(Change::Applied),
            Some("error") if reply["code"] == "E_APP_NOT_FOUND" => Ok(Change::Gone),
            Some("error") if reply["code"] == "E_RATE_LIMITED" => {
                Err("the daemon is rate limiting app hold changes".into())
            }
            Some("error") => {
                let message = reply["message"]
                    .as_str()
                    .unwrap_or("daemon refused the hold change");
                let outcome = if message.contains(OTHER_OWNER) {
                    view.hold_issues.insert(app.id, app.issue(OTHER_OWNER));
                    Change::NotOurs
                } else {
                    view.hold_issues.insert(app.id, app.issue(message));
                    Change::Refused
                };
                Ok(outcome)
            }
            _ => Err(format!("unexpected hold response for app {}", app.name)),
        }
    }

    fn record(&self, id: u32, hold: Option<AppHold>) -> Result<(), String> {
        self.store
            .state
            .lock()
            .unwrap()
            .record_app_hold(&self.store.dir, id, hold)
            .map_err(|error| error.to_string())
    }

    async fn request(&self, request: Value) -> Result<Value, String> {
        request_host(&self.host, request).await
    }
}

async fn apps<T: serde::de::DeserializeOwned>(host: &Host, kind: &str) -> Result<Vec<T>, String> {
    let response = request_host(host, json!({"type":kind})).await?;
    if response["type"] != kind {
        return Err(format!("could not read daemon {kind}"));
    }
    serde_json::from_value::<Apps<T>>(response)
        .map(|response| response.apps)
        .map_err(|error| format!("invalid daemon {kind}: {error}"))
}

async fn request_host(host: &Host, request: Value) -> Result<Value, String> {
    time::timeout(REQUEST_TIMEOUT, host.request(request))
        .await
        .map_err(|_| "daemon request timed out".to_owned())?
        .map_err(|error| error.to_string())
}

fn matching_rule<'a>(
    spec: &AppSpec,
    tags: &BTreeMap<String, Vec<String>>,
    rules: &'a [HoldRule],
) -> Option<&'a HoldRule> {
    let configured = tags.get(&spec.name);
    rules
        .iter()
        .filter(|rule| {
            spec.tags.contains(&rule.tag) || configured.is_some_and(|tags| tags.contains(&rule.tag))
        })
        .max_by_key(|rule| rule.expires_at)
}

impl Guard {
    pub(crate) async fn explain_app(&self, name: &str) -> Result<String, String> {
        let snapshot: Vec<AppStatus> = apps(&self.host, "status_snapshot").await?;
        let app = snapshot
            .iter()
            .find(|app| app.name == name)
            .ok_or_else(|| {
                format!("E_GUARD_APP_NOT_FOUND: no app named {name:?} is visible to Guard")
            })?;
        let details: Vec<AppDetails> = apps(&self.host, "status").await?;
        let detail = details
            .iter()
            .find(|item| item.state.app_id == app.id && item.spec.name == app.name);
        let parent = detail.and_then(|item| {
            let instance = item.spec.instance_id?;
            let parent = item.spec.name.strip_suffix(&format!("-{instance}"))?;
            details
                .iter()
                .find(|item| item.spec.name == parent && item.spec.instance_id.is_none())
        });
        let tracked = self.store.state.lock().unwrap();
        let guard_hold = [Some(app.id), parent.map(|item| item.state.app_id)]
            .into_iter()
            .flatten()
            .filter_map(|id| tracked.app_holds().get(&id))
            .find(|hold| app.shows(hold))
            .cloned();
        drop(tracked);
        let rules = self.store.active_holds(Timestamp::now());
        if let Some(hold) = guard_hold {
            // An applied hold can outlive a lifted rule until the next admission sync.
            let applied = rules
                .iter()
                .filter(|rule| {
                    rule.tag == hold.tag
                        && rule.reason == hold.reason
                        && rule.expires_at >= hold.expires_at
                })
                .max_by_key(|rule| rule.expires_at);
            if let Some(rule) = applied {
                let mut text = format!("App {name} is held.\n{}", explain::rule(rule));
                if hold.expires_at < rule.expires_at {
                    text.push_str(&format!(
                        "Guard renews the daemon hold while the rule is active. The current lease expires {}.\n",
                        explain::timestamp(hold.expires_at)
                    ));
                }
                return Ok(text);
            }
            return Ok(format!(
                "App {name} is held for tag {}.\n{}\nEnds when Guard clears the daemon hold or its lease expires at {}.\n",
                hold.tag, hold.reason, explain::timestamp(hold.expires_at)
            ));
        }
        if let Some(reason) = &app.hold_reason {
            let end = app.hold_until.map_or_else(
                || "Ends when the owning actor clears the hold.".into(),
                |until| {
                    format!(
                        "Ends when the owning actor clears the hold or on expiry at {}.",
                        explain::timestamp(until)
                    )
                },
            );
            return Ok(format!(
                "App {name} is held by another actor.\n{reason}\n{end}\n"
            ));
        }
        if let Some(reason) = &app.wait_reason {
            let end = if reason == "Startup delay" {
                "Launch can continue when the startup delay ends."
            } else {
                "Launch can continue when the dependency is ready."
            };
            return Ok(format!("App {name} is waiting.\n{reason}\n{end}\n"));
        }
        let holds = self.holds.borrow();
        if let Some(issue) = holds
            .hold_issues
            .get(&app.id)
            .filter(|issue| issue.name == app.name)
        {
            return Ok(format!(
                "App {name} has an admission issue.\n{}\n",
                issue.message
            ));
        }
        if let Some(rule) = parent
            .or(detail)
            .filter(|item| !item.spec.protected && item.spec.adapters.contains_key("guard"))
            .and_then(|item| matching_rule(&item.spec, &self.tags, &rules))
        {
            return Ok(format!(
                "App {name} matches a rule awaiting admission sync.\n{}",
                explain::rule(rule)
            ));
        }
        Ok(format!("App {name} has no active launch hold or wait.\n"))
    }
}

fn lease_covers(hold: &AppHold, rule: &HoldRule, now: Timestamp) -> bool {
    hold.tag == rule.tag
        && hold.reason == rule.reason
        && (hold.expires_at == rule.expires_at
            || (hold.expires_at < rule.expires_at && hold.expires_at > now + RENEW_BEFORE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxidepm_adapter_proto::messages::ActorView;

    #[test]
    fn renews_a_lease_that_ends_before_the_rule() {
        let now = Timestamp::now();
        let mut rule = HoldRule {
            tag: "build".into(),
            reason: "Maintenance".into(),
            owner: ActorView {
                class: "human".into(),
                label: "cli".into(),
            },
            expires_at: now + SignedDuration::from_hours(2 * 24),
        };
        let hold = AppHold {
            name: "worker".into(),
            tag: rule.tag.clone(),
            reason: rule.reason.clone(),
            expires_at: now + LEASE_LIMIT,
        };
        assert!(lease_covers(&hold, &rule, now));
        assert!(!lease_covers(&hold, &rule, hold.expires_at - RENEW_BEFORE));
        rule.expires_at = hold.expires_at;
        assert!(lease_covers(&hold, &rule, hold.expires_at - RENEW_BEFORE));
        rule.expires_at -= RENEW_BEFORE;
        assert!(!lease_covers(&hold, &rule, now));
    }
}
