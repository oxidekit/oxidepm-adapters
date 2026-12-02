//! Exercise the spool through Notifier and the daemon with private test homes.

mod support;

use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use oxidepm_core::{AppSpec, Runtime};
use oxidepm_sandbox::report::attempt;
use oxidepm_sandbox::{Outcome, Profile, ProfileInput, SelfTestReport, SelftestPlan};
use serde_json::{json, Value};
use support::{core_target, manifest_text, package_with_manifest, wait_for, Env, Mock};

fn record(id: u64, app: &str) -> Value {
    json!({
        "schema": 1, "delivery_id": id.to_string(), "transition": "NEW",
        "item": "private-item", "kind": "crash_loop", "severity": "critical",
        "app": app, "reading": 3, "evidence": ["private-evidence"], "at": 10
    })
}

struct Spool {
    env: Env,
    dir: PathBuf,
    mock: Mock,
}

impl Spool {
    fn new(extra: &str, spool: &str) -> Self {
        let abi = std::env::var("OXIDEPM_TEST_LANDLOCK_ABI").ok();
        let overrides = abi
            .as_deref()
            .map(|value| ("OXIDEPM_TEST_LANDLOCK_ABI", value));
        let env = Env::bare(overrides.as_slice());
        let dir = env.home.join("adapters/state/sentinel/alerts");
        fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let mock = Mock::start();
        env.write_config(&format!(
            "{extra}\n[webhook]\nurl = {:?}\n[spool]\ndir = {:?}\n{spool}\n",
            mock.url("/spool"),
            dir.to_str().unwrap()
        ));
        Self { env, dir, mock }
    }

    fn start(&mut self, granted: bool) {
        if granted {
            let mut manifest: Value = serde_json::from_str(&manifest_text()).unwrap();
            manifest["permissions"]["fs"]["read"]
                .as_array_mut()
                .unwrap()
                .push(json!(self.dir));
            self.env
                .install_package(&package_with_manifest(&manifest.to_string()));
        } else {
            self.env.install();
        }
    }

    fn enabled() -> Self {
        Self::new("", "enabled = true")
    }

    fn write(&self, sequence: u64, value: Value) {
        oxidepm_core::fsutil::write_atomic(
            &self.file(sequence),
            value.to_string().as_bytes(),
            false,
        )
        .unwrap();
    }

    fn file(&self, sequence: u64) -> PathBuf {
        self.dir.join(format!("{sequence:020}.json"))
    }

    fn messages(&self) -> Vec<String> {
        self.mock
            .requests()
            .iter()
            .map(|request| request.json()["message"].as_str().unwrap().into())
            .collect()
    }

    fn wait_messages(&self, count: usize) {
        assert!(
            wait_for(12, || self.messages().len() >= count),
            "{:?}\n{}",
            self.messages(),
            self.env.adapter_stderr()
        );
    }

    fn checkpoint(&self) -> PathBuf {
        self.env.state_dir().join("spool-checkpoint.json")
    }

    fn crash_loop(&self) {
        let mut spec = AppSpec::new("api".into(), Runtime::CMD, "sh".into(), self.env.project());
        spec.args = vec!["-c".into(), "exit 1".into()];
        spec.restart_policy.max_restarts = 1;
        spec.restart_policy.restart_delay_ms = 20;
        spec.restart_policy.max_restart_delay_ms = 50;
        assert_eq!(
            self.env.rpc(json!({"type": "start", "spec": spec}))["type"],
            "started"
        );
        assert!(wait_for(12, || self.env.rpc(json!({"type": "status"}))
            ["apps"][0]["state"]["status"]
            == "errored"));
    }

    fn restart(&self) {
        for verb in ["disable", "enable"] {
            let mut args = vec!["adapter", verb, "notifier"];
            let info = self.env.adapter_info();
            if verb == "enable" {
                args.extend(["--accept", info["fingerprint"].as_str().unwrap()]);
            }
            let run = self.env.cli(&args);
            assert_eq!(run.code, 0, "{}", run.all());
        }
        assert!(self.env.wait_adapter_state("ready"));
    }
}

#[test]
fn delivers_each_record_once() {
    let mut spool = Spool::enabled();
    spool.write(2, record(1, "duplicate"));
    spool.write(1, record(1, "api"));
    spool.write(3, record(3, "worker"));
    spool.start(true);
    spool.wait_messages(2);
    spool.write(4, record(4, "web"));
    spool.wait_messages(3);
    assert_eq!(
        spool.messages(),
        [
            "NEW crash_loop on api (3)",
            "NEW crash_loop on worker (3)",
            "NEW crash_loop on web (3)"
        ]
    );
}

