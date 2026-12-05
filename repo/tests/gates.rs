mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

use oxidepm_adapter_repo::{glob_matches, RepoCommands};
use serde_json::{json, Value};
use support::{configure, git, Fixture, Service};

fn gate(fixture: &Fixture, args: &[&str]) -> Value {
    RepoCommands::new(&fixture.state).gates(args).unwrap()
}

#[test]
fn touched_frozen_file_is_a_violation_with_the_rule() {
    let fixture = Fixture::new();
    fixture.commit_file("src/public.rs", "pub fn first() {}\n");
    fixture.configure("frozen = [\"src/**\"]");
    let result = gate(&fixture, &["frozen", "example", "--json"]);
    assert_eq!(result["ok"], false);
    assert_eq!(
        result["violations"],
        json!([{"path":"src/public.rs","rule":"src/**"}])
    );
}

#[test]
fn untouched_range_is_ok() {
    let fixture = Fixture::new();
    fixture.commit_file("other", "more");
    fixture.configure("frozen = [\"README\"]");
    let result = gate(&fixture, &["frozen", "example", "--range", "HEAD^..HEAD"]);
    assert_eq!(result["ok"], true);
    assert_eq!(result["checked"], 1);
    assert_eq!(result["range"], "HEAD^..HEAD");
}

#[test]
fn over_ceiling_module_is_reported_and_total_summed() {
    let fixture = Fixture::new();
    fixture.commit_file("src/module/main.rs", "a\nb\nc");
    fixture.commit_file("src/other.rs", "d\n");
    fixture.configure(
        r#"ceilings = [
        { glob = "src/module/**", max_lines = 2 },
        { glob = "src/**", max_lines = 5 },
    ]
    total_max_lines = 4"#,
    );
    let result = gate(&fixture, &["size", "example"]);
    assert_eq!(result["ok"], false);
    assert_eq!(
        result["rules"],
        json!([
            {"glob":"src/module/**","max_lines":2,"lines":3,"over":true},
            {"glob":"src/**","max_lines":5,"lines":1,"over":false}
        ])
    );
    assert_eq!(result["total_lines"], 5);
    assert_eq!(result["total_over"], true);
}

#[test]
fn binary_and_huge_files_are_handled() {
    let fixture = Fixture::new();
    fixture.commit_file("binary", b"one\0two\n");
    fixture.commit_file("huge", vec![b'x'; 2 * 1024 * 1024 + 1]);
    fixture.configure("");
    let result = gate(&fixture, &["size", "example"]);
    assert_eq!(result["binary_files"], json!(["binary"]));
    assert_eq!(result["oversized_files"], json!(["huge"]));
    assert_eq!(result["total_lines"], 1);
    assert_eq!(result["ok"], false);
}

#[test]
fn verdict_json_is_stable() {
    let fixture = Fixture::new();
    fixture.commit_file("README", "changed");
    fixture.configure("frozen = [\"README\"]");
    let golden: Value = serde_json::from_str(include_str!("fixtures/frozen.json")).unwrap();
    assert_eq!(gate(&fixture, &["frozen", "example", "--json"]), golden);
}

#[test]
fn adapter_never_exits_nonzero_for_a_violation() {
    let fixture = Fixture::new();
    fixture.commit_file("README", "changed");
    let Some(service) = Service::start(&fixture.repo, None) else {
        return;
    };
    configure(
        &service.state(),
        &fixture.repo,
        "frozen = [\"README\"]\ntotal_max_lines = 0",
    );
    for verb in ["frozen", "size"] {
        let (run, result) = service.run(&[verb, "example", "--json"]);
        assert_eq!(run.code, 0, "{}", run.all());
        assert_eq!(result["ok"], false);
    }
    let (run, _) = service.run(&["size", "unknown"]);
    assert_eq!(run.code, 2, "{}", run.all());
}

#[test]
fn repo_with_fsmonitor_or_external_diff_is_refused() {
    let fixture = Fixture::new();
    fixture.configure("");
    for key in [
        "core.fsmonitor",
        "core.sshCommand",
        "core.pager",
        "diff.external",
        "filter.example.process",
        "extensions.unknown",
    ] {
        git(&fixture.repo, ["config", key, "example"]);
        let error = RepoCommands::new(&fixture.state)
            .gates(&["size", "example"])
            .unwrap_err();
        assert!(error.contains(&key.to_ascii_lowercase()), "{error}");
        git(&fixture.repo, ["config", "--unset", key]);
    }
}

#[test]
fn hostile_path_names_with_newlines_are_kept_intact_with_dash_z() {
    let fixture = Fixture::new();
    fixture.commit_file("dir/name\nwith\ttabs", "more");
    fixture.configure("frozen = [\"dir/**\"]");
    let frozen = gate(&fixture, &["frozen", "example"]);
    assert_eq!(frozen["violations"][0]["path"], "dir/name\nwith\ttabs");
    let size = gate(&fixture, &["size", "example"]);
    assert_eq!(size["total_lines"], 2);
}

#[test]
fn git_runner_clears_environment_and_disables_hooks() {
    if let Some(state) = std::env::var_os("REPO_FIXTURE_STATE") {
        let result = RepoCommands::new(&PathBuf::from(state))
            .gates(&["size", "example"])
            .unwrap();
        assert_eq!(result["total_lines"], 1);
        return;
    }
    let fixture = Fixture::new();
    let hooks = fixture.repo.join(".git/hooks");
    let marker = fixture.state.join("called");
    for name in ["post-index-change", "post-checkout", "pre-auto-gc"] {
        let hook = hooks.join(name);
        fs::write(&hook, format!("#!/bin/sh\n: > '{}'\n", marker.display())).unwrap();
        fs::set_permissions(hook, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fixture.configure("");
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "git_runner_clears_environment_and_disables_hooks",
        ])
        .env("REPO_FIXTURE_STATE", &fixture.state)
        .env("GIT_DIR", fixture.state.join("absent"))
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "core.repositoryformatversion")
        .env("GIT_CONFIG_VALUE_0", "999")
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stdout)
    );
    let Some(service) = Service::start(&fixture.repo, None) else {
        return;
    };
    configure(&service.state(), &fixture.repo, "");
    let (run, result) = service.run(&["size", "example"]);
    assert_eq!(run.code, 0, "{}", run.all());
    assert_eq!(result["total_lines"], 1);
    assert!(!marker.exists());
}

#[test]
fn relative_or_unlisted_repo_path_is_refused() {
    let fixture = Fixture::new();
    configure(&fixture.state, std::path::Path::new("repository"), "");
    let commands = RepoCommands::new(&fixture.state);
    assert!(commands
        .gates(&["size", "example"])
        .unwrap_err()
        .contains("absolute"));
    fixture.configure("");
    assert!(commands
        .gates(&["size", fixture.repo.to_str().unwrap()])
        .unwrap_err()
        .contains("configured"));
}

#[test]
fn glob_matcher_table() {
    for (pattern, path, expected) in [
        ("*.rs", "lib.rs", true),
        ("*.rs", "src/lib.rs", false),
        ("**/*.rs", "lib.rs", true),
        ("**/*.rs", "src/deep/lib.rs", true),
        ("src/**/test?.rs", "src/test🦀.rs", true),
        ("src/**/test?.rs", "src/nested/test1.rs", true),
        ("src/**/test?.rs", "src/notest1.rs", false),
        ("src/?", "src//", false),
        ("a[bc]", "ab", false),
        ("a[bc]", "a[bc]", true),
    ] {
        assert_eq!(glob_matches(pattern, path), expected, "{pattern} {path}");
    }
}
