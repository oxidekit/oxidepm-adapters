use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use oxidepm_time::{SignedDuration, Timestamp};
use oxidepm_adapter_guard::config::Config;
use oxidepm_adapter_guard::floors::{Evaluator, Snapshot};
use oxidepm_adapter_guard::publish::{
    read, PoolSlots, PublicStatus, Publisher, Reading, FILE_NAME, GATE_FILE_NAME,
};
use oxidepm_adapter_guard::sample::{MetricValue, Reading as Value_, SWAP_METRIC};
use oxidepm_adapter_guard::{Clock, Sample, Sampler};
use oxidepm_core::{AppSpec, Runtime};
use oxidepm_runtime_testkit::{wait_for, Adapter, Env};
use serde_json::{json, Value};

const POOLS: &str = r#"
    [slot_rules.build]
    min_slots = 1
    max_slots = 4

    [slot_rules.agents]
    min_slots = 2
    max_slots = 2
"#;

/// A long sample interval keeps the numbers still once the first sample is in.
fn guard_env(extra_config: &str) -> Env {
    let mut env = Env::bare(&[]);
    fs::write(
        env.adapter_state_dir("guard").join("config.toml"),
        format!("hold_sync_interval_ms = 50\nsample_interval_seconds = 120\n{extra_config}"),
    )
    .unwrap();
    env.install(&Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-guard"),
    ));
    env
}

fn status_path(env: &Env) -> PathBuf {
    env.adapter_state_dir("guard").join(FILE_NAME)
}

fn wait_for_file(env: &Env) -> PublicStatus {
    let path = status_path(env);
    assert!(wait_for(20, || path.exists()), "no {FILE_NAME} appeared");
    match read(&path, Timestamp::now()) {
        Reading::Fresh(status) => status,
        other => panic!("{other:?}"),
    }
}

