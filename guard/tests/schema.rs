use std::fs;
use std::time::Duration;

use oxidepm_time::{SignedDuration, Timestamp};
use oxidepm_adapter_guard::gate::override_mode::{OverrideRequest, OverrideTime, Overrides};
use oxidepm_adapter_guard::publish::{read, PublicStatus, Reading, FILE_NAME};
use oxidepm_runtime_testkit::{wait_for, Adapter, Env, Run};
use serde_json::{json, Value};

const SCHEMA: &str = include_str!("../schema/status.v1.json");
const GOLDEN: &str = include_str!("golden/status.v1.json");

fn matches_type(value: &Value, kind: &Value) -> bool {
    match kind.as_str() {
        Some("object") => value.is_object(),
        Some("array") => value.is_array(),
        Some("string") => value.is_string(),
        Some("number") => value.is_number(),
        Some("integer") => value.is_i64() || value.is_u64(),
        Some("boolean") => value.is_boolean(),
        Some("null") => value.is_null(),
        _ => panic!("unknown schema type {kind}"),
    }
}

fn validate(root: &Value, schema: &Value, value: &Value, path: &str) -> Result<(), String> {
    if let Some(reference) = schema["$ref"].as_str() {
        let pointer = reference.strip_prefix('#').expect("local schema reference");
        let target = root.pointer(pointer).expect("schema reference exists");
        return validate(root, target, value, path);
    }
    if let Some(kind) = schema.get("type") {
        let matches = match kind.as_array() {
            Some(kinds) => kinds.iter().any(|kind| matches_type(value, kind)),
            None => matches_type(value, kind),
        };
        if !matches {
            return Err(format!("{path} expected type {kind}, got {value}"));
        }
    }
    if let Some(choices) = schema["enum"].as_array() {
        if !choices.contains(value) {
            return Err(format!("{path} is outside {choices:?}"));
        }
    }
    if let Some(choices) = schema["oneOf"].as_array() {
        let matches = choices
            .iter()
            .filter(|choice| validate(root, choice, value, path).is_ok())
            .count();
        if matches != 1 {
            return Err(format!("{path} matched {matches} alternatives"));
        }
    }
    if let Some(text) = value.as_str() {
        if schema["format"] == "date-time" && Timestamp::parse_rfc3339(text).is_err() {
            return Err(format!("{path} is missing an RFC 3339 timestamp"));
        }
    }
    if let Some(object) = value.as_object() {
        if let Some(required) = schema["required"].as_array() {
            for field in required {
                let field = field.as_str().expect("required property name");
                if !object.contains_key(field) {
                    return Err(format!("{path}.{field} is required"));
                }
            }
        }
        for (key, value) in object {
            if let Some(field) = schema["properties"]
                .get(key)
                .or_else(|| schema.get("additionalProperties"))
            {
                validate(root, field, value, &format!("{path}.{key}"))?;
            }
        }
        if let Some(condition) = schema.get("if") {
            if validate(root, condition, value, path).is_ok() {
                validate(root, &schema["then"], value, path)?;
            }
        }
    }
    if let (Some(items), Some(values)) = (schema.get("items"), value.as_array()) {
        for (index, value) in values.iter().enumerate() {
            validate(root, items, value, &format!("{path}[{index}]"))?;
        }
    }
    Ok(())
}

fn check(value: &Value) -> Result<(), String> {
    let schema = serde_json::from_str(SCHEMA).unwrap();
    validate(&schema, &schema, value, "$")
}

fn check_snapshot(value: &Value) {
    check(value).unwrap_or_else(|error| panic!("{error}"));
}

#[test]
#[ignore = "requires a status file supplied by the container proof"]
fn supplied_status_file_matches_the_schema() {
    let path = std::env::var_os("GUARD_STATUS_FILE").expect("set GUARD_STATUS_FILE");
    let bytes = fs::read(path).expect("read the status file");
    let value = serde_json::from_slice(&bytes).expect("the status file is JSON");
    check_snapshot(&value);
}

