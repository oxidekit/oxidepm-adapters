mod common;

use std::fs;

use common::row;
use oxidepm_adapter_ledger::RowState;
use oxidepm_runtime_testkit::{Adapter, Env, Run};
use serde_json::{json, Value};

fn setup() -> Option<Env> {
    let env = Env::bare(&[]);
    let adapter = Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-ledger"),
    );
    let package = adapter.package();
    let archive = env.dir.path().join("ledger.tar.gz");
    fs::write(&archive, package.archive).unwrap();
    let imported = env.cli_raw(&[
        "adapter",
        "import",
        archive.to_str().unwrap(),
        "--sha256",
        &package.archive_sha,
    ]);
    assert_eq!(imported.code, 0, "{}", imported.all());

    let status = env.rpc(json!({"type": "daemon_status"}));
    let enforced = status["sandbox"]["landlock_unix_connect"]
        .as_bool()
        .unwrap();
    let enable = env.cli_raw(&[
        "adapter",
        "enable",
        "ledger",
        "--accept",
        &package.fingerprint,
    ]);
    if !enforced {
        assert_ne!(enable.code, 0, "{}", enable.all());
        assert!(
            enable
                .all()
                .contains("requires the sandbox to enforce network"),
            "{}",
            enable.all()
        );
        return None;
    }
    assert_eq!(enable.code, 0, "{}\n{}", enable.all(), env.daemon_stderr());
    Some(env)
}

fn invoke(env: &Env, options: &[&str], argv: &[&str]) -> Run {
    let mut args = vec!["--json"];
    args.extend_from_slice(options);
    args.push("ledger");
    args.extend_from_slice(argv);
    env.cli_raw(&args)
}

fn result(run: Run) -> Value {
    assert_eq!(run.code, 0, "{}", run.all());
    serde_json::from_str::<Value>(&run.stdout).unwrap()["result"].clone()
}

#[test]
fn relayed_verbs_change_show_undo_and_verify_a_ledger() {
    let Some(env) = setup() else { return };
    let mut item = row("build", 5, 3, RowState::Running);
    let original = serde_json::to_string(&item).unwrap();
    let name = "roadmap";

    assert_eq!(result(invoke(&env, &[], &["show", name]))["percent"], 0);
    let preview = result(invoke(&env, &["--dry-run"], &["add", name, &original]));
    assert_eq!(preview["dry_run"], true);
    assert!(!env.adapter_state_dir("ledger").join("ledgers").exists());
    result(invoke(&env, &[], &["add", name, &original]));

    item.steps = 10;
    result(invoke(
        &env,
        &[],
        &["set", name, &serde_json::to_string(&item).unwrap()],
    ));
    let show = result(invoke(&env, &[], &["show", name]));
    assert_eq!(show["percent"], 100);
    assert_eq!(show["rows"][0]["steps"], 10);
    assert!(env
        .cli_raw(&["ledger", "show", name])
        .stdout
        .contains("100%"));

    result(invoke(&env, &[], &["undo", name, "build"]));
    let show = result(invoke(&env, &[], &["show", name]));
    assert_eq!(show["percent"], 30);
    assert_eq!(show["rows"][0]["steps"], 3);
    let history = result(invoke(&env, &[], &["history", name, "--after", "1"]));
    let records = history["records"].as_array().unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[1]["entry"]["operation"], "undo");
    assert_eq!(result(invoke(&env, &[], &["verify", name]))["records"], 3);

    let path = env
        .adapter_state_dir("ledger")
        .join("ledgers/roadmap/history.jsonl");
    let bytes = fs::read_to_string(&path).unwrap();
    fs::write(&path, bytes.replacen("Build the test fixture", "Edited", 1)).unwrap();
    let verify = env.cli_raw(&["ledger", "verify", name]);
    assert_eq!(verify.code, 1, "{}", verify.all());
    assert!(verify.stderr.contains("history line 1"), "{}", verify.all());
}