#[test]
fn spool_config_is_preserved_when_editing_notifier_settings() {
    let mut spool = Spool::new("", "enabled = true\nsentinel_apps = [\"api\"]");
    spool.start(true);
    let run = spool.env.cli(&["notify", "severity", "critical"]);
    assert_eq!(run.code, 0, "{}", run.all());
    let text = fs::read_to_string(spool.env.config_path()).unwrap();
    let config: toml::Value = toml::from_str(&text).unwrap();
    assert_eq!(config["spool"]["enabled"].as_bool(), Some(true));
    assert_eq!(config["spool"]["dir"].as_str(), spool.dir.to_str());
    assert_eq!(config["spool"]["sentinel_apps"][0].as_str(), Some("api"));
}

#[test]
fn spool_paths_and_fields_are_validated() {
    let mut spool = Spool::new("", "");
    spool.start(false);
    for (table, expected) in [
        ("enabled = true", "dir is required"),
        ("dir = 'relative'", "dir must be absolute"),
        ("dir = '/state/../alerts'", "dir must be absolute"),
        ("dir = \"/state/alerts\\t\"", "dir must be absolute"),
        ("enable = true", "unknown field"),
    ] {
        spool.env.write_config(&format!("[spool]\n{table}\n"));
        let result = spool.env.cli(&["notify", "status"]);
        assert_eq!(result.code, 1, "{}", result.all());
        assert!(result.all().contains(expected), "{}", result.all());
    }
}

#[test]
fn the_manifest_helper_only_adds_the_canonical_read_path() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("adapters/state/sentinel/alerts");
    fs::create_dir_all(&dir).unwrap();
    let link = home.path().join("link");
    symlink(home.path(), &link).unwrap();
    let out = Command::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/spool-manifest.sh"))
        .arg(&link)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let manifest: Value = serde_json::from_slice(&out.stdout).unwrap();
    let mut expected: Value = serde_json::from_str(&manifest_text()).unwrap();
    expected["permissions"]["fs"]["read"]
        .as_array_mut()
        .unwrap()
        .push(json!(dir.canonicalize().unwrap()));
    assert_eq!(manifest, expected);
}

#[test]
fn disabled_by_default_reads_nothing() {
    let mut spool = Spool::new("", "");
    spool.write(1, record(1, "api"));
    spool.start(false);
    assert_eq!(
        spool.env.start_app("worker", "sleep 30", false)["type"],
        "started"
    );
    spool.wait_messages(1);
    thread::sleep(Duration::from_millis(4200));
    assert_eq!(spool.messages().len(), 1);
    assert!(spool.messages()[0].contains("Started: worker"));
    assert!(!spool.checkpoint().exists());
    assert!(!spool.env.adapter_stderr().contains("spool unreadable"));
}

#[test]
fn a_restart_does_not_resend() {
    let mut spool = Spool::enabled();
    spool.write(1, record(1, "api"));
    spool.start(true);
    spool.wait_messages(1);
    assert_eq!(
        fs::metadata(spool.checkpoint()).unwrap().mode() & 0o777,
        0o600
    );
    spool.restart();
    spool.write(2, record(1, "duplicate"));
    spool.write(3, record(3, "worker"));
    spool.wait_messages(2);
    assert_eq!(
        spool.messages(),
        ["NEW crash_loop on api (3)", "NEW crash_loop on worker (3)"]
    );
}

#[test]
fn a_gap_is_reported_once_without_replay() {
    let mut spool = Spool::enabled();
    spool.write(1, record(1, "before"));
    spool.start(true);
    spool.wait_messages(1);
    fs::remove_file(spool.file(1)).unwrap();
    spool.write(4, record(4, "after"));
    spool.wait_messages(3);
    spool.restart();
    spool.write(5, record(5, "next"));
    spool.wait_messages(4);
    assert_eq!(
        spool.messages(),
        [
            "NEW crash_loop on before (3)",
            "2 sentinel alerts were missed",
            "NEW crash_loop on after (3)",
            "NEW crash_loop on next (3)"
        ]
    );
}

