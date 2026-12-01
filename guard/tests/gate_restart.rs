use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use chrono::{DateTime, Utc};
use oxidepm_adapter_guard::config::Config;
use oxidepm_adapter_guard::gate::{
    Change, Env, Gate, JobLog, Outcome, ProjectCaps, Request, Ticket,
};
use serde_json::{json, Value};

fn now(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_900_000_000 + seconds, 0).unwrap()
}

fn config() -> Config {
    Config::parse("[slot_rules.build]\nmin_slots = 0\nmax_slots = 1").unwrap()
}

fn request(project: &str) -> Request {
    Request {
        project: project.to_owned(),
        class: "build".to_owned(),
        weight: 1,
        tags: vec!["agent:build".to_owned()],
        lane: Some("build-lane".to_owned()),
        label: "compile".to_owned(),
        log_path: Some("/unavailable/job.log".to_owned()),
        lease_seconds: None,
        retry: None,
        mutex: None,
    }
}

fn finished(change: Change) -> Ticket {
    let Change::Finished(ticket) = change else {
        panic!("expected a finished ticket");
    };
    ticket
}

#[test]
fn restart_keeps_grant_order_and_leases() {
    let dir = tempfile::tempdir().unwrap();
    let config = config();
    let mut gate = Gate::load(dir.path(), &config).unwrap();
    let slots = BTreeMap::from([("build".to_owned(), 1)]);
    let env = Env {
        project_caps: &ProjectCaps::default(),
        slots: &slots,
        frozen: false,
        hold_reason: &|_| None,
        lane_hold_reason: &|_| None,
    };
    let active = gate
        .submit(
            Request {
                lease_seconds: Some(20),
                ..request("a")
            },
            now(0),
            &env,
        )
        .unwrap()
        .id;
    gate.tick(now(5), &env);
    let second = gate
        .submit(
            Request {
                lease_seconds: Some(2),
                ..request("b")
            },
            now(7),
            &env,
        )
        .unwrap()
        .id;
    let third = gate.submit(request("c"), now(7), &env).unwrap().id;
    gate.renew(&active, 30, now(10)).unwrap();
    let cancelled = gate.submit(request("d"), now(12), &env).unwrap().id;
    gate.cancel(&cancelled, now(13)).unwrap();
    gate.save(dir.path()).unwrap();
    let path = dir.path().join("gate.json");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let persisted: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(persisted["schema_version"], 1);
    assert_eq!(persisted["next_seq"], 5);
    assert_eq!(persisted["tickets"].as_array().unwrap().len(), 3);

    let mut reopened = Gate::load(dir.path(), &config).unwrap();
    assert_eq!(reopened.snapshot().running[0].id, active);
    assert_eq!(
        reopened.snapshot().running[0].lease_expires_at,
        Some(now(40))
    );
    assert!(reopened.tick(now(39), &env).is_empty());
    let changes = reopened.tick(now(40), &env);
    assert_eq!(changes, gate.tick(now(40), &env));
    assert!(
        matches!(changes.as_slice(), [Change::Finished(expired), Change::Granted(granted)]
        if expired.id == active && expired.outcome == Some(Outcome::LeaseExpired)
        && granted.id == second && granted.lease_expires_at == Some(now(42)))
    );
    assert!(matches!(reopened.tick(now(42), &env).as_slice(),
        [Change::Finished(expired), Change::Granted(granted)] if expired.id == second && granted.id == third));
    let next = reopened.submit(request("d"), now(42), &env).unwrap().id;
    assert!(next.starts_with("t00000000000000000005-"));
}

#[test]
fn damaged_gate_json_starts_empty() {
    let dir = tempfile::tempdir().unwrap();
    let config = config();
    let path = dir.path().join("gate.json");
    let backup = dir.path().join("gate.json.bad");
    let slots = BTreeMap::from([("build".to_owned(), 1)]);
    let env = Env {
        project_caps: &ProjectCaps::default(),
        slots: &slots,
        frozen: false,
        hold_reason: &|_| None,
        lane_hold_reason: &|_| None,
    };

    let state_json = dir.path().join("state.json");
    fs::write(&state_json, "existing state").unwrap();
    for bytes in [
        br#"{"schema_version":"#.as_slice(),
        br#"{"schema_version":2,"next_seq":1,"tickets":[]}"#,
        br#"{"schema_version":1,"next_seq":0,"tickets":[]}"#,
    ] {
        oxidepm_core::fsutil::write_atomic(&path, bytes, true).unwrap();
        let mut gate = Gate::load(dir.path(), &config).unwrap();
        assert!(gate.snapshot().running.is_empty());
        assert!(gate.snapshot().queued.is_empty());
        assert!(!path.exists());
        assert_eq!(fs::read(&backup).unwrap(), bytes);
        let first = gate.submit(request("a"), now(0), &env).unwrap();
        assert!(first.id.starts_with("t00000000000000000001-"));
        gate.save(dir.path()).unwrap();
    }
    assert_eq!(fs::read_to_string(state_json).unwrap(), "existing state");
}

