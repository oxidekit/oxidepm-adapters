use std::fs;
use std::path::{Component, Path};

use oxidepm_runtime_testkit::{Adapter, Env};
use serde_json::Value;

const EXAMPLE: &str = include_str!("../sudoers/oxidepm-guard-btrfs.example");

fn lint(text: &str) {
    let mut count = 0;
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        count += 1;
        assert!(
            !line.contains(['*', '?', '[', ']', '\\', ',', '!', ';', '&', '|', '$']),
            "{line}"
        );
        let (user, command) = line.split_once(" ALL=(root) NOPASSWD: NOEXEC: ").unwrap();
        assert!(user.starts_with(|ch: char| ch.is_ascii_lowercase() || ch == '_'));
        assert!(user
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b)));
        let argv: Vec<_> = command.split(' ').collect();
        let path = match argv.as_slice() {
            ["/usr/bin/btrfs", "filesystem", "usage", "-b", path]
            | ["/usr/bin/btrfs", "device", "stats", path]
            | ["/usr/bin/compsize", "-x", "-b", path] => Path::new(path),
            _ => panic!("unexpected rule: {line}"),
        };
        assert!(path.is_absolute(), "{line}");
        assert!(!path.components().any(|part| part == Component::ParentDir));
        assert!(path
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(b)));
    }
    assert!(count > 0);
    for forbidden in ["balance", "scrub", "defrag", "send"] {
        assert!(
            !text.split_ascii_whitespace().any(|word| word == forbidden),
            "{text}"
        );
    }
}

#[test]
fn file_has_only_read_only_rules() {
    match std::env::var_os("OXIDEPM_TEST_SUDOERS_FILE") {
        Some(path) => lint(&fs::read_to_string(path).unwrap()),
        None => lint(EXAMPLE),
    }
}

fn guard(mount: &str) -> Env {
    let mut env = Env::bare(&[]);
    let state = env.adapter_state_dir("guard");
    fs::write(
        state.join("config.toml"),
        format!(
            "[mounts]\nbuild = '{mount}'\n\
             [space.build]\nmount = 'build'\nuuid = '00000000-0000-4000-8000-000000000001'\n"
        ),
    )
    .unwrap();
    env.install(&Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-guard"),
    ));
    env
}

#[test]
fn generates_literal_rules_for_the_configured_mount() {
    let env = guard("/mnt/build");
    let run = env.cli(&["guard", "space", "--sudoers", "--user", "operator"]);
    assert_eq!(run.code, 0, "{}", run.all());
    lint(&run.stdout);
    let lines: Vec<_> = run
        .stdout
        .lines()
        .filter(|line| !line.starts_with('#'))
        .collect();
    assert_eq!(
        lines,
        [
            "operator ALL=(root) NOPASSWD: NOEXEC: /usr/bin/btrfs filesystem usage -b /mnt/build",
            "operator ALL=(root) NOPASSWD: NOEXEC: /usr/bin/btrfs device stats /mnt/build",
        ]
    );
    assert!(run.stdout.contains("Review with visudo -cf"));
    assert!(run.stdout.lines().take(4).eq(EXAMPLE.lines().take(4)));
    let json = env.cli(&[
        "--json",
        "guard",
        "space",
        "--sudoers",
        "--user",
        "operator",
    ]);
    assert_eq!(json.code, 0, "{}", json.all());
    let json: Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!(json["result"]["sudoers"], run.stdout);
}

#[test]
fn refuses_nonliteral_user_names() {
    let env = guard("/mnt/build");
    for user in [
        "",
        "ALL",
        "GROUP",
        "%wheel",
        "#1000",
        "+netgroup",
        "a b",
        "a*",
    ] {
        let run = env.cli(&["guard", "space", "--sudoers", "--user", user]);
        assert_eq!(run.code, 2, "{}", run.all());
        assert!(run.stderr.contains("plain user name"), "{}", run.all());
        assert!(run.stdout.is_empty());
    }
}

#[test]
fn refuses_mount_paths_with_spaces_or_wildcards() {
    for mount in ["/mnt/build area", "/mnt/build*", "/mnt/build?"] {
        let env = guard(mount);
        let run = env.cli(&["guard", "space", "--sudoers", "--user", "operator"]);
        assert_eq!(run.code, 2, "{}", run.all());
        assert!(
            run.stderr.contains("literal absolute path"),
            "{}",
            run.all()
        );
        assert!(run.stdout.is_empty());
    }
}
