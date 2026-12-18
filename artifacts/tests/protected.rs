use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use oxidepm_adapter_artifacts::protect::{self, Reply, EXIT_PROTECTED};
use oxidepm_adapter_artifacts::rules::{clean_pattern, Compiled, Rule};
use oxidepm_adapter_artifacts::store::{parse, Store};
use oxidepm_adapter_proto::messages::ActorView;

fn human() -> ActorView {
    ActorView {
        class: "human".into(),
        label: "operator".into(),
    }
}

fn add(store: &Store, pattern: &str) -> std::io::Result<Reply> {
    protect::add(
        store,
        &human(),
        false,
        &[pattern, "--reason", "keep the evidence"],
    )
}

fn judged(store: &Store, cwd: &Path, paths: &[&str]) -> Reply {
    protect::check(store, cwd, paths).unwrap()
}

fn is_protected(store: &Store, cwd: &Path, path: &str) -> bool {
    let reply = judged(store, cwd, &[path]);
    assert_eq!(
        reply.exit_code == EXIT_PROTECTED,
        reply.data["protected"] == true
    );
    reply.exit_code == EXIT_PROTECTED
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    store: Store,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir(root.join("state")).unwrap();
    let store = Store::open(&root.join("state"));
    Fixture {
        _dir: dir,
        root,
        store,
    }
}

fn kind(error: std::io::Error) -> std::io::ErrorKind {
    error.kind()
}

#[test]
fn rules_are_added_listed_and_survive_a_restart() {
    let fx = fixture();
    let reply = add(&fx.store, "/data/evidence").unwrap();
    assert_eq!(reply.exit_code, 0);
    add(&fx.store, "/data/logs/**/keep").unwrap();
    let listed = protect::list(&fx.store).unwrap();
    assert_eq!(listed.data["rules"].as_array().unwrap().len(), 2);
    assert!(listed.text.contains("/data/evidence"));
    assert!(listed.text.contains("keep the evidence"));

    let reopened = Store::open(&fx.root.join("state"));
    let again = protect::list(&reopened).unwrap();
    assert_eq!(again.data, listed.data);
    assert_eq!(protect::verify(&reopened).unwrap().data["records"], 2);
    let mode = fs::metadata(fx.root.join("state/protected/protected.toml"))
        .unwrap()
        .permissions();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
        0o600
    );
}

#[test]
fn an_empty_list_is_listed_and_verified_without_creating_files() {
    let fx = fixture();
    assert!(protect::list(&fx.store)
        .unwrap()
        .text
        .contains("No protected"));
    assert_eq!(protect::verify(&fx.store).unwrap().data["records"], 0);
    assert!(!fx.root.join("state/protected").exists());
    let preview = protect::add(
        &fx.store,
        &human(),
        true,
        &["/data/x", "--reason", "preview"],
    )
    .unwrap();
    assert_eq!(preview.data["dry_run"], true);
    assert!(!fx.root.join("state/protected").exists());
}

#[test]
fn export_text_round_trips() {
    let fx = fixture();
    add(&fx.store, "/data/evidence").unwrap();
    protect::add(
        &fx.store,
        &human(),
        false,
        &[
            "/srv/*/out",
            "--reason",
            "quotes \" and = signs",
            "--owner",
            "team-a",
        ],
    )
    .unwrap();
    let exported = protect::export(&fx.store).unwrap().text;
    let parsed = parse(&exported).unwrap();
    let listed = protect::list(&fx.store).unwrap();
    assert_eq!(serde_json::to_value(&parsed).unwrap(), listed.data["rules"]);
    assert_eq!(parsed.len(), 2);
    assert!(parsed.iter().any(|rule| rule.owner == "team-a"));
    assert_eq!(
        fs::read_to_string(fx.root.join("state/protected/protected.toml")).unwrap(),
        exported
    );
    assert!(parse("[[rule]]\nid = \"r-00000000\"\npattern = \"/a\"\nreason = \"x\"\nowner = \"o\"\nadded_at = 1\n").is_err());
}