#[test]
fn rejects_inconsistent_active_tickets_on_load() {
    let dir = tempfile::tempdir().unwrap();
    let config = config();
    let slots = BTreeMap::from([("build".to_owned(), 1)]);
    let env = Env {
        project_caps: &ProjectCaps::default(),
        slots: &slots,
        frozen: false,
        hold_reason: &|_| None,
        lane_hold_reason: &|_| None,
    };
    let mut gate = Gate::new(&config);
    gate.submit(request("a"), now(0), &env).unwrap();
    gate.tick(now(0), &env);
    gate.save(dir.path()).unwrap();
    let path = dir.path().join("gate.json");
    let state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();

    let mut no_expiry = state.clone();
    no_expiry["tickets"][0]["lease_expires_at"] = Value::Null;
    let mut duplicated = state.clone();
    let tickets = duplicated["tickets"].as_array_mut().unwrap();
    tickets.push(tickets[0].clone());
    let mut completed = state;
    completed["tickets"][0]["state"] = json!("done");
    for damaged in [no_expiry, duplicated, completed] {
        oxidepm_core::fsutil::write_atomic(&path, &serde_json::to_vec(&damaged).unwrap(), true)
            .unwrap();
        let loaded = Gate::load(dir.path(), &config).unwrap();
        assert!(loaded.snapshot().running.is_empty());
        assert!(loaded.snapshot().queued.is_empty());
        assert!(!path.exists());
    }
}

#[test]
fn reading_and_writing_gate_state_uses_only_the_committed_file() {
    let dir = tempfile::tempdir().unwrap();
    let config = config();
    let mut gate = Gate::new(&config);
    gate.save(dir.path()).unwrap();
    let pending = dir.path().join(".gate.json.1234.0.tmp");
    fs::write(&pending, b"{\"schema_version\":").unwrap();
    let slots = BTreeMap::new();
    let env = Env {
        project_caps: &ProjectCaps::default(),
        slots: &slots,
        frozen: false,
        hold_reason: &|_| None,
        lane_hold_reason: &|_| None,
    };
    gate.submit(request("a"), now(0), &env).unwrap();
    assert!(Gate::load(dir.path(), &config)
        .unwrap()
        .snapshot()
        .queued
        .is_empty());
    gate.save(dir.path()).unwrap();
    assert_eq!(
        Gate::load(dir.path(), &config)
            .unwrap()
            .snapshot()
            .queued
            .len(),
        1
    );
    assert!(pending.exists());
}

#[test]
fn a_reduced_ceiling_preserves_live_leases_and_skips_oversized_waiters() {
    let dir = tempfile::tempdir().unwrap();
    let old_config = Config::parse(
        "[gate]\nstarvation_seconds = 1\n[slot_rules.build]\nmin_slots = 0\nmax_slots = 2",
    )
    .unwrap();
    let mut gate = Gate::new(&old_config);
    let slots = BTreeMap::from([("build".to_owned(), 2)]);
    let env = Env {
        project_caps: &ProjectCaps::default(),
        slots: &slots,
        frozen: false,
        hold_reason: &|_| None,
        lane_hold_reason: &|_| None,
    };
    let large = |project| Request {
        weight: 2,
        ..request(project)
    };
    let running = gate.submit(large("a"), now(0), &env).unwrap().id;
    gate.tick(now(0), &env);
    gate.submit(large("b"), now(1), &env).unwrap();
    let ready = gate.submit(request("c"), now(2), &env).unwrap().id;
    gate.save(dir.path()).unwrap();

    let mut gate = Gate::load(dir.path(), &config()).unwrap();
    let slots = BTreeMap::from([("build".to_owned(), 1)]);
    let env = Env {
        project_caps: &ProjectCaps::default(),
        slots: &slots,
        ..env
    };
    assert!(matches!(
        gate.tick(now(910), &env).as_slice(),
        [Change::QueueReasonChanged { .. }]
    ));
    assert_eq!(gate.snapshot().running[0].id, running);
    assert_eq!(
        gate.snapshot().queued[0].reason.as_deref(),
        Some("weight_above_pool_ceiling")
    );
    gate.release(&running, None, now(911)).unwrap();
    assert!(
        matches!(gate.tick(now(911), &env).as_slice(), [Change::Granted(ticket)] if ticket.id == ready)
    );
}

