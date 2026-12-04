use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;

use oxidepm_adapter_kit::state::StateDir;
use oxidepm_adapter_secrets::{BackendError, Policy, State, Target, MAX_FILE_BYTES};

fn policy_for(state: &Path, source: &Path, minimum: usize) {
    let source = source.to_str().unwrap();
    let policy = format!(
        "[secret.\"Sample\"]\nbackend = \"envfile\"\nkey = \"{source}#TOKEN\"\npurpose = \"fixture\"\napps = [\"sample\"]\nmin_length = {minimum}\n"
    );
    StateDir::open(state)
        .unwrap()
        .write_private("policy.toml", policy.as_bytes())
        .unwrap();
}

fn target() -> Target<'static> {
    Target::App {
        name: "sample",
        tags: &[],
    }
}

fn check_failure(policy: &Policy<'_>, expected: BackendError) {
    let error = policy
        .read_envfile("Sample", "fixture", target())
        .err()
        .expect("source should be refused");
    assert_eq!(error, expected);
    assert!(!format!("{error:?} {error} {}", error.code()).contains("SYNTHETIC_"));
}

#[test]
fn requires_a_unique_key_and_a_nonempty_value_at_the_policy_minimum() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("fixture.env");
    policy_for(tmp.path(), &path, 8);
    let state = State::open(tmp.path()).unwrap();
    let policy = Policy::load(&state).unwrap();

    for (bytes, error) in [
        (&b"OTHER=SYNTHETIC_OTHER\n"[..], BackendError::MissingKey),
        (
            &b"TOKEN=SYNTHETIC_ONE\nTOKEN=SYNTHETIC_TWO\n"[..],
            BackendError::DuplicateKey,
        ),
        (&b"TOKEN=''\n"[..], BackendError::InvalidValue),
        (&b"TOKEN=short\n"[..], BackendError::InvalidValue),
        (
            &b"TOKEN=value\0SYNTHETIC_VALUE\n"[..],
            BackendError::InvalidEnvfile,
        ),
        (
            &b"SYNTHETIC_BAD-KEY=sample\nTOKEN=SYNTHETIC_VALUE\n"[..],
            BackendError::InvalidEnvfile,
        ),
        (
            &b"TOKEN=\xffSYNTHETIC_VALUE\n"[..],
            BackendError::InvalidText,
        ),
    ] {
        StateDir::open(tmp.path())
            .unwrap()
            .write_private("fixture.env", bytes)
            .unwrap();
        check_failure(&policy, error);
    }

    StateDir::open(tmp.path())
        .unwrap()
        .write_private("fixture.env", b"OTHER=example\nTOKEN=\"sample\\nvalue\"\n")
        .unwrap();
    let secret = policy.read_envfile("Sample", "fixture", target()).unwrap();
    assert!(!secret.is_empty());
    assert_eq!(secret.len(), b"sample\nvalue".len());
    assert_eq!(
        policy.read_envfile("Sample", "other", target()).err(),
        Some(BackendError::PolicyDenied)
    );
}

#[test]
fn refuses_wrong_modes_symlinks_nonregular_and_oversized_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("fixture.env");
    policy_for(tmp.path(), &path, 8);
    let state = State::open(tmp.path()).unwrap();
    let policy = Policy::load(&state).unwrap();
    check_failure(&policy, BackendError::FileMissing);

    let writable = StateDir::open(tmp.path()).unwrap();
    writable
        .write_private("fixture.env", b"TOKEN=SYNTHETIC_VALUE\n")
        .unwrap();
    for mode in [0o640, 0o666, 0o700, 0o400] {
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        check_failure(&policy, BackendError::FileRefused);
    }
    fs::remove_file(&path).unwrap();
    writable
        .write_private("other.env", b"TOKEN=SYNTHETIC_OTHER\n")
        .unwrap();
    symlink(tmp.path().join("other.env"), &path).unwrap();
    check_failure(&policy, BackendError::FileRefused);
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    check_failure(&policy, BackendError::FileRefused);
    fs::remove_dir(&path).unwrap();
    writable
        .write_private("fixture.env", &vec![b'x'; MAX_FILE_BYTES + 1])
        .unwrap();
    check_failure(&policy, BackendError::FileTooLarge);
}

#[test]
fn accepts_only_a_single_entry_beneath_the_held_state_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("state");
    let nested = root.join("nested");
    let outside = tmp.path().join("outside.env");
    let state_writer = StateDir::open(&root).unwrap();
    StateDir::open(tmp.path())
        .unwrap()
        .write_private("outside.env", b"TOKEN=SYNTHETIC_OUTSIDE\n")
        .unwrap();
    StateDir::open(&nested)
        .unwrap()
        .write_private("fixture.env", b"TOKEN=SYNTHETIC_NESTED\n")
        .unwrap();

    let state = State::open(&root).unwrap();
    for path in [&outside, &nested.join("fixture.env")] {
        policy_for(&root, path, 8);
        check_failure(&Policy::load(&state).unwrap(), BackendError::OutsideState);
    }
    let path = root.join("fixture.env");
    state_writer
        .write_private("fixture.env", b"TOKEN=sample-old\n")
        .unwrap();
    policy_for(&root, &path, 8);
    let policy = Policy::load(&state).unwrap();
    let renamed = tmp.path().join("original");
    fs::rename(&root, &renamed).unwrap();
    StateDir::open(&root)
        .unwrap()
        .write_private("fixture.env", b"TOKEN=SYNTHETIC_REPLACEMENT\n")
        .unwrap();
    assert_eq!(
        policy
            .read_envfile("Sample", "fixture", target())
            .unwrap()
            .len(),
        b"sample-old".len()
    );
}

#[test]
fn another_backend_has_no_state_local_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    StateDir::open(tmp.path()).unwrap().write_private(
        "policy.toml",
        b"[secret.Sample]\nbackend = 'pass'\nkey = 'fixture/name'\npurpose = 'fixture'\napps = ['sample']\n",
    ).unwrap();
    let state = State::open(tmp.path()).unwrap();
    check_failure(
        &Policy::load(&state).unwrap(),
        BackendError::BackendUnavailable,
    );
}