#[test]
fn duplicates_and_bad_rules_are_refused() {
    let fx = fixture();
    add(&fx.store, "/data/evidence").unwrap();
    let duplicate = add(&fx.store, "/data//evidence/./").unwrap_err();
    assert!(duplicate.to_string().contains("already protected"));
    for (pattern, reason) in [
        ("/", "x"),
        ("/**", "x"),
        ("/*", "x"),
        ("relative/path", "x"),
        ("", "x"),
        ("/a/[b]", "x"),
        ("/a/{b,c}", "x"),
        ("/a/*/../b", "x"),
        ("/data/x", ""),
        ("/data/x", "two\nlines"),
    ] {
        let refused = protect::add(&fx.store, &human(), false, &[pattern, "--reason", reason]);
        assert!(refused.is_err(), "{pattern:?} {reason:?}");
    }
    assert!(protect::add(&fx.store, &human(), false, &["/data/x"]).is_err());
    assert!(protect::add(
        &fx.store,
        &human(),
        false,
        &["/data/x", "--reason", "r", "--owner", "bad owner"]
    )
    .is_err());
    assert_eq!(
        protect::list(&fx.store).unwrap().data["rules"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn rule_limits_are_enforced() {
    let fx = fixture();
    let long = format!("/{}", "a".repeat(1024));
    assert!(add(&fx.store, &long).is_err());
    let longest = format!("/{}", "a".repeat(1023));
    add(&fx.store, &longest).unwrap();
    let reason = "r".repeat(257);
    assert!(protect::add(
        &fx.store,
        &human(),
        false,
        &["/data/x", "--reason", &reason]
    )
    .is_err());
    let reason = "r".repeat(256);
    protect::add(
        &fx.store,
        &human(),
        false,
        &["/data/x", "--reason", &reason],
    )
    .unwrap();
    let owner = "o".repeat(33);
    assert!(protect::add(
        &fx.store,
        &human(),
        false,
        &["/data/y", "--reason", "r", "--owner", &owner]
    )
    .is_err());
    for number in 0..510 {
        add(&fx.store, &format!("/data/set/{number}")).unwrap();
    }
    assert_eq!(protect::verify(&fx.store).unwrap().data["rules"], 512);
    let refused = add(&fx.store, "/data/one-too-many").unwrap_err();
    assert!(refused.to_string().contains("most rules"));
    assert_eq!(protect::verify(&fx.store).unwrap().data["rules"], 512);
}

#[test]
fn only_a_human_may_add() {
    let fx = fixture();
    let agent = ActorView {
        class: "ai".into(),
        label: "builder".into(),
    };
    let denied = protect::add(&fx.store, &agent, false, &["/data/x", "--reason", "r"]).unwrap_err();
    assert_eq!(kind(denied), std::io::ErrorKind::PermissionDenied);
    assert!(!fx.root.join("state/protected").exists());
}

#[test]
fn paths_match_by_whole_components() {
    let fx = fixture();
    let cwd = &fx.root;
    add(&fx.store, "/a/b").unwrap();
    add(&fx.store, "/g/*/keep").unwrap();
    add(&fx.store, "/h/**/deep").unwrap();
    add(&fx.store, "/q/f?le").unwrap();
    for (path, expected) in [
        ("/a/b", true),
        ("/a/b/", true),
        ("/a/b/c/d", true),
        ("/a/bc", false),
        ("/a/bc/d", false),
        ("/a", false),
        ("/ab", false),
        ("/a/b/../c", false),
        ("/a/c/../b/x", true),
        ("/g/one/keep", true),
        ("/g/one/keep/inner/file", true),
        ("/g/one/two/keep", false),
        ("/g/keep", false),
        ("/g/one/keeper", false),
        ("/h/deep", true),
        ("/h/x/y/deep/z", true),
        ("/h/x/deeper", false),
        ("/q/file", true),
        ("/q/fle", false),
        ("/q/fiile", false),
    ] {
        assert_eq!(is_protected(&fx.store, cwd, path), expected, "{path}");
    }
}

#[test]
fn escapes_do_not_get_past_a_rule() {
    let fx = fixture();
    let root = &fx.root;
    let secret = root.join("evidence");
    fs::create_dir_all(secret.join("inner")).unwrap();
    fs::write(secret.join("inner/file"), "x").unwrap();
    fs::create_dir(root.join("open")).unwrap();
    fs::create_dir(root.join("open/deeper")).unwrap();
    add(&fx.store, secret.to_str().unwrap()).unwrap();

    // a symlink in an unprotected directory that points into a protected one
    symlink(secret.join("inner"), root.join("open/link")).unwrap();
    assert!(is_protected(&fx.store, root, "open/link"));
    assert!(is_protected(&fx.store, root, "open/link/file"));
    let reply = judged(&fx.store, root, &["open/link/file"]);
    assert_eq!(reply.data["results"][0]["matched"], "resolved");
    assert_eq!(
        reply.data["results"][0]["resolved"],
        secret.join("inner/file").to_str().unwrap()
    );

    // a relative link and a chain of links
    symlink("../../evidence", root.join("open/deeper/rel")).unwrap();
    symlink("deeper/rel", root.join("open/chain")).unwrap();
    assert!(is_protected(&fx.store, root, "open/chain/inner"));

    // a dotdot that is only harmless when read as text
    assert!(is_protected(&fx.store, root, "open/link/../inner/file"));
    assert!(is_protected(
        &fx.store,
        root,
        "open/deeper/rel/../evidence/inner"
    ));
    assert!(!is_protected(&fx.store, root, "open/deeper/../open"));

    // a target that does not exist yet, below a protected directory or a link to one
    assert!(is_protected(&fx.store, root, "evidence/new/file"));
    assert!(is_protected(&fx.store, root, "open/link/not/yet/here"));
    assert!(is_protected(&fx.store, root, "open/link/missing/../later"));
    symlink(secret.join("will-exist"), root.join("open/dangling")).unwrap();
    assert!(is_protected(&fx.store, root, "open/dangling"));

    // trailing slashes, repeated slashes and a relative start
    let absolute = format!("{}//evidence///", root.display());
    assert!(is_protected(&fx.store, root, &absolute));
    assert!(is_protected(&fx.store, &secret, "inner/"));
    assert!(is_protected(
        &fx.store,
        &secret.join("inner"),
        "../inner/file"
    ));
    assert!(is_protected(&fx.store, root, "evidence/."));
    assert!(is_protected(&fx.store, root, "./evidence/./inner"));

    // an unrelated path with a similar name stays free
    fs::create_dir(root.join("evidence2")).unwrap();
    assert!(!is_protected(&fx.store, root, "evidence2"));
    assert!(!is_protected(&fx.store, root, "open"));
    assert!(!is_protected(&fx.store, root, "open/deeper"));
}

#[test]
fn a_symlink_loop_is_reported_and_does_not_hang() {
    let fx = fixture();
    let root = &fx.root;
    fs::create_dir(root.join("evidence")).unwrap();
    add(&fx.store, root.join("evidence").to_str().unwrap()).unwrap();
    symlink("two", root.join("one")).unwrap();
    symlink("one", root.join("two")).unwrap();
    let reply = judged(&fx.store, root, &["one/file"]);
    assert_eq!(reply.exit_code, 0);
    assert_eq!(reply.data["results"][0]["complete"], false);
    assert!(reply.text.contains("could not be fully resolved"));
    // a loop that is first entered through a protected directory is still protected
    symlink("loop", root.join("evidence/loop")).unwrap();
    assert!(is_protected(&fx.store, root, "evidence/loop/x"));
}

#[test]
fn a_rule_given_through_a_link_covers_the_real_directory_too() {
    let fx = fixture();
    let root = &fx.root;
    fs::create_dir_all(root.join("real/evidence")).unwrap();
    symlink(root.join("real"), root.join("alias")).unwrap();
    add(&fx.store, root.join("alias/evidence").to_str().unwrap()).unwrap();
    assert!(is_protected(&fx.store, root, "alias/evidence/x"));
    assert!(is_protected(&fx.store, root, "real/evidence/x"));
    assert!(!is_protected(&fx.store, root, "real/other"));
}

#[test]
fn check_reports_several_paths_and_refuses_empty_input() {
    let fx = fixture();
    add(&fx.store, "/data/evidence").unwrap();
    let reply = judged(&fx.store, &fx.root, &["/data/evidence/a", "/data/free"]);
    assert_eq!(reply.exit_code, EXIT_PROTECTED);
    assert_eq!(reply.data["results"][0]["protected"], true);
    assert_eq!(reply.data["results"][1]["protected"], false);
    assert!(reply.text.contains("protected r-"));
    assert!(reply.text.contains("not protected"));
    assert_eq!(judged(&fx.store, &fx.root, &["/data/free"]).exit_code, 0);
    assert!(protect::check(&fx.store, &fx.root, &[]).is_err());
    assert!(protect::check(&fx.store, &fx.root, &["--bad"]).is_err());
    assert_eq!(judged(&fx.store, &fx.root, &["--", "-odd"]).exit_code, 0);
    assert!(protect::check(&fx.store, &fx.root, &[""]).is_err());
}

#[test]
fn a_hand_edit_of_the_list_or_the_history_is_found() {
    let fx = fixture();
    add(&fx.store, "/data/evidence").unwrap();
    add(&fx.store, "/data/logs").unwrap();
    let list = fx.root.join("state/protected/protected.toml");
    let history = fx.root.join("state/protected/history.jsonl");
    let original = fs::read_to_string(&list).unwrap();

    // dropping a rule from the list does not free the path: nothing answers until it is fixed
    fs::write(&list, original.replace("/data/logs", "/data/other")).unwrap();
    fs::set_permissions(&list, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let verify = protect::verify(&fx.store).unwrap_err();
    assert!(verify.to_string().contains("does not match the history"));
    assert!(protect::check(&fx.store, &fx.root, &["/data/logs/x"]).is_err());
    assert!(add(&fx.store, "/data/new").is_err());
    fs::write(&list, &original).unwrap();
    assert_eq!(protect::verify(&fx.store).unwrap().data["records"], 2);

    let lines = fs::read_to_string(&history).unwrap();
    fs::write(&history, lines.replacen("/data/logs", "/data/nope", 1)).unwrap();
    let error = protect::verify(&fx.store).unwrap_err();
    assert!(error.to_string().contains("history line 2"), "{error}");
    fs::write(&history, lines.lines().next().unwrap().to_string() + "\n").unwrap();
    assert!(protect::verify(&fx.store).is_err());
    fs::write(&history, &lines).unwrap();
    assert_eq!(protect::verify(&fx.store).unwrap().data["rules"], 2);
}

#[test]
fn an_interrupted_write_is_completed_by_the_next_read() {
    let fx = fixture();
    add(&fx.store, "/data/evidence").unwrap();
    let dir = fx.root.join("state/protected");
    // the history has the record, the list copy and the cleanup did not happen
    let list = fs::read_to_string(dir.join("protected.toml")).unwrap();
    let history = fs::read(dir.join("history.jsonl")).unwrap();
    add(&fx.store, "/data/logs").unwrap();
    fs::write(dir.join("protected.toml"), &list).unwrap();
    let last = fs::read(dir.join("history.jsonl")).unwrap();
    fs::write(dir.join("history.pending"), &last[history.len()..]).unwrap();
    fs::set_permissions(
        dir.join("history.pending"),
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    assert!(is_protected(&fx.store, &fx.root, "/data/logs/x"));
    assert!(!dir.join("history.pending").exists());
    assert_eq!(protect::verify(&fx.store).unwrap().data["rules"], 2);
}

#[test]
fn the_state_directory_is_not_followed_through_a_symlink() {
    let fx = fixture();
    let elsewhere = fx.root.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    symlink(&elsewhere, fx.root.join("state/protected")).unwrap();
    assert!(add(&fx.store, "/data/evidence").is_err());
    assert!(protect::list(&fx.store).is_err());
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
}

// A small independent matcher for the fuzz test.
fn glob_part(pattern: &[u8], text: &[u8]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) => (0..=text.len()).any(|n| glob_part(rest, &text[n..])),
        Some((b'?', rest)) => !text.is_empty() && glob_part(rest, &text[1..]),
        Some((c, rest)) => text.first() == Some(c) && glob_part(rest, &text[1..]),
    }
}

fn glob_parts(pattern: &[&str], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => (0..=path.len()).any(|n| glob_parts(rest, &path[n..])),
        Some((part, rest)) => {
            !path.is_empty()
                && glob_part(part.as_bytes(), path[0].as_bytes())
                && glob_parts(rest, &path[1..])
        }
    }
}

fn oracle(rule: &str, path: &str) -> bool {
    let mut clean: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                clean.pop();
            }
            part => clean.push(part),
        }
    }
    let pattern: Vec<&str> = rule.split('/').filter(|part| !part.is_empty()).collect();
    (1..=clean.len()).any(|n| glob_parts(&pattern, &clean[..n]))
}

