use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{json, Value};

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/feeders/feed-guard.sh");
const SENTINEL_SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/feeders/feed-sentinel.sh");
const OLD: &str = r#"{"schema_version":2,"state":"freeze","metrics":{}}"#;

struct Fixture {
    root: tempfile::TempDir,
    home: PathBuf,
}

impl Fixture {
    fn new(outcomes: &str) -> Self {
        Self::with_reply(
            outcomes,
            "guard",
            "status",
            r#"{"schema_version":2,"state":"ok","metrics":{}}"#,
        )
    }

    fn with_reply(outcomes: &str, adapter: &str, verb: &str, result: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("oxidepm-home");
        fs::write(root.path().join("outcomes"), outcomes).unwrap();
        fs::write(root.path().join("adapter"), adapter).unwrap();
        fs::write(root.path().join("verb"), verb).unwrap();
        fs::write(root.path().join("result"), result).unwrap();
        let commands = [
            (
                "oxidepm",
                r#"#!/bin/sh
[ "$#" -eq 3 ] && [ "$1" = --json ] &&
    [ "$2" = "$(cat "$FIXTURE/adapter")" ] && [ "$3" = "$(cat "$FIXTURE/verb")" ] || exit 2
echo call >> "$FIXTURE/calls"
n=$(wc -l < "$FIXTURE/calls")
case $(sed -n "${n}p" "$FIXTURE/outcomes") in
    ok) printf '{"exit_code":0,"result":%s}\n' "$(cat "$FIXTURE/result")" ;;
    invalid) printf '%s\n' 'not JSON' ;;
    object) printf '%s\n' '{"result":{}}' ;;
    *) printf '{"result":%s}\n' "$(cat "$FIXTURE/result")"; exit 1 ;;
esac
"#,
            ),
            (
                "sleep",
                r#"#!/bin/sh
echo "$1" >> "$FIXTURE/sleeps"
[ "$(wc -l < "$FIXTURE/sleeps")" -lt 8 ]
"#,
            ),
        ];
        for (name, script) in commands {
            let path = root.path().join(name);
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self { root, home }
    }

    fn machine(&self) -> PathBuf {
        self.home.join("adapters/state/ui-web/sources/machine.json")
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_script(SCRIPT, args)
    }

    fn run_script(&self, script: &str, args: &[&str]) -> Output {
        let output = Command::new("timeout")
            .args(["10", "sh", script])
            .args(args)
            .env("HOME", self.root.path())
            .env("OXIDEPM_HOME", &self.home)
            .env("FIXTURE", self.root.path())
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.root.path().display()),
            )
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        output
    }

    fn count(&self, name: &str) -> String {
        fs::read_to_string(self.root.path().join(name)).unwrap()
    }

    fn write_old(&self) -> File {
        let path = self.machine();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, OLD).unwrap();
        File::open(path).unwrap()
    }
}

#[test]
fn writes_the_file_atomically_with_mode_600() {
    let fixture = Fixture::new("fail\nok\nfail\nfail\nfail\n");
    let mut old = fixture.write_old();
    fixture.run(&["7"]);
    assert_eq!(fixture.count("calls").lines().count(), 5);
    assert_eq!(fixture.count("sleeps"), "7\n7\n7\n7\n");

    let path = fixture.machine();
    let meta = fs::metadata(&path).unwrap();
    assert_eq!(meta.mode() & 0o777, 0o600);
    assert_ne!(meta.ino(), old.metadata().unwrap().ino());
    let mut previous = String::new();
    old.read_to_string(&mut previous).unwrap();
    assert_eq!(previous, OLD);
    let value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        value,
        json!({"schema_version": 2, "state": "ok", "metrics": {}})
    );
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn stops_after_three_failures_and_leaves_the_old_file_to_go_stale() {
    let fixture = Fixture::new("fail\ninvalid\nfail\n");
    let old = fixture.write_old();
    old.set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        .unwrap();
    let modified = old.metadata().unwrap().modified().unwrap();
    fixture.run(&[]);
    assert_eq!(fixture.count("calls").lines().count(), 3);
    assert_eq!(fixture.count("sleeps"), "15\n15\n");
    let path = fixture.machine();
    assert_eq!(fs::read_to_string(&path).unwrap(), OLD);
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn creates_the_directory_private() {
    let fixture = Fixture::new("ok\nfail\nfail\nfail\n");
    let path = fixture.machine();
    assert!(!path.parent().unwrap().exists());
    fixture.run(&[]);
    assert!(path.is_file());
    let permissions = fs::metadata(path.parent().unwrap()).unwrap().permissions();
    assert_eq!(permissions.mode() & 0o777, 0o700);
}

#[test]
fn sentinel_publishes_an_array_and_keeps_the_last_good_file() {
    let sentinel = r#"[{"id":"tree_ram:17","feedback":null,"value":42}]"#;
    let fixture = Fixture::with_reply(
        "fail\nok\nobject\ninvalid\nfail\n",
        "sentinel",
        "items",
        sentinel,
    );
    let path = fixture
        .home
        .join("adapters/state/ui-web/sources/items.json");
    let output = fixture.run_script(SENTINEL_SCRIPT, &[]);
    assert!(String::from_utf8_lossy(&output.stderr).contains("after three attempts"));
    assert_eq!(fixture.count("calls").lines().count(), 5);
    assert_eq!(fixture.count("sleeps"), "10\n10\n10\n10\n");
    let contents: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(contents, serde_json::from_str::<Value>(sentinel).unwrap());
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    assert_eq!(
        fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
        0o700
    );
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn sentinel_keeps_the_previous_timestamp_when_all_polls_fail() {
    let fixture = Fixture::with_reply("object\ninvalid\nfail\n", "sentinel", "items", "[]");
    let path = fixture
        .home
        .join("adapters/state/ui-web/sources/items.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "[]").unwrap();
    let old = File::open(&path).unwrap();
    old.set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        .unwrap();
    let previous = old.metadata().unwrap();
    fixture.run_script(SENTINEL_SCRIPT, &["7"]);
    assert_eq!(fixture.count("calls").lines().count(), 3);
    assert_eq!(fixture.count("sleeps"), "7\n7\n");
    let metadata = fs::metadata(&path).unwrap();
    assert_eq!(metadata.ino(), previous.ino());
    assert_eq!(metadata.modified().unwrap(), previous.modified().unwrap());
    assert_eq!(fs::read_to_string(path).unwrap(), "[]");
}