fn call(env: &Env, args: &[&str], code: i32) -> Run {
    let run = env.cli(args);
    assert_eq!(run.code, code, "{}", run.all());
    run
}

fn scrub_clocks(mut value: Value) -> Value {
    value.as_object_mut().unwrap().remove("written_at");
    for entry in value["gate"]["queue"].as_array_mut().unwrap() {
        entry.as_object_mut().unwrap().remove("waited_seconds");
    }
    value["usage"]["meters"]["checks"]
        .as_object_mut()
        .unwrap()
        .remove("age_seconds");
    value
}

#[test]
fn both_daemon_snapshots_validate_against_the_published_schema() {
    let mut env = Env::bare(&[]);
    let state = env.adapter_state_dir("guard");
    let lane = state.join("lane");
    fs::create_dir(&lane).unwrap();
    fs::write(lane.join("artifact"), [0; 4096]).unwrap();
    fs::write(
        state.join("config.toml"),
        format!(
            r#"
            sample_interval_seconds = 120

            [slot_rules.build]
            min_slots = 1
            max_slots = 1

            [mounts]
            scratch = {state:?}
            proc = "/proc/meminfo"

            [floors.disk_free_min_bytes]
            scratch = 1

            [ledger]
            tick_seconds = 1

            [ledger.lanes.work]
            roots = [{lane:?}]
            mount = "scratch"

            [space.scratch]
            mount = "proc"
            uuid = "00000000-0000-4000-8000-000000000001"

            [usage.checks]
            notify_levels = [75]
            "#,
        ),
    )
    .unwrap();
    let now = OverrideTime::now();
    let mut overrides = Overrides::default();
    let active = overrides.activate(
        "apr_0123456789abcdef0123456789abcdef".into(),
        &OverrideRequest::new(30, now.wall).unwrap(),
        now,
    );
    overrides.save(&state).unwrap();

    env.install(&Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-guard"),
    ));
    call(&env, &["guard", "ledger", "lane-state", "work=active"], 0);
    call(&env, &["guard", "usage", "set", "checks=77.5"], 0);
    call(
        &env,
        &[
            "guard",
            "hold",
            "add",
            "maintenance",
            "--reason",
            "Build window",
            "--until",
            "2099-01-01T00:00:00Z",
        ],
        0,
    );
    call(
        &env,
        &["guard", "yield", "start", "work", "--slots", "1"],
        0,
    );
    for (project, code) in [("first", 0), ("work", 10)] {
        call(
            &env,
            &[
                "guard",
                "gate",
                "acquire",
                "--project",
                project,
                "--class",
                "build",
            ],
            code,
        );
    }

    let path = state.join(FILE_NAME);
    let published = || -> Value {
        fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    };
    assert!(wait_for(15, || published().is_object()));
    assert_eq!(published()["max_age_seconds"], 360);
    assert!(
        wait_for(15, || {
            let status = published();
            status["ledger"]["work"]["scanned_at"].is_string()
                && status["ledger"]["work"]["state"] == "active"
        }),
        "{}",
        published()
    );
    let file = published();
    let result = call(&env, &["guard", "status", "--json"], 0);
    let envelope: Value = serde_json::from_str(&result.stdout).unwrap();
    let from_cli = &envelope["result"]["public"];

    for value in [&file, from_cli] {
        check_snapshot(value);
        assert_eq!(value["max_age_seconds"], 360);
        assert_eq!(value["ledger"]["work"]["state"], "active");
        assert!(value["ledger"]["work"]["allocated_bytes"].is_u64());
        assert_eq!(
            value["overrides"],
            json!({"expires_at": active.expires_at()})
        );
        assert_eq!(value["holds"].as_array().unwrap().len(), 1);
        assert_eq!(value["yields"].as_array().unwrap().len(), 1);
        assert_eq!(value["gate"]["queue"].as_array().unwrap().len(), 1);
        assert_eq!(value["gate"]["running"].as_array().unwrap().len(), 1);
        assert_eq!(value["usage"]["meters"]["checks"]["percent"], 77.5);
        assert!(value["forecast"]["scratch"].is_object());
        assert_eq!(value["space"]["scratch"]["available"], false);
    }
    assert_eq!(scrub_clocks(file), scrub_clocks(from_cli.clone()));
}