fn cli_json(env: &Env, args: &[&str]) -> Value {
    let mut command = vec!["--json"];
    command.extend_from_slice(args);
    let output = env.cli(&command);
    assert_eq!(output.code, 0, "{}", output.all());
    let envelope: Value = serde_json::from_str(&output.stdout).unwrap();
    envelope["result"].clone()
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn the_status_file_appears_after_the_first_sample_with_private_permissions() {
    let env = guard_env(POOLS);
    let status = wait_for_file(&env);
    let path = status_path(&env);
    // The directory the daemon creates is private, and so is the file Guard writes.
    assert_eq!(mode(path.parent().unwrap()), 0o700);
    assert_eq!(mode(&path), 0o600);
    assert_eq!(status.schema_version, 1);
    assert_eq!(status.interval_seconds, 120);
    // The first sample has already been taken: every metric is listed.
    assert_eq!(status.metrics.len(), 11);
    assert!(
        (Timestamp::now() - status.written_at).abs() < SignedDuration::from_secs(60),
        "{status:?}"
    );
}

#[test]
fn it_matches_guard_gate_json_slot_numbers() {
    let env = guard_env(POOLS);
    let status = wait_for_file(&env);
    let gate = cli_json(&env, &["guard", "gate"]);
    let limits: Value = json!(status
        .slots
        .iter()
        .map(|(pool, slots)| (pool.clone(), slots.limit))
        .collect::<std::collections::BTreeMap<_, _>>());
    assert_eq!(limits, gate["slots"]);
    assert_eq!(limits, json!({"agents": 2, "build": 4}));
    for slots in status.slots.values() {
        assert_eq!(slots.free, slots.limit);
        assert_eq!((slots.in_use, slots.waiting), (0, 0));
    }
}

struct At(Instant);

impl Clock for At {
    fn now(&self) -> Instant {
        self.0
    }
}

struct Swap(u64);

impl Sampler for Swap {
    fn sample(&self) -> std::io::Result<Sample> {
        Ok(Sample::from([(
            SWAP_METRIC.to_owned(),
            Value_::Value(MetricValue::Bytes(self.0)),
        )]))
    }
}

#[test]
fn it_changes_when_a_slot_is_taken_and_released() {
    let config = Config::parse(
        r#"
        minimum_dwell_seconds = 2
        release_spacing_seconds = 3

        [slot_rules.build]
        min_slots = 1
        max_slots = 5

        [slot_rules.build.metrics.swap]
        metric = "swap_used_bytes"
        enter = 100
        exit = 70
        slots = 1
        recover_after_seconds = 3
        "#,
    )
    .unwrap();
    let start = Instant::now();
    let mut evaluator = Evaluator::new(&config, Snapshot::default(), &At(start)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    let mut publisher = Publisher::new(dir.path(), 10, Duration::from_secs(1));
    let now = Timestamp::now();
    let mut limits = Vec::new();
    for (second, swap) in [
        (0, 50),
        (2, 101),
        (4, 101),
        (6, 60),
        (12, 60),
        (20, 60),
        (30, 60),
        (40, 60),
    ] {
        let at = start + Duration::from_secs(second);
        evaluator.refresh(&At(at), &Swap(swap));
        let public = PublicStatus::new(&evaluator.status(), &[], 10, now);
        publisher.publish(public, at).unwrap();
        let Reading::Fresh(file) = read(&path, now) else {
            panic!("no fresh file at {second}");
        };
        limits.push(file.slots["build"].limit);
        let gate = evaluator.status().slots["build"];
        assert_eq!(file.slots["build"].limit, gate, "at {second}");
    }
    // Lowered while swap is high, then restored one step at a time.
    assert_eq!(limits.first(), Some(&5));
    assert!(limits.contains(&1), "{limits:?}");
    assert_eq!(limits.last(), Some(&5));
    let lowest = limits.iter().position(|limit| *limit == 1).unwrap();
    assert!(limits[lowest..].windows(2).any(|pair| pair[0] < pair[1]));
}

fn start_app(env: &Env, name: &str, tags: &[&str]) -> u32 {
    let mut spec = AppSpec::new(
        name.into(),
        Runtime::CMD,
        "/bin/sleep".into(),
        env.project(),
    );
    spec.args = vec!["60".into()];
    spec.tags = tags.iter().map(|tag| (*tag).into()).collect();
    spec.adapters.insert("guard".into(), json!({}));
    let reply = env.rpc(json!({ "type": "start", "spec": spec }));
    assert_eq!(reply["type"], "started", "{reply}");
    serde_json::from_value(reply["id"].clone()).unwrap()
}

#[test]
fn it_contains_no_hold_reason_or_app_name() {
    let env = guard_env("");
    let expires = (Timestamp::now() + SignedDuration::from_hours(1)).rfc3339_plus00();
    cli_json(
        &env,
        &[
            "guard",
            "hold",
            "add",
            "build",
            "--reason",
            "secret-reason-text",
            "--until",
            &expires,
        ],
    );
    let id = start_app(&env, "secret-app-name", &["build"]);
    // The rule reaches the app and the file.
    assert!(wait_for(10, || {
        let status = env.cli(&["status", "--json"]);
        let all: Value = serde_json::from_str(&status.stdout).unwrap_or(Value::Null);
        all["apps"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|app| app["id"] == id && app["hold_reason"] == "secret-reason-text")
    }));
    let path = status_path(&env);
    assert!(wait_for(10, || matches!(
        read(&path, Timestamp::now()),
        Reading::Fresh(status) if status.holds.len() == 1
    )));
    let Reading::Fresh(status) = read(&path, Timestamp::now()) else {
        unreachable!()
    };
    assert_eq!(status.holds[0].tag, "build");
    let bytes = fs::read(&path).unwrap();
    let text = String::from_utf8(bytes).unwrap();
    for secret in [
        "secret-reason-text",
        "secret-app-name",
        "human",
        "\"cli\"",
        "reason",
        "owner",
        "/",
    ] {
        assert!(!text.contains(secret), "{secret} is in {text}");
    }
}

#[test]
fn a_stale_file_is_reported_stale() {
    let env = guard_env(POOLS);
    let status = wait_for_file(&env);
    let path = status_path(&env);
    let later = status.written_at + SignedDuration::from_secs(120 * 3 + 1);
    assert!(matches!(read(&path, later), Reading::Stale { age } if age > Duration::from_secs(360)));
    let soon = status.written_at + SignedDuration::from_secs(120 * 3);
    assert!(matches!(read(&path, soon), Reading::Fresh(_)));
}

#[test]
fn a_missing_or_malformed_file_is_reported_without_panicking() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    let now = Timestamp::now();
    assert_eq!(read(&path, now), Reading::Missing);
    fs::write(&path, b"{\"schema_version\":1,\"slots\":").unwrap();
    assert!(matches!(read(&path, now), Reading::Invalid(_)));
    fs::write(&path, b"").unwrap();
    assert!(matches!(read(&path, now), Reading::Invalid(_)));
    fs::write(&path, vec![b'x'; 2 << 20]).unwrap();
    assert!(matches!(read(&path, now), Reading::Invalid(_)));
}

#[test]
fn the_file_is_replaced_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    let big = |round: u32| {
        // Many pools so that a torn write would be easy to see.
        let slots = (0..400)
            .map(|index| {
                let limit = round % 7 + index;
                (
                    format!("pool-{index:03}"),
                    PoolSlots {
                        limit,
                        in_use: 0,
                        free: limit,
                        waiting: 0,
                    },
                )
            })
            .collect();
        let mut status: PublicStatus = serde_json::from_value(json!({
            "schema_version": 1,
            "written_at": "2030-01-01T00:00:00Z",
            "interval_seconds": 10,
            "state": "ok",
            "slots": {},
            "holds": [],
            "metrics": {}
        }))
        .unwrap();
        status.slots = slots;
        status
    };
    let mut publisher = Publisher::new(dir.path(), 10, Duration::ZERO);
    assert!(publisher.publish(big(0), Instant::now()).unwrap());
    let done = AtomicBool::new(false);
    let (writes, reads) = std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            let started = Instant::now();
            let mut writes = 0u32;
            while started.elapsed() < Duration::from_secs(2) {
                writes += 1;
                publisher.publish(big(writes), Instant::now()).unwrap();
            }
            done.store(true, Ordering::SeqCst);
            writes
        });
        let reader = scope.spawn(|| {
            let mut reads = 0u32;
            while !done.load(Ordering::SeqCst) {
                let bytes = fs::read(&path).expect("the file is never absent");
                let status: PublicStatus =
                    serde_json::from_slice(&bytes).expect("the file is never partial");
                assert_eq!(status.slots.len(), 400);
                reads += 1;
            }
            reads
        });
        (writer.join().unwrap(), reader.join().unwrap())
    });
    assert!(writes > 10 && reads > 10, "{writes} writes, {reads} reads");
    let mut entries: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    entries.sort();
    assert_eq!(entries, [GATE_FILE_NAME, FILE_NAME]);
}

