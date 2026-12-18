use std::fs;

use oxidepm_time::{SignedDuration, Timestamp};
use oxidepm_runtime_testkit::{Adapter, Env};
use serde_json::Value;

fn guard() -> Env {
    let mut env = Env::bare(&[]);
    env.install(&Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-guard"),
    ));
    env
}

fn write_report(env: &Env, name: &str, age_minutes: i64, body: &str) {
    let directory = env.adapter_state_dir("guard").join("chunks");
    fs::create_dir_all(&directory).unwrap();
    let time = Timestamp::now() - SignedDuration::from_mins(age_minutes);
    fs::write(
        directory.join(name),
        format!(
            "generated={} command=/usr/bin/btrfs filesystem usage -b /mnt/build\n{body}",
            time.rfc3339_plus00()
        ),
    )
    .unwrap();
}

#[test]
fn shows_fresh_reports_as_helper_output() {
    let env = guard();
    write_report(&env, "build-usage.txt", 1, "Device allocated: 200\n");
    let reply = env.cli(&["guard", "space", "--chunks"]);
    assert_eq!(reply.code, 0, "{}", reply.all());
    assert!(reply.stdout.contains("Helper output: build-usage.txt"));
    assert!(reply.stdout.contains("Device allocated: 200\n"));
}

#[test]
fn uses_only_fresh_timestamps() {
    let env = guard();
    write_report(&env, "past-usage.txt", 16, "old\n");
    write_report(&env, "future-usage.txt", -1, "future\n");
    write_report(&env, "build-usage.txt", 14, "current\n");
    let reply = env.cli(&["guard", "space", "--chunks", "--json"]);
    assert_eq!(reply.code, 0, "{}", reply.all());
    let json: Value = serde_json::from_str(&reply.stdout).unwrap();
    let reports = json["result"]["chunks"].as_object().unwrap();
    assert_eq!(reports.len(), 1);
    assert!(reports["build-usage.txt"]
        .as_str()
        .unwrap()
        .ends_with("current\n"));
}

#[test]
fn strips_controls_and_limits_the_display_to_64_kib() {
    let env = guard();
    let large = "é".repeat(64 * 1024);
    write_report(
        &env,
        "build-usage.txt",
        1,
        &format!("before\x1b[31m\x00\t\r\u{009b}\nafter\n{large}end"),
    );
    let reply = env.cli(&["guard", "space", "--chunks", "--json"]);
    assert_eq!(reply.code, 0, "{}", reply.all());
    let json: Value = serde_json::from_str(&reply.stdout).unwrap();
    let report = json["result"]["chunks"]["build-usage.txt"]
        .as_str()
        .unwrap();
    assert!(report.len() <= 64 * 1024);
    assert!(report.len() > 64 * 1024 - 16);
    assert!(report.contains("before[31m\nafter\n"));
    assert!(!report.chars().any(|ch| ch != '\n' && ch.is_control()));
    assert!(!report.ends_with("end"));
}

#[test]
fn gives_setup_instructions_when_reports_are_unavailable() {
    let env = guard();
    for stale in [false, true] {
        if stale {
            write_report(&env, "build-usage.txt", 16, "old\n");
        }
        let reply = env.cli(&["guard", "space", "--chunks"]);
        assert_eq!(reply.code, 0, "{}", reply.all());
        assert!(reply.stdout.contains("not available"));
        assert!(reply.stdout.contains("guard space --sudoers --user"));
        assert!(reply.stdout.contains("guard-btrfs-chunks"));
    }
}

#[test]
fn ignores_nonregular_files_and_invalid_headers() {
    let env = guard();
    write_report(&env, "build-usage.txt", 1, "current\n");
    let directory = env.adapter_state_dir("guard").join("chunks");
    std::os::unix::fs::symlink("build-usage.txt", directory.join("alias-usage.txt")).unwrap();
    fs::create_dir(directory.join("directory-usage.txt")).unwrap();
    fs::write(
        directory.join("invalid-usage.txt"),
        "generated=yesterday command=test\n",
    )
    .unwrap();
    let reply = env.cli(&["guard", "space", "--chunks", "--json"]);
    assert_eq!(reply.code, 0, "{}", reply.all());
    let json: Value = serde_json::from_str(&reply.stdout).unwrap();
    assert_eq!(json["result"]["chunks"].as_object().unwrap().len(), 1);
}