fn read_log(path: &Path) -> Vec<Value> {
    let text = fs::read_to_string(path).unwrap();
    assert!(text.ends_with('\n'));
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn job_log_lines_and_rotation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jobs.jsonl");
    let rotated = dir.path().join("jobs.jsonl.1");
    let mut gate = Gate::new(&config());
    let slots = BTreeMap::from([("build".to_owned(), 1)]);
    let env = Env {
        project_caps: &ProjectCaps::default(),
        slots: &slots,
        frozen: false,
        hold_reason: &|_| None,
        lane_hold_reason: &|_| None,
    };
    let done = gate.submit(request("a"), now(0), &env).unwrap().id;
    let failed = gate.submit(request("b"), now(1), &env).unwrap().id;
    let cancelled = gate.submit(request("c"), now(2), &env).unwrap().id;
    let expired = gate
        .submit(
            Request {
                lease_seconds: Some(1),
                ..request("d")
            },
            now(3),
            &env,
        )
        .unwrap()
        .id;
    gate.tick(now(4), &env);
    let done_ticket = finished(gate.release(&done, Some(0), now(7)).unwrap());
    gate.tick(now(8), &env);
    let failed_ticket = finished(gate.release(&failed, Some(9), now(9)).unwrap());
    let cancelled_ticket = finished(gate.cancel(&cancelled, now(10)).unwrap());
    gate.tick(now(10), &env);
    let expired_ticket = finished(gate.tick(now(11), &env).pop().unwrap());

    let log = JobLog::new(dir.path(), config().gate.job_log_bytes);
    for ticket in [
        &done_ticket,
        &failed_ticket,
        &cancelled_ticket,
        &expired_ticket,
    ] {
        log.append(ticket).unwrap();
    }
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!rotated.exists());
    let lines = read_log(&path);
    assert_eq!(
        lines,
        [
            json!({
                "id": done, "project": "a", "class": "build", "label": "compile", "weight": 1,
                "tags": ["agent:build"], "queued_at": now(0), "granted_at": now(4),
                "finished_at": now(7), "queue_wait_ms": 4000, "wall_ms": 3000,
                "exit_code": 0, "outcome": "done", "log_path": "/unavailable/job.log"
            }),
            json!({
                "id": failed, "project": "b", "class": "build", "label": "compile", "weight": 1,
                "tags": ["agent:build"], "queued_at": now(1), "granted_at": now(8),
                "finished_at": now(9), "queue_wait_ms": 7000, "wall_ms": 1000,
                "exit_code": 9, "outcome": "failed", "log_path": "/unavailable/job.log"
            }),
            json!({
                "id": cancelled, "project": "c", "class": "build", "label": "compile", "weight": 1,
                "tags": ["agent:build"], "queued_at": now(2), "granted_at": null,
                "finished_at": now(10), "queue_wait_ms": 8000, "wall_ms": 0,
                "exit_code": null, "outcome": "cancelled", "log_path": "/unavailable/job.log"
            }),
            json!({
                "id": expired, "project": "d", "class": "build", "label": "compile", "weight": 1,
                "tags": ["agent:build"], "queued_at": now(3), "granted_at": now(10),
                "finished_at": now(11), "queue_wait_ms": 7000, "wall_ms": 1000,
                "exit_code": null, "outcome": "lease_expired", "log_path": "/unavailable/job.log"
            })
        ]
    );

    let log = JobLog::new(dir.path(), 1);
    // An individual record can exceed the limit and stays on one line.
    log.append(&done_ticket).unwrap();
    assert_eq!(read_log(&rotated), lines);
    assert_eq!(read_log(&path), lines[..1]);
    log.append(&expired_ticket).unwrap();
    assert_eq!(read_log(&rotated), lines[..1]);
    assert_eq!(read_log(&path), lines[3..]);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn replays_a_finish_across_partial_and_complete_log_writes() {
    let dir = tempfile::tempdir().unwrap();
    let config = config();
    let log = JobLog::new(dir.path(), config.gate.job_log_bytes);
    let log_path = dir.path().join("jobs.jsonl");
    let state_path = dir.path().join("gate.json");
    let mut gate = Gate::new(&config);
    let slots = BTreeMap::from([("build".to_owned(), 1)]);
    let env = Env {
        project_caps: &ProjectCaps::default(),
        slots: &slots,
        frozen: false,
        hold_reason: &|_| None,
        lane_hold_reason: &|_| None,
    };
    let id = gate.submit(request("a"), now(0), &env).unwrap().id;
    gate.tick(now(1), &env);
    let ticket = finished(gate.release(&id, Some(9), now(2)).unwrap());
    gate.save(dir.path()).unwrap();
    let unacknowledged = fs::read(&state_path).unwrap();

    // The process can stop during the append or after the append but before saving.
    log.append(&ticket).unwrap();
    let complete = fs::read(&log_path).unwrap();
    fs::write(&log_path, &complete[..complete.len() / 2]).unwrap();
    let mut reopened = Gate::load(dir.path(), &config).unwrap();
    reopened.flush_history(dir.path(), &log).unwrap();
    assert_eq!(fs::read(&log_path).unwrap(), complete);
    assert!(reopened.snapshot().running.is_empty());

    fs::write(&state_path, unacknowledged).unwrap();
    let mut reopened = Gate::load(dir.path(), &config).unwrap();
    reopened.flush_history(dir.path(), &log).unwrap();
    assert_eq!(fs::read(&log_path).unwrap(), complete);
    assert!(
        serde_json::from_slice::<Value>(&fs::read(&state_path).unwrap()).unwrap()
            ["pending_history"]
            .is_null()
    );
}