#[test]
fn bad_names_oversize_symlink_and_foreign_files_are_ignored() {
    let mut spool = Spool::enabled();
    let invalid = record(2, "ignore");
    fs::write(spool.dir.join("2.json"), invalid.to_string()).unwrap();
    fs::write(
        spool.dir.join("0000000000000000000x.json"),
        invalid.to_string(),
    )
    .unwrap();
    fs::write(
        spool.dir.join("18446744073709551616.json"),
        invalid.to_string(),
    )
    .unwrap();
    let padded = format!("{invalid}{}", " ".repeat(2048));
    fs::write(spool.file(2), padded).unwrap();
    let target = spool.dir.join("target");
    fs::write(&target, invalid.to_string()).unwrap();
    symlink(target, spool.file(3)).unwrap();
    fs::create_dir(spool.file(4)).unwrap();
    let foreign = spool.file(5);
    spool.write(5, invalid);
    fs::set_permissions(&foreign, fs::Permissions::from_mode(0o644)).unwrap();
    let owner = fs::metadata(&foreign).unwrap().uid();
    if owner == 0 {
        std::os::unix::fs::chown(&foreign, Some(65534), None).unwrap();
    } else {
        // An unprivileged test can use a delegated subordinate UID if one is available.
        let changed = Command::new("unshare")
            .args(["--map-root-user", "--map-auto", "chown", "1"])
            .arg(&foreign)
            .output()
            .is_ok_and(|out| out.status.success());
        if !changed {
            fs::remove_file(&foreign).unwrap();
        }
    }
    if foreign.exists() {
        assert_ne!(fs::metadata(&foreign).unwrap().uid(), owner);
    }
    spool.write(1, record(1, "first"));
    spool.write(6, record(6, "last"));
    spool.start(true);
    spool.wait_messages(2);
    assert_eq!(
        spool.messages(),
        ["NEW crash_loop on first (3)", "NEW crash_loop on last (3)"]
    );
}

#[test]
fn snapshot_json_is_ignored() {
    let mut spool = Spool::enabled();
    fs::write(
        spool.dir.join("snapshot.json"),
        record(40, "snapshot").to_string(),
    )
    .unwrap();
    spool.write(1, record(1, "api"));
    spool.start(true);
    spool.wait_messages(1);
    assert_eq!(spool.messages(), ["NEW crash_loop on api (3)"]);
}

#[test]
fn text_is_rebuilt_from_fields_and_sanitised() {
    let mut spool = Spool::enabled();
    let mut extra = record(2, "ignore");
    extra["text"] = json!("unstructured text");
    spool.write(2, extra);
    let mut missing = record(3, "ignore");
    missing.as_object_mut().unwrap().remove("reading");
    spool.write(3, missing);
    let mut wrong_schema = record(4, "ignore");
    wrong_schema["schema"] = json!(2);
    spool.write(4, wrong_schema);
    spool.write(1, record(1, "a\x1b[31mp\u{202e}i\x1b]secret\x07\u{2067}\n"));
    let mut null = record(5, "worker");
    null["transition"] = json!("RESOLVED");
    null["kind"] = json!("log_pattern:overload");
    null["reading"] = Value::Null;
    spool.write(5, null);
    spool.start(true);
    spool.wait_messages(2);
    assert_eq!(
        spool.messages(),
        [
            "NEW crash_loop on api (3)",
            "RESOLVED log_pattern:overload on worker (unknown)"
        ]
    );
    assert_eq!(
        spool.mock.requests()[1].json()["event"],
        "log_pattern:overload"
    );
}

#[test]
fn sentinel_apps_lifecycle_events_are_not_sent_twice() {
    let mut spool = Spool::new("", "enabled = true\nsentinel_apps = [\"api\"]");
    spool.start(true);
    spool.crash_loop();
    assert_eq!(
        spool.env.start_app("worker", "sleep 30", false)["type"],
        "started"
    );
    spool.write(1, record(1, "api"));
    spool.wait_messages(2);
    let messages = spool.messages();
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert!(messages.iter().any(|m| m == "NEW crash_loop on api (3)"));
    assert!(messages.iter().any(|m| m.contains("Started: worker")));
}

#[test]
fn empty_sentinel_apps_changes_nothing() {
    let mut spool = Spool::new("events = [\"crash_loop\"]", "enabled = true");
    spool.start(true);
    spool.crash_loop();
    spool.wait_messages(1);
    assert!(spool.messages()[0].contains("Crash loop: api"));
    spool.write(1, record(1, "api"));
    spool.wait_messages(2);
    assert_eq!(spool.messages()[1], "NEW crash_loop on api (3)");
}