#[test]
fn fully_populated_status_matches_the_golden_file() {
    let golden: Value = serde_json::from_str(GOLDEN).unwrap();
    check_snapshot(&golden);
    let decoded: PublicStatus = serde_json::from_str(GOLDEN).unwrap();
    assert_eq!(serde_json::to_value(&decoded).unwrap(), golden);
}

#[test]
fn readers_ignore_new_fields_at_every_document_level() {
    let expected: PublicStatus = serde_json::from_str(GOLDEN).unwrap();
    let mut expanded: Value = serde_json::from_str(GOLDEN).unwrap();
    for path in [
        "",
        "/slots/build",
        "/holds/0",
        "/metrics/load_1m",
        "/gate",
        "/gate/queue/0",
        "/yields/0/until",
        "/yields/0/until/done",
        "/yields/1/until",
        "/space/archive",
        "/space/scratch",
        "/forecast/scratch/top_growers/0",
        "/usage/meters/checks",
        "/usage/events/0",
        "/ledger/work",
        "/overrides",
    ] {
        expanded.pointer_mut(path).unwrap()["future_field"] = json!({"values": [1, 2]});
    }
    check_snapshot(&expanded);
    assert_eq!(
        serde_json::from_value::<PublicStatus>(expanded).unwrap(),
        expected
    );
}

#[test]
fn reader_uses_the_published_age_and_accepts_older_snapshots() {
    let mut value: Value = serde_json::from_str(GOLDEN).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    let written: Timestamp = value["written_at"].as_str().unwrap().parse().unwrap();
    value["max_age_seconds"] = json!(4);
    fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(matches!(
        read(&path, written + SignedDuration::from_secs(4)),
        Reading::Fresh(_)
    ));
    assert_eq!(
        read(&path, written + SignedDuration::from_secs(5)),
        Reading::Stale {
            age: Duration::from_secs(5)
        }
    );

    for field in [
        "max_age_seconds",
        "ledger",
        "overrides",
        "gate",
        "yields",
        "usage",
    ] {
        value.as_object_mut().unwrap().remove(field);
    }
    check_snapshot(&value);
    fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(matches!(
        read(&path, written + SignedDuration::from_secs(30)),
        Reading::Fresh(_)
    ));
    assert_eq!(
        read(&path, written + SignedDuration::from_secs(31)),
        Reading::Stale {
            age: Duration::from_secs(31)
        }
    );
}

#[test]
fn schema_refuses_malformed_status_fields() {
    let golden: Value = serde_json::from_str(GOLDEN).unwrap();
    let mut status = golden.clone();
    status["gate"]["queue"][0]
        .as_object_mut()
        .unwrap()
        .remove("ticket");
    assert!(check(&status)
        .unwrap_err()
        .contains("$.gate.queue[0].ticket"));

    status = golden.clone();
    status["metrics"]["load_1m"]["state"] = json!("ready");
    assert!(check(&status)
        .unwrap_err()
        .contains("$.metrics.load_1m.state"));

    status = golden.clone();
    status["ledger"]["work"]["allocated_bytes"] = json!("536870912");
    assert!(check(&status)
        .unwrap_err()
        .contains("$.ledger.work.allocated_bytes"));

    status = golden;
    status["space"]["scratch"]
        .as_object_mut()
        .unwrap()
        .remove("devices");
    assert!(check(&status)
        .unwrap_err()
        .contains("$.space.scratch.devices"));
}