struct Random(u64);

impl Random {
    fn next(&mut self, below: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) as usize) % below
    }
}

#[test]
fn random_rules_and_paths_never_panic_and_never_match_outside_the_rule() {
    const NAMES: [&str; 8] = ["a", "b", "ab", "bc", "x", "a.b", "b?", "Ab"];
    let mut random = Random(7);
    let mut checked = 0;
    let mut matched = 0;
    for _ in 0..2000 {
        let wild = random.next(2) == 0;
        let mut rule = String::new();
        for _ in 0..1 + random.next(3) {
            rule.push('/');
            let part = match (wild, random.next(6)) {
                (true, 0) => "**".to_string(),
                (true, 1) => "*".to_string(),
                (true, 2) => format!("{}*", NAMES[random.next(NAMES.len())].trim_end_matches('?')),
                (true, 3) => "?b".to_string(),
                _ => NAMES[random.next(NAMES.len())]
                    .trim_end_matches('?')
                    .to_string(),
            };
            rule.push_str(&part);
        }
        let Ok(stored) = clean_pattern(&rule) else {
            continue;
        };
        let rule = Rule::new(&stored, "fuzz", "fuzz", 1).unwrap();
        let compiled = Compiled::new(&rule).unwrap();
        for _ in 0..4 {
            let mut path = String::new();
            for _ in 0..random.next(6) {
                path.push_str(["/", "//", "/./"][random.next(3)]);
                path.push_str(match random.next(9) {
                    0 => "..",
                    n => NAMES[(n - 1) % NAMES.len()].trim_end_matches('?'),
                });
            }
            path.push_str(["", "/", "/."][random.next(3)]);
            if !path.starts_with('/') {
                path.insert(0, '/');
            }
            let expected = oracle(&rule.pattern, &path);
            assert_eq!(
                compiled.matches(Path::new(&path)),
                expected,
                "rule {} path {path}",
                rule.pattern
            );
            checked += 1;
            matched += usize::from(expected);
        }
    }
    assert!(checked > 4000, "{checked}");
    assert!(matched > 100 && matched < checked, "{matched} of {checked}");
}