#[test]
fn min_severity_still_applies() {
    let mut spool = Spool::new(
        "min_severity = \"critical\"\nevents = [\"crash_loop\"]",
        "enabled = true",
    );
    let mut warning = record(1, "ignore");
    warning["severity"] = json!("warning");
    spool.write(1, warning);
    let mut excluded = record(2, "ignore");
    excluded["kind"] = json!("tree_cpu");
    spool.write(2, excluded);
    spool.write(3, record(3, "api"));
    spool.start(true);
    spool.wait_messages(1);
    assert_eq!(spool.messages(), ["NEW crash_loop on api (3)"]);
}

#[test]
fn spool_alerts_use_the_channel_rate_limit() {
    let mut spool = Spool::enabled();
    for sequence in 1..=8 {
        let mut warning = record(sequence, "api");
        warning["severity"] = json!("warning");
        spool.write(sequence, warning);
    }
    spool.write(9, record(9, "last"));
    spool.start(true);
    spool.wait_messages(7);
    let messages = spool.messages();
    assert_eq!(messages.len(), 7, "{messages:?}");
    assert!(messages[..5]
        .iter()
        .all(|m| m == "NEW crash_loop on api (3)"));
    assert!(messages[5].contains("rate limited"));
    assert_eq!(messages[6], "NEW crash_loop on last (3)");
}

#[test]
fn the_local_grant_reads_only_the_spool_and_cannot_write_to_it() {
    let mut spool = Spool::enabled();
    let status = spool.env.rpc(json!({"type": "daemon_status"}));
    if status["sandbox"]["landlock_unix_connect"] == false {
        eprintln!("skipping spool grant proof: pathname socket restrictions are unavailable");
        return;
    }
    assert_eq!(status["sandbox"]["landlock_unix_connect"], true, "{status}");
    spool.write(1, record(1, "api"));
    let sibling = spool.dir.with_file_name("private.json");
    fs::write(&sibling, "private Sentinel state").unwrap();
    spool.start(true);
    spool.wait_messages(1);
    assert_eq!(spool.messages(), ["NEW crash_loop on api (3)"]);

    let grant = serde_json::from_value(spool.env.adapter_info()["grant"].clone()).unwrap();
    let profile = Profile::from_permissions(
        &grant,
        &ProfileInput {
            state_dir: &spool.env.state_dir(),
            daemon_home: &spool.env.home,
            cwd: None,
            search_path: &[],
        },
    );
    let attempted = spool.dir.join("notifier-write");
    let plan = SelftestPlan {
        read_outside: Some(sibling),
        read_daemon_home: Some(spool.file(1)),
        write_outside: Some(attempted.clone()),
        ..SelftestPlan::default()
    };
    let out = Command::new(core_target().join("debug/oxidepm-sandbox"))
        .args([
            "selftest",
            "--profile",
            &profile.to_json(),
            "--plan",
            &serde_json::to_string(&plan).unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: SelfTestReport = serde_json::from_slice(&out.stdout).unwrap();
    let denied = Some(Outcome::Refused {
        errno: nix::errno::Errno::EACCES as i32,
    });
    assert_eq!(
        report.outcome(attempt::READ_DAEMON_HOME),
        Some(Outcome::Allowed)
    );
    assert_eq!(report.outcome(attempt::READ_OUTSIDE), denied);
    assert_eq!(report.outcome(attempt::WRITE_OUTSIDE), denied);
    assert!(!attempted.exists());
}

#[test]
fn the_bundled_grant_reports_an_unreadable_spool_once() {
    let mut spool = Spool::enabled();
    let status = spool.env.rpc(json!({"type": "daemon_status"}));
    if status["sandbox"]["landlock_unix_connect"] == false {
        eprintln!("skipping spool grant proof: pathname socket restrictions are unavailable");
        return;
    }
    assert_eq!(status["sandbox"]["landlock_unix_connect"], true, "{status}");
    spool.write(1, record(1, "api"));
    spool.start(false);
    assert!(wait_for(12, || spool
        .env
        .adapter_stderr()
        .contains("spool unreadable")));
    thread::sleep(Duration::from_millis(4200));
    assert_eq!(
        spool
            .env
            .adapter_stderr()
            .matches("spool unreadable")
            .count(),
        1
    );
    let info = spool.env.adapter_info();
    assert_eq!(info["state"], "ready", "{info}");
    assert_eq!(info["crashes"], 0, "{info}");
    assert!(spool.messages().is_empty());
}
