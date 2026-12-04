#[allow(dead_code)]
mod support;

use std::fs;

use oxidepm_runtime_testkit::{wait_for, Adapter, Env};
use serde_json::{json, Value};

#[test]
fn accepts_the_read_grant_and_scans_only_accessible_repositories() {
    let env = Env::bare(&[]);
    let adapter = Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-sentinel-scan"),
    );
    let package = adapter.package();
    let archive = env.dir.path().join("sentinel-scan.tar.gz");
    fs::write(&archive, package.archive).unwrap();
    let imported = env.cli_raw(&[
        "adapter",
        "import",
        archive.to_str().unwrap(),
        "--sha256",
        &package.archive_sha,
    ]);
    assert_eq!(imported.code, 0, "{}", imported.all());
    let state = env.adapter_state_dir("sentinel-scan");
    let allowed = env.project().join("permitted");
    let private = env.home.join("private");
    for repo in [&allowed, &private] {
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(
            repo.join(".git/config"),
            b"[core]\nrepositoryformatversion = 0\n",
        )
        .unwrap();
    }
    fs::write(
        state.join("config.toml"),
        format!(
            "poll_interval_secs = 3600\n[[repos]]\nlabel = 'permitted'\npath = {:?}\n[[repos]]\nlabel = 'private'\npath = {:?}\n",
            allowed.to_str().unwrap(), private.to_str().unwrap()
        ),
    ).unwrap();

    let sandbox = env.rpc(json!({"type": "daemon_status"}));
    let enabled = env.cli_raw(&[
        "adapter",
        "enable",
        "sentinel-scan",
        "--accept",
        &package.fingerprint,
    ]);
    if sandbox["sandbox"]["landlock_unix_connect"] == false {
        assert_ne!(enabled.code, 0, "{}", enabled.all());
        assert!(
            enabled
                .all()
                .contains("requires the sandbox to enforce network"),
            "{}",
            enabled.all()
        );
        return;
    }
    assert_eq!(
        enabled.code,
        0,
        "{}\n{}",
        enabled.all(),
        env.daemon_stderr()
    );
    let found = wait_for(15, || {
        let run = env.cli_raw(&["--json", "sentinel-scan", "status"]);
        if run.code != 0 {
            return false;
        }
        let data: Value = serde_json::from_str(&run.stdout).unwrap();
        data["result"]["refused"] == json!(["private"])
    });
    assert!(found, "{}", env.daemon_stderr());

    fs::write(
        allowed.join(".git/config"),
        b"[remote \"origin\"]\nurl = https://fixture-user:fixture-pass@example.invalid/project?fixture-query\n",
    ).unwrap();
    let run = env.cli_raw(&["sentinel-scan", "scan-now"]);
    assert_eq!(run.code, 0, "{}", run.all());
    let items = env.cli_raw(&["--json", "sentinel-scan", "items"]);
    assert_eq!(items.code, 0, "{}", items.all());
    let data: Value = serde_json::from_str(&items.stdout).unwrap();
    let items = data["result"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["kind"], "repo_remote_added");
    assert_eq!(items[0]["subject"], "permitted/origin");
    let stderr = env.daemon_stderr();
    for secret in [
        "fixture-user",
        "fixture-pass",
        "fixture-query",
        "example.invalid",
    ] {
        assert!(!stderr.contains(secret));
    }

    let setup = |args: &[&str]| {
        assert!(
            support::git_command(&allowed)
                .args(args)
                .output()
                .unwrap()
                .status
                .success(),
            "Git fixture setup failed"
        );
    };
    setup(&["init", "-q", "-b", "main"]);
    let secret = ["-----", "BEGIN ", "PRIVATE", " KEY", "-----"].concat();
    let payload = "disposable fixture line";
    fs::write(allowed.join("fixture.txt"), format!("{secret} {payload}\n")).unwrap();
    setup(&["add", "fixture.txt"]);
    setup(&["commit", "-qm", "Fixture"]);
    let scan = env.cli_raw(&["sentinel-scan", "scan-now"]);
    assert_eq!(scan.code, 0, "{}", scan.all());
    let items = env.cli_raw(&["--json", "sentinel-scan", "items"]);
    assert_eq!(items.code, 0);
    assert!(items.stdout.contains("leak:private_key"));
    for result in [scan.all(), items.all(), env.daemon_stderr()] {
        assert!(!result.contains(&secret));
        assert!(!result.contains(payload));
    }
}