#[test]
fn glob_rule_covers_symlink_target_alias() {
    let fx = fixture();
    let real_dir = fx.root.join("real/builds");
    fs::create_dir_all(&real_dir).unwrap();
    let pak = real_dir.join("game.pak");
    fs::write(&pak, b"pak-data").unwrap();
    let nested = real_dir.join("deep/sub");
    fs::create_dir_all(&nested).unwrap();
    let deep_file = nested.join("final.pak");
    fs::write(&deep_file, b"deep-data").unwrap();

    let alias = fx.root.join("alias");
    symlink(fx.root.join("real"), &alias).unwrap();

    add(&fx.store, &format!("{}/builds/*.pak", alias.display())).unwrap();
    assert!(
        is_protected(&fx.store, &fx.root, pak.to_str().unwrap()),
        "real target of symlinked glob rule must be protected"
    );

    add(
        &fx.store,
        &format!("{}/builds/**/final.pak", alias.display()),
    )
    .unwrap();
    assert!(
        is_protected(&fx.store, &fx.root, deep_file.to_str().unwrap()),
        "recursive glob rule through symlink alias must protect real target"
    );
}

#[test]
fn protect_list_and_export_stay_within_protocol_frame_budget() {
    let fx = fixture();
    let long_seg = "a".repeat(220);
    let reason = "r".repeat(220);
    for i in 0..300 {
        let pattern = format!("/{long_seg}/{long_seg}/{long_seg}/rule-{i:04}");
        protect::add(&fx.store, &human(), false, &[&pattern, "--reason", &reason]).unwrap();
    }

    let listed = protect::list(&fx.store).unwrap();
    let listed_bytes = serde_json::to_vec(&listed.data).unwrap().len();
    assert!(
        listed_bytes <= 200 * 1024,
        "protect list JSON exceeded frame budget: {listed_bytes}"
    );
    let next = listed.data["next_after"]
        .as_str()
        .expect("protect list must paginate when rules exceed frame budget");
    let second = protect::list_after(&fx.store, Some(next)).unwrap();
    let total_seen = listed.data["rules"].as_array().unwrap().len()
        + second.data["rules"].as_array().unwrap().len();
    assert_eq!(total_seen, 300);
    assert!(second.data["next_after"].is_null());

    let exported = protect::export(&fx.store).unwrap();
    let exported_bytes = serde_json::to_vec(&exported.data).unwrap().len();
    assert!(
        exported_bytes <= 200 * 1024,
        "protect export JSON exceeded frame budget: {exported_bytes}"
    );
    assert_eq!(exported.data["truncated"], true);
    assert_eq!(exported.data["total_rules"], 300);
    assert!(exported.text.contains("rule-0299"));
}
