use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{json, Value};

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/feeders/feed-guard.sh");
const OLD: &str = r#"{"schema_version":2,"state":"freeze","metrics":{}}"#;

struct Fixture {
    root: tempfile::TempDir,
    home: PathBuf,
}

impl Fixture {
    fn new(outcomes: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("oxidepm-home");
        fs::write(root.path().join("outcomes"), outcomes).unwrap();
        let commands = [
            (
                "oxidepm",
                r#"#!/bin/sh
[ "$#" -eq 3 ] && [ "$1" = --json ] && [ "$2" = guard ] && [ "$3" = status ] || exit 2
echo call >> "$FIXTURE/calls"
n=$(wc -l < "$FIXTURE/calls")
case $(sed -n "${n}p" "$FIXTURE/outcomes") in
    ok) printf '%s\n' '{"exit_code":0,"result":{"schema_version":2,"state":"ok","metrics":{}}}' ;;
    invalid) printf '%s\n' 'not JSON' ;;
    *) printf '%s\n' '{"result":{"schema_version":2,"state":"ok","metrics":{}}}'; exit 1 ;;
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
        let output = Command::new("timeout")
            .args(["10", "sh", SCRIPT])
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