#[test]
fn guard_status_json_and_the_file_share_one_struct() {
    let env = guard_env(POOLS);
    let from_file = wait_for_file(&env);
    let result = cli_json(&env, &["guard", "status"]);
    let shared: PublicStatus = serde_json::from_value(result["public"].clone()).unwrap();
    assert!(from_file.same_content(&shared), "{from_file:?} {shared:?}");
    let file: Value = serde_json::from_slice(&fs::read(status_path(&env)).unwrap()).unwrap();
    let keys = |value: &Value| {
        value
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(keys(&file), keys(&result["public"]));
    // Keys that were printed before are still there.
    for key in [
        "schema_version",
        "state",
        "metrics",
        "slots",
        "slot_reasons",
    ] {
        assert!(result.get(key).is_some(), "{key} is missing");
    }
    assert_eq!(result["schema_version"], 2);
}

#[test]
fn guard_does_not_write_outside_its_state_dir() {
    let env = guard_env(POOLS);
    wait_for_file(&env);
    let state = env.adapter_state_dir("guard");
    let siblings: Vec<_> = fs::read_dir(state.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(siblings, ["guard"]);
    // The state directory holds only Guard's own files, with no temporary files.
    let names: BTreeSet<String> = fs::read_dir(&state)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    for name in &names {
        assert!(!name.ends_with(".tmp"), "{names:?}");
    }
    for expected in ["config.toml", "state.json", FILE_NAME] {
        assert!(names.contains(expected), "{names:?}");
    }
    assert_eq!(env.adapter_info()["state"], "ready");
}

#[test]
fn space_reports_non_btrfs_and_publishes_its_status() {
    let env = guard_env(
        "[mounts]\nproc = '/proc'\n[space.proc]\nmount = 'proc'\n\
         uuid = '00000000-0000-4000-8000-000000000001'",
    );
    let expected = json!({
        "mount": "/proc",
        "uuid": "00000000-0000-4000-8000-000000000001",
        "available": false,
        "reason": "not btrfs"
    });

    let verb = env.cli(&["guard", "space", "--json"]);
    assert_eq!(verb.code, 0, "{}", verb.all());
    let report: Value = serde_json::from_str(&verb.stdout).unwrap();
    assert_eq!(report["result"]["space"]["proc"], expected);
    let text = env.cli(&["guard", "space"]);
    assert_eq!(text.code, 0, "{}", text.all());
    assert!(text.stdout.contains("not btrfs"), "{}", text.all());

    let saved = serde_json::to_value(wait_for_file(&env)).unwrap();
    assert_eq!(saved["space"]["proc"], expected);
    let status = cli_json(&env, &["guard", "status"]);
    assert_eq!(status["space"]["proc"], expected);
    assert_eq!(status["public"]["space"]["proc"], expected);
    assert_eq!(
        status["metrics"]["btrfs_unallocated_bytes.proc"]["availability"],
        "unavailable"
    );
}

#[test]
#[ignore = "requires the btrfs loop fixture"]
fn space_matches_btrfs_filesystem_usage() {
    let mount = std::env::var("OXIDEPM_TEST_SPACE_MOUNT").unwrap();
    let uuid = std::env::var("OXIDEPM_TEST_SPACE_UUID").unwrap();
    let expected: Value =
        serde_json::from_str(&std::env::var("OXIDEPM_TEST_SPACE_EXPECTED").unwrap()).unwrap();
    let settings = format!(
        "[mounts]\nloop = {}\n[space.loop]\nmount = 'loop'\nuuid = '{uuid}'",
        serde_json::to_string(&mount).unwrap()
    );
    let env = guard_env(&settings);
    let report = cli_json(&env, &["guard", "space"]);
    let saved = serde_json::to_value(wait_for_file(&env)).unwrap();

    for space in [&report["space"]["loop"], &saved["space"]["loop"]] {
        assert_eq!(space["available"], true, "{space}");
        for (key, value) in expected.as_object().unwrap() {
            assert_eq!(&space[key], value, "{key}");
        }
    }
}
