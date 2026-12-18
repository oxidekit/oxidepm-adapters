use std::collections::HashSet;
use std::io;
use std::path::PathBuf;

use oxidepm_adapter_runs_kit::{approval::HostCall, plan::Plan as ApprovalPlan};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::journal::{EntryProgress, History, ProcessMark};
use crate::project::{file_key, regular, sha256, Project};
use crate::recovery::{files_error, Files, Next};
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
    pub continuation: Vec<Continuation>,
}

#[derive(Debug)]
pub(crate) struct Continuation {
    pub progress: EntryProgress,
    pub files: Files,
    pub next: Next,
}

impl Plan {
    pub fn build(
        project: &Project,
        spec: Spec,
        host: &dyn HostCall,
        resume: Option<&History>,
    ) -> io::Result<Self> {
        let original = resume.and_then(|history| history.rollout.as_ref());
        if let Some(original) = original {
            if spec.new_sha256 != original.new_sha256 {
                return Err(invalid("resume requires the original new_sha256"));
            }
            if project.root() != original.root || spec.instances.len() != original.instances.len() {
                return Err(invalid(
                    "resume requires the original project and ordered instances",
                ));
            }
        }
        let operational = snapshots(host)?;
        let detail = host.request(json!({"type": "status"}))?;
        let registrations: Vec<Registration> = apps(detail, "status")?;
        let mut used_targets = HashSet::new();
        let mut used_apps = HashSet::new();
        let mut instances = Vec::with_capacity(spec.instances.len());
        let mut continuation = Vec::new();
        for (index, item) in spec.instances.into_iter().enumerate() {
            let target = project.path(&item.target, false)?;
            let artifact = project.path(&item.artifact, true)?;
            let saved = original.map(|rollout| &rollout.instances[index]);
            if saved.is_some_and(|saved| {
                saved.app != item.app || saved.target != target || saved.artifact != artifact
            }) {
                return Err(invalid("resume requires the original ordered instances"));
            }
            let app = operational
                .iter()
                .find(|app| app.name == item.app)
                .ok_or_else(|| invalid(format!("app {:?} is not registered", item.app)))?;
            let registration = registrations
                .iter()
                .find(|entry| entry.spec.id == app.id)
                .filter(|entry| entry.spec.name == app.name)
                .ok_or_else(|| invalid(format!("app {:?} changed during preflight", item.app)))?;
            if saved.is_some_and(|saved| saved.id != app.id) {
                return Err(invalid(format!(
                    "app {:?} changed registration since the original plan",
                    item.app
                )));
            }
            let entry = project.entry(&target)?;
            let (old_sha256, skipped, must_run) =
                if let (Some(history), Some(saved)) = (resume, saved) {
                    let progress = history.progress[index].clone();
                    let files = Files::read(&entry, &spec.name, progress.phase)
                        .map_err(|error| files_error(saved, &spec.name, error))?;
                    let next = files.next(saved, &progress, &spec.new_sha256, &spec.name)?;
                    let current = if files.target.is_some() {
                        entry.open()?
                    } else {
                        regular(&entry.dir, &entry.sibling(".prev-", &spec.name))?
                    };
                    if !used_targets.insert(file_key(&current)?) {
                        return Err(invalid(SHARED_TARGET));
                    }
                    continuation.push(Continuation {
                        progress,
                        files,
                        next,
                    });
                    (saved.old_sha256.clone(), saved.skipped, next == Next::Start)
                } else {
                    let mut old = entry.open()?;
                    if !used_targets.insert(file_key(&old)?) {
                        return Err(invalid(SHARED_TARGET));
                    }
                    entry.require_missing(&entry.sibling(".prev-", &spec.name), &spec.name)?;
                    entry.require_missing(&entry.sibling(".new-", &spec.name), &spec.name)?;
                    let old_sha256 = sha256(&mut old)?;
                    let skipped = old_sha256 == spec.new_sha256;
                    (old_sha256, skipped, true)
                };
            let gate = if continuation
                .last()
                .is_some_and(|step| step.next == Next::Done)
            {
                saved
                    .expect("completed instances come from the journal")
                    .gate
            } else {
                registration.check(&registrations, app, must_run)?
            };
            if !used_apps.insert(app.id) {
                return Err(invalid(format!(
                    "app {:?} appears more than once",
                    app.name
                )));
            }

            if sha256(&mut project.entry(&artifact)?.open()?)? != spec.new_sha256 {
                return Err(invalid(format!(
                    "artifact SHA-256 does not match new_sha256 for {:?}",
                    artifact
                )));
            }
            instances.push(Instance {
                app: item.app,
                target,
                artifact,
                skipped,
                old_sha256,
                id: app.id,
                gate,
            });
        }
        let verb = if resume.is_some() {
            "RESUME upgrade"
        } else {
            "upgrade"
        };
        let subject = format!(
            "{verb} {} to {} ({} instances)",
            spec.name,
            &spec.new_sha256[..8],
            instances.len()
        );
        let bound: Vec<_> = instances
            .iter()
            .map(|item| {
                json!({
                    "app": item.app,
                    "app_id": item.id,
                    "gate": item.gate,
                    "target": item.target,
                    "old_sha256": item.old_sha256,
                })
            })
            .collect();
        let mut fields = json!({
            "name": spec.name,
            "new_sha256": spec.new_sha256,
            "instances": bound,
            "gate_secs": spec.gate_secs,
            "stable_secs": spec.stable_secs,
        });
        if let Some(history) = resume {
            fields["rollout_id"] = json!(history.rollout_id);
            fields["current"] = json!(continuation.iter().zip(&instances).map(|(step, item)| {
                json!({"files": step.files, "next": step.next, "phase": format!("{:?}", step.progress.phase),
                       "restart": step.progress.restart, "app_id": item.id, "gate": item.gate})
            }).collect::<Vec<_>>());
        }
        let approval = ApprovalPlan::new("runs.upgrade", subject, fields)?;
        Ok(Self {
            name: spec.name,
            new_sha256: spec.new_sha256,
            gate_secs: spec.gate_secs,
            stable_secs: spec.stable_secs,
            instances,
            approval,
            continuation,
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
            "recovery": self.approval.fields["current"],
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
    fn check(
        &self,
        registrations: &[Self],
        app: &Snapshot,
        must_run: bool,
    ) -> io::Result<GateMode> {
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
        if must_run && app.state != "running" {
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
    pub pid: Option<u32>,
    pub health: Health,
}

impl Snapshot {
    pub fn mark(&self) -> ProcessMark {
        ProcessMark {
            pid: self.pid,
            restarts: self.restarts,
        }
    }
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

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::spec::Instance as SpecInstance;

    struct FakeHost {
        id: u32,
        health_check: bool,
    }

    impl HostCall for FakeHost {
        fn request(&self, body: Value) -> io::Result<Value> {
            match body["type"].as_str() {
                Some("status_snapshot") => Ok(json!({
                    "type": "status_snapshot",
                    "apps": [{
                        "id": self.id,
                        "name": "worker",
                        "state": "running",
                        "restarts": 0,
                        "pid": 1234,
                        "health": {
                            "healthy": true,
                            "last_check_at": if self.health_check { json!("2026-12-18T00:00:00Z") } else { Value::Null },
                        }
                    }]
                })),
                Some("status") => Ok(json!({
                    "type": "status",
                    "apps": [{
                        "spec": {
                            "id": self.id,
                            "name": "worker",
                            "protected": false,
                            "instances": 1,
                            "instance_id": null,
                            "adapters": { "runs-upgrade": {} },
                            "health_check": if self.health_check { json!({"interval_secs": 1}) } else { Value::Null },
                        }
                    }]
                })),
                other => Err(io::Error::other(format!("unexpected host call {other:?}"))),
            }
        }
    }

    fn make_spec(new_sha256: String) -> Spec {
        Spec {
            name: "release".into(),
            new_sha256,
            gate_secs: 25,
            stable_secs: 1,
            instances: vec![SpecInstance {
                app: "worker".into(),
                target: "bin/worker".into(),
                artifact: "dist/worker".into(),
            }],
        }
    }

    #[test]
    fn rolling_approval_binds_app_id_and_gate() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("bin")).unwrap();
        fs::create_dir_all(dir.path().join("dist")).unwrap();
        fs::write(dir.path().join("bin/worker"), b"old").unwrap();
        fs::write(dir.path().join("dist/worker"), b"new").unwrap();
        let project = Project::open(dir.path()).unwrap();
        let artifact = project.path("dist/worker", true).unwrap();
        let new_sha = sha256(&mut project.entry(&artifact).unwrap().open().unwrap()).unwrap();

        let base = Plan::build(
            &project,
            make_spec(new_sha.clone()),
            &FakeHost {
                id: 7,
                health_check: true,
            },
            None,
        )
        .unwrap();
        assert_eq!(base.approval.fields["instances"][0]["app_id"], 7);
        assert_eq!(base.approval.fields["instances"][0]["gate"], "health");

        let different_id = Plan::build(
            &project,
            make_spec(new_sha.clone()),
            &FakeHost {
                id: 8,
                health_check: true,
            },
            None,
        )
        .unwrap();
        assert_ne!(base.approval.digest(), different_id.approval.digest());

        let different_gate = Plan::build(
            &project,
            make_spec(new_sha),
            &FakeHost {
                id: 7,
                health_check: false,
            },
            None,
        )
        .unwrap();
        assert_eq!(
            different_gate.approval.fields["instances"][0]["gate"],
            "process-only"
        );
        assert_ne!(base.approval.digest(), different_gate.approval.digest());
    }
}