#[test]
fn helper_checks_and_runs_only_the_fixed_invocations() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let root = tempfile::tempdir().unwrap();
    let bin = root.path();
    let candidate = serde_json::json!({
        "result": {
            "sudoers": "# Guard btrfs sudoers rule\n",
            "rules": [
                {"name": "build", "kind": "usage", "path": "/mnt/build"},
                {"name": "build", "kind": "device-stats", "path": "/mnt/build"},
                {"name": "lane", "kind": "compsize", "path": "/mnt/build/lane"},
            ]
        }
    });
    fs::write(bin.join("candidate"), candidate.to_string()).unwrap();
    for (name, body) in [
        ("oxidepm", "cat -- \"$FIXTURE/candidate\"\n"),
        (
            "sudo",
            r#"printf '<%s>' "$@" >> "$FIXTURE/calls"
printf '\n' >> "$FIXTURE/calls"
if [[ -e $FIXTURE/missing ]]; then exit 1; fi
if [[ $2 == -l ]]; then exit 0; fi
if [[ -e $FIXTURE/failure ]]; then
    printf 'incomplete\n'
    exit 1
fi
printf 'sample counter\n'
"#,
        ),
    ] {
        let path = bin.join(name);
        fs::write(&path, format!("#!/usr/bin/env bash\n{body}")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut paths = vec![bin.to_owned()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let state = bin.join("state");
    let invoke = |args: &[&str]| {
        fs::write(bin.join("calls"), "").unwrap();
        Command::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tools/guard-btrfs-chunks"
        ))
        .args(args)
        .env("PATH", std::env::join_paths(&paths).unwrap())
        .env("FIXTURE", bin)
        .env("STATE", &state)
        .output()
        .unwrap()
    };

    let checks = concat!(
        "<-n><-l></usr/bin/btrfs><filesystem><usage><-b></mnt/build>\n",
        "<-n><-l></usr/bin/btrfs><device><stats></mnt/build>\n",
        "<-n><-l></usr/bin/compsize><-x><-b></mnt/build/lane>\n"
    );
    fs::write(bin.join("missing"), "").unwrap();
    for args in [&["--check"][..], &[][..]] {
        let result = invoke(args);
        assert!(result.status.success(), "{result:?}");
        let text = String::from_utf8(result.stdout).unwrap();
        assert_eq!(text.matches("MISSING ").count(), 3);
        assert!(text.contains("not installed"));
        assert!(text.ends_with("# Guard btrfs sudoers rule\n"));
        assert_eq!(fs::read_to_string(bin.join("calls")).unwrap(), checks);
        assert!(!state.exists());
    }
    fs::remove_file(bin.join("missing")).unwrap();

    let result = invoke(&["--check"]);
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        String::from_utf8_lossy(&result.stdout)
            .matches("ok ")
            .count(),
        3
    );
    assert_eq!(fs::read_to_string(bin.join("calls")).unwrap(), checks);

    let result = invoke(&[]);
    assert!(result.status.success(), "{result:?}");
    let calls = fs::read_to_string(bin.join("calls")).unwrap();
    assert_eq!(
        calls.lines().step_by(2).collect::<Vec<_>>(),
        checks.lines().collect::<Vec<_>>()
    );
    assert_eq!(
        calls.lines().skip(1).step_by(2).collect::<Vec<_>>(),
        checks.replace("<-l>", "").lines().collect::<Vec<_>>()
    );
    let directory = state.join("chunks");
    let path = directory.join("build-usage.txt");
    let report = fs::read_to_string(&path).unwrap();
    assert!(report.starts_with("generated="));
    assert!(report
        .ends_with(" command=/usr/bin/btrfs filesystem usage -b /mnt/build\nsample counter\n"));
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 3);

    fs::write(bin.join("failure"), "").unwrap();
    assert!(!invoke(&[]).status.success());
    assert_eq!(fs::read_to_string(path).unwrap(), report);
    assert_eq!(fs::read_dir(directory).unwrap().count(), 3);
}
