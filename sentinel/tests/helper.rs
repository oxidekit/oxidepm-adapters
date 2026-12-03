use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

const ID: &str = "apr_0123456789abcdef0123456789abcdef";
const KIND: &str = "sentinel.keyring-unlock";
const HOOK: &str = "desktop";
const COMMAND: &str = r#"[ -t 0 ] && [ -t 1 ] && printf '%s\n' configured >>"$RESULT""#;

struct Fixture {
    root: tempfile::TempDir,
    ready: PathBuf,
    config: PathBuf,
    answer: PathBuf,
    calls: PathBuf,
    result: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let ready = root.path().join("adapters/state/sentinel/hooks/ready");
        let config_dir = root.path().join(".config/oxidepm-sentinel-hook");
        let bin = root.path().join("bin");
        for dir in [&ready, &bin, &config_dir] {
            fs::create_dir_all(dir).unwrap();
        }
        let shim = bin.join("oxidepm");
        fs::write(
            &shim,
            concat!(
                "#!/bin/sh\n",
                "[ \"$#\" -eq 4 ] && [ \"$1\" = --json ] && [ \"$2\" = approvals ] ",
                "&& [ \"$3\" = show ] || exit 1\n",
                "printf '%s\\n' \"$4\" >>\"$CALLS\"\n",
                "cat \"$ANSWER\"\n"
            ),
        )
        .unwrap();
        fs::set_permissions(shim, fs::Permissions::from_mode(0o700)).unwrap();
        let fixture = Self {
            config: config_dir.join("hooks.conf"),
            answer: root.path().join("response.json"),
            calls: root.path().join("calls"),
            result: root.path().join("result"),
            root,
            ready,
        };
        fs::write(&fixture.config, format!("{HOOK}={COMMAND}\n")).unwrap();
        fixture.respond("consumed", "adapter:sentinel");
        fixture
    }

    fn respond(&self, state: &str, requester: &str) {
        self.respond_with(json!({
            "id": ID, "kind": KIND, "subject": HOOK, "state": state, "requester": requester
        }));
    }

    fn respond_with(&self, reply: Value) {
        fs::write(&self.answer, reply.to_string()).unwrap();
    }

    fn signal(&self, name: &str) -> PathBuf {
        self.write_signal(
            name,
            json!({
                "schema": 1, "hook": name, "approval": ID, "consumed_at": 1796169600123_u64
            }),
        )
    }

    fn write_signal(&self, name: &str, value: Value) -> PathBuf {
        let path = self.ready.join(format!("{name}.json"));
        fs::write(&path, value.to_string()).unwrap();
        path
    }

    fn watch(&self) {
        let helper = Path::new(env!("CARGO_MANIFEST_DIR")).join("helpers/run-unlock-hook.sh");
        let path = std::env::join_paths([
            self.root.path().join("bin"),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/bin"),
        ])
        .unwrap();
        let mut child = Command::new("script")
            .args([
                "-qec",
                "exec timeout --foreground -k 1s 4s sh \"$HELPER\"",
                "/dev/null",
            ])
            .env_remove("XDG_CONFIG_HOME")
            .env("HOME", self.root.path())
            .env("OXIDEPM_HOME", self.root.path())
            .env("PATH", path)
            .env("HELPER", helper)
            .env("ANSWER", &self.answer)
            .env("CALLS", &self.calls)
            .env("RESULT", &self.result)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"fixture input\n")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(124),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    fn executions(&self) -> String {
        fs::read_to_string(&self.result).unwrap_or_default()
    }

    fn queries(&self) -> String {
        fs::read_to_string(&self.calls).unwrap_or_default()
    }
}

#[test]
fn runs_once_for_a_consumed_approval() {
    let fixture = Fixture::new();
    let signal = fixture.signal(HOOK);
    fs::write(
        &fixture.config,
        concat!(
            "desktop=[ -t 0 ] && [ -t 1 ] && IFS= read -r line && ",
            "printf '%s\\n' \"$line\" >>\"$RESULT\"\n"
        ),
    )
    .unwrap();
    fixture.watch();
    assert_eq!(fixture.executions(), "fixture input\n");
    assert_eq!(fixture.queries(), format!("{ID}\n"));
    assert!(!signal.exists());
}

#[test]
fn refuses_a_pending_denied_or_foreign_approval() {
    for (state, requester) in [
        ("pending", "adapter:sentinel"),
        ("denied", "adapter:sentinel"),
        ("consumed", "adapter:other"),
    ] {
        let fixture = Fixture::new();
        fixture.signal(HOOK);
        fixture.respond(state, requester);
        fixture.watch();
        let queries = fixture.queries();
        assert!(
            !queries.is_empty() && queries.lines().all(|id| id == ID),
            "{queries}"
        );
        assert!(fixture.executions().is_empty(), "{state} from {requester}");
    }
}

#[test]
fn refuses_an_unknown_hook_name() {
    let fixture = Fixture::new();
    fixture.signal("unknown");
    fixture.watch();
    assert!(fixture.queries().is_empty());
    assert!(fixture.executions().is_empty());
}

#[test]
fn never_runs_the_same_approval_twice() {
    let fixture = Fixture::new();
    for _ in 0..2 {
        fixture.signal(HOOK);
        fixture.watch();
    }
    assert_eq!(fixture.executions(), "configured\n");
}

#[test]
fn ignores_a_ready_file_with_extra_fields() {
    let fixture = Fixture::new();
    fixture.write_signal(
        HOOK,
        json!({
            "schema": 1, "hook": HOOK, "approval": ID, "consumed_at": 1796169600123_u64,
            "command": "printf other >>\"$RESULT\""
        }),
    );
    fixture.watch();
    assert!(fixture.queries().is_empty());
    assert!(fixture.executions().is_empty());
}

#[test]
fn runs_only_the_configured_command() {
    let fixture = Fixture::new();
    fixture.signal(HOOK);
    fixture.respond_with(json!({
        "id": ID, "kind": KIND, "subject": HOOK, "state": "consumed", "requester": "adapter:sentinel",
        "purpose": "printf other >>\"$RESULT\"",
        "decision_note": "printf other >>\"$RESULT\""
    }));
    fixture.watch();
    assert_eq!(fixture.executions(), "configured\n");
}
