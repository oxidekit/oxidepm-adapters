use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;

use oxidepm_adapter_kit::scrub::digest_hex;
use oxidepm_adapter_proto::messages::ActorView;
use oxidepm_adapter_secrets::{Error, Policy, SecretsService, State, Target, MAX_FILE_BYTES};
use serde_json::json;

const SAMPLE: &str = r#"
[secret."Build.Token"]
backend = "envfile"
key = "/synthetic/fixture.env#PRIVATE_BACKEND_MARKER"
purpose = "Read fixtures"
apps = ["Sample-App", "@Build"]
exec = ["/opt/fixture/sample", "PRIVATE_ARGV_MARKER"]
"#;

fn write_private(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn load(state: &State) -> Result<Policy<'_>, Error> {
    Policy::load(state)
}

fn actor(class: &str) -> ActorView {
    ActorView {
        class: class.into(),
        label: "fixture".into(),
    }
}

#[test]
fn requires_an_owner_only_regular_policy_and_refuses_symlinks_and_oversize() {
    let dir = tempfile::tempdir().unwrap();
    let state = State::open(dir.path()).unwrap();
    let path = dir.path().join("policy.toml");
    assert_eq!(load(&state).err(), Some(Error::PolicyMissing));
    write_private(&path, SAMPLE.as_bytes());
    for mode in [0o640, 0o620, 0o700, 0o400, 0o4600] {
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(load(&state).err(), Some(Error::PolicyFile));
    }
    fs::remove_file(&path).unwrap();
    let source = dir.path().join("sample");
    write_private(&source, SAMPLE.as_bytes());
    symlink(&source, &path).unwrap();
    assert_eq!(load(&state).err(), Some(Error::PolicyFile));
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert_eq!(load(&state).err(), Some(Error::PolicyFile));
    fs::remove_dir(&path).unwrap();
    write_private(&path, &vec![b' '; MAX_FILE_BYTES + 1]);
    assert_eq!(load(&state).err(), Some(Error::PolicyTooLarge));
    write_private(&path, SAMPLE.as_bytes());
    assert!(load(&state).is_ok());
}

#[test]
fn follows_the_held_state_directory_and_refuses_a_state_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("state");
    let renamed = dir.path().join("previous");
    fs::create_dir(&original).unwrap();
    write_private(&original.join("policy.toml"), SAMPLE.as_bytes());
    let state = State::open(&original).unwrap();
    fs::rename(&original, &renamed).unwrap();
    symlink(&renamed, &original).unwrap();
    assert_eq!(State::open(&original).err(), Some(Error::StateDirectory));
    assert_eq!(
        load(&state).unwrap().digest(),
        digest_hex(SAMPLE.as_bytes())
    );
}

