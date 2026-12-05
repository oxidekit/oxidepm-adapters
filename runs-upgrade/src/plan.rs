use std::collections::HashSet;
use std::io;
use std::path::PathBuf;

use oxidepm_adapter_runs_kit::{approval::HostCall, plan::Plan as ApprovalPlan};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::project::{file_key, sha256, Project};
use crate::spec::{invalid, Spec};
use crate::NAME;

const SHARED_TARGET: &str = "instances that share one file cannot be upgraded one at a time";

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Instance {
    pub app: String,
    pub target: PathBuf,
    pub artifact: PathBuf,
    pub old_sha256: String,
    pub skipped: bool,
    pub(crate) gate: GateMode,
    pub(crate) id: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum GateMode {
    Health,
    ProcessOnly,
}

impl GateMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Health => "health",
            Self::ProcessOnly => "process-only",
        }
    }
}

#[derive(Debug)]
pub(crate) struct Plan {
    pub name: String,
    pub new_sha256: String,
    pub gate_secs: u64,
    pub stable_secs: u64,
    pub instances: Vec<Instance>,
    pub approval: ApprovalPlan,
}

impl Plan {
    pub fn build(project: &Project, spec: Spec, host: &dyn HostCall) -> io::Result<Self> {
        let operational = snapshots(host)?;
        let detail = host.request(json!({"type": "status"}))?;
        let registrations: Vec<Registration> = apps(detail, "status")?;
        let mut used_targets = HashSet::new();
        let mut used_apps = HashSet::new();
        let mut instances = Vec::with_capacity(spec.instances.len());
        for item in spec.instances {
            let app = operational
                .iter()
                .find(|app| app.name == item.app)
                .ok_or_else(|| invalid(format!("app {:?} is not registered", item.app)))?;
            let registration = registrations
                .iter()
                .find(|entry| entry.spec.id == app.id)
                .filter(|entry| entry.spec.name == app.name)
                .ok_or_else(|| invalid(format!("app {:?} changed during preflight", item.app)))?;
            let gate = registration.check(&registrations, app)?;

            let target = project.path(&item.target, false)?;
            let artifact = project.path(&item.artifact, true)?;
            let entry = project.entry(&target)?;
            let mut old = entry.open()?;
            if !used_targets.insert(file_key(&old)?) {
                return Err(invalid(SHARED_TARGET));
            }
            if !used_apps.insert(app.id) {
                return Err(invalid(format!(
                    "app {:?} appears more than once",
                    app.name
                )));
            }
            entry.require_missing(&entry.sibling(".prev-", &spec.name), &spec.name)?;
            entry.require_missing(&entry.sibling(".new-", &spec.name), &spec.name)?;

            if sha256(&mut project.entry(&artifact)?.open()?)? != spec.new_sha256 {
                return Err(invalid(format!(
                    "artifact SHA-256 does not match new_sha256 for {:?}",
                    artifact
                )));
            }
            let old_sha256 = sha256(&mut old)?;
            instances.push(Instance {
                app: item.app,
                target,
                artifact,
                skipped: old_sha256 == spec.new_sha256,
                old_sha256,
                id: app.id,
                gate,
            });
        }
        let subject = format!(
            "upgrade {} to {} ({} instances)",
            spec.name,
            &spec.new_sha256[..8],
            instances.len()
        );
        let bound: Vec<_> = instances
            .iter()
            .map(|item| {
                json!({
                    "app": item.app, "target": item.target, "old_sha256": item.old_sha256,
                })
            })
            .collect();
        let approval = ApprovalPlan::new(
            "runs.upgrade",
            subject,
            json!({
                "name": spec.name,
                "new_sha256": spec.new_sha256,
                "instances": bound,
                "gate_secs": spec.gate_secs,
                "stable_secs": spec.stable_secs,
            }),
        )?;
        Ok(Self {
            name: spec.name,
            new_sha256: spec.new_sha256,
            gate_secs: spec.gate_secs,
            stable_secs: spec.stable_secs,
            instances,
            approval,
        })
    }

    pub fn preview(&self) -> Value {
        json!({
            "dry_run": true,
            "name": self.name,
            "new_sha256": self.new_sha256,
            "gate_secs": self.gate_secs,
            "stable_secs": self.stable_secs,
            "max_failures": 1,
            "instances": self.instances,
            "plan_digest": self.approval.digest(),
        })
    }
}

#[derive(Deserialize)]
struct Registration {
    spec: AppSpec,
}

#[derive(Deserialize)]
struct AppSpec {
    id: u32,
    name: String,
    protected: bool,
    instances: u32,
    instance_id: Option<u32>,
    adapters: serde_json::Map<String, Value>,
    health_check: Option<Value>,
}

impl Registration {
    fn check(&self, registrations: &[Self], app: &Snapshot) -> io::Result<GateMode> {
        let spec = &self.spec;
        let parent = spec.instance_id.and_then(|id| {
            let parent = spec.name.strip_suffix(&format!("-{id}"))?;
            registrations
                .iter()
                .map(|entry| &entry.spec)
                .find(|spec| spec.name == parent && spec.instances > 1)
        });
        if spec.protected || parent.is_some_and(|parent| parent.protected) {
            return Err(invalid(format!("app {:?} is protected", spec.name)));
        }
        if spec.instances > 1 {
            return Err(invalid(format!(
                "app {:?} is a cluster; name an individual instance",
                spec.name
            )));
        }
        if !spec.adapters.contains_key(NAME)
            && !parent.is_some_and(|p| p.adapters.contains_key(NAME))
        {
            return Err(invalid(format!(
                "app {:?} has not opted in to {NAME}",
                spec.name
            )));
        }
        if app.state != "running" {
            return Err(invalid(format!("app {:?} is {}", spec.name, app.state)));
        }
        Ok(
            if spec.health_check.is_some() || app.health.last_check_at.is_some() {
                GateMode::Health
            } else {
                GateMode::ProcessOnly
            },
        )
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct Snapshot {
    pub id: u32,
    pub name: String,
    pub state: String,
    pub restarts: u32,
    pub health: Health,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Health {
    pub healthy: bool,
    pub last_check_at: Option<String>,
}

pub(crate) fn snapshots(host: &dyn HostCall) -> io::Result<Vec<Snapshot>> {
    apps(host.request(snapshot_request())?, "status_snapshot")
}

pub(crate) fn snapshot_request() -> Value {
    json!({"type": "status_snapshot"})
}

fn apps<T: serde::de::DeserializeOwned>(mut response: Value, kind: &str) -> io::Result<Vec<T>> {
    if response["type"] != kind {
        return Err(reply_error(&response));
    }
    serde_json::from_value(response["apps"].take()).map_err(io::Error::other)
}

pub(crate) fn reply_error(response: &Value) -> io::Error {
    match (response["code"].as_str(), response["message"].as_str()) {
        (Some(code), Some(message)) => io::Error::other(format!("{code}: {message}")),
        _ => io::Error::other("unexpected daemon response"),
    }
}