#[test]
fn malformed_ambiguous_and_wildcard_rules_fail_with_fixed_errors() {
    let dir = tempfile::tempdir().unwrap();
    let state = State::open(dir.path()).unwrap();
    let path = dir.path().join("policy.toml");
    for text in [
        format!("{SAMPLE}\nPRIVATE_UNKNOWN_MARKER = 'ignored'"),
        format!("{SAMPLE}\n{SAMPLE}"),
        SAMPLE.replace("Build.Token", "Build.*"),
        SAMPLE.replace("envfile", "unknown"),
        SAMPLE.replace("/synthetic/fixture.env#", "relative.env#"),
        SAMPLE.replace("#PRIVATE_BACKEND_MARKER", "#NOT-A-KEY"),
        SAMPLE.replace("Read fixtures", ""),
        SAMPLE.replace("Read fixtures", "*"),
        SAMPLE.replace("Read fixtures", "read\\nfixtures"),
        SAMPLE.replace("\"Sample-App\", \"@Build\"", ""),
        SAMPLE.replace("@Build", "@*"),
        SAMPLE.replace("@Build", "Sample-App"),
        SAMPLE.replace("/opt/fixture/sample", "relative"),
        SAMPLE.replace("/opt/fixture/sample", "/opt/../sample"),
        SAMPLE.replace("PRIVATE_ARGV_MARKER", "word*"),
        format!("{SAMPLE}\nttl_secs = 3601"),
        format!("{SAMPLE}\nttl_secs = 0"),
        format!("{SAMPLE}\nmax_uses = 0"),
        format!("{SAMPLE}\nmax_uses = 1001"),
        format!("{SAMPLE}\nmin_length = 5"),
        format!("{SAMPLE}\nrotate_length = 7"),
        format!("{SAMPLE}\nrotate_length = 129"),
        format!("{SAMPLE}\ndependants = [\"\"]"),
        format!("{SAMPLE}\ndependants = [\"   \"]"),
        format!("{SAMPLE}\ndependants = [\"{}\"]", "a".repeat(121)),
        format!(
            "{SAMPLE}\ndependants = [{}]",
            (0..17)
                .map(|i| format!("\"dep-{i}\""))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    ] {
        write_private(&path, text.as_bytes());
        let error = load(&state).err().expect("invalid policy");
        assert_eq!(error, Error::InvalidPolicy);
        assert!(!format!("{error:?} {error}").contains("PRIVATE_"));
    }

    // Valid dependants (up to 16 entries, including control text cleaned on display) and
    // rotate_length within min_length..=128 load cleanly, and digest reflects changes.
    let with_rotation = format!(
        "{SAMPLE}\ndependants = [\"keyring unlock\", \"\\u001b[31mbackup\\u202e tool\"]\nrotate_length = 48\n"
    );
    write_private(&path, with_rotation.as_bytes());
    let loaded = load(&state).expect("policy with dependants and rotate_length should load");
    assert_eq!(loaded.digest(), digest_hex(with_rotation.as_bytes()));
    assert_ne!(loaded.digest(), digest_hex(SAMPLE.as_bytes()));

    let max_deps = format!(
        "{SAMPLE}\ndependants = [{}]\nrotate_length = 128\n",
        (0..16)
            .map(|i| format!("\"dep-{i}\""))
            .collect::<Vec<_>>()
            .join(", ")
    );
    write_private(&path, max_deps.as_bytes());
    assert!(load(&state).is_ok());
}

#[test]
fn names_purposes_and_selectors_match_exactly() {
    let dir = tempfile::tempdir().unwrap();
    write_private(&dir.path().join("policy.toml"), SAMPLE.as_bytes());
    let state = State::open(dir.path()).unwrap();
    let policy = load(&state).unwrap();
    let app = |name, tags| Target::App { name, tags };
    for (name, purpose, target, allowed) in [
        ("Build.Token", "Read fixtures", app("Sample-App", &[]), true),
        (
            "Build.Token",
            "Read fixtures",
            app("Another", &["Build"]),
            true,
        ),
        (
            "Build.Token",
            "Read fixtures",
            app("sample-app", &[]),
            false,
        ),
        (
            "Build.Token",
            "Read fixtures",
            app("Another", &["build"]),
            false,
        ),
        (
            "Build.Token",
            "Read fixtures",
            app("Another", &["Build-Extra"]),
            false,
        ),
        (
            "Build.Token",
            "Read fixtures",
            app("Another", &["@Build"]),
            false,
        ),
        (
            "Build.Token",
            "Read fixtures",
            app("all", &["Build"]),
            false,
        ),
        (
            "build.token",
            "Read fixtures",
            app("Sample-App", &[]),
            false,
        ),
        (
            "Build.Token",
            "Read fixtures later",
            app("Sample-App", &[]),
            false,
        ),
        (
            "Build.Token",
            "read fixtures",
            app("Sample-App", &[]),
            false,
        ),
        ("Build.Token", "Read fixtures", Target::Run, true),
        ("Unknown", "Read fixtures", Target::Run, false),
    ] {
        assert_eq!(policy.allows(name, purpose, target), allowed);
    }
    write_private(
        &dir.path().join("policy.toml"),
        SAMPLE.split("exec =").next().unwrap().as_bytes(),
    );
    assert!(!load(&state)
        .unwrap()
        .allows("Build.Token", "Read fixtures", Target::Run));
}

#[test]
fn service_exposes_policy_metadata_only_and_refuses_non_humans() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("policy.toml");
    write_private(&source, SAMPLE.as_bytes());
    let service = SecretsService::new(State::open(dir.path()));
    let human = actor("human");
    let status = service.handle(&human, &["status"]).unwrap();
    assert_eq!(
        status,
        json!({"policy_sha256":digest_hex(SAMPLE.as_bytes()),"entries":1})
    );
    assert_eq!(
        service.handle(&human, &["list"]).unwrap(),
        json!({"secrets":[{"name":"Build.Token","purpose":"Read fixtures",
                          "apps":["Sample-App","@Build"],"ttl_secs":600,"max_uses":1,"min_length":8}]})
    );
    assert_eq!(
        service.handle(&human, &["policy", "check"]).unwrap(),
        json!({"valid":true,"policy_sha256":digest_hex(SAMPLE.as_bytes()),"entries":1})
    );
    for args in [&["list"][..], &["status"], &["policy", "check"]] {
        assert_eq!(
            service.handle(&actor("ai"), args),
            Err(Error::HumanRequired)
        );
    }
    assert_eq!(
        service.handle(&human, &["request", "Build.Token"]),
        Err(Error::InvalidCommand)
    );
    assert_eq!(fs::read(&source).unwrap(), SAMPLE.as_bytes());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}
