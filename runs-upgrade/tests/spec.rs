use oxidepm_adapter_runs_upgrade::spec::Spec;

const HASH: &str = "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF";
const INSTANCE: &str =
    "[[instances]]\napp = 'worker'\ntarget = 'bin/worker'\nartifact = 'dist/worker'\n";

fn input(overrides: &str, instances: &str) -> String {
    format!("name = 'release'\nnew_sha256 = '{HASH}'\n{overrides}\n{instances}")
}

#[test]
fn spec_defaults_and_normalizes_the_digest() {
    let spec = Spec::parse(&input("", INSTANCE)).unwrap();
    assert_eq!(spec.gate_secs, 60);
    assert_eq!(spec.stable_secs, 10);
    assert_eq!(spec.new_sha256, HASH.to_ascii_lowercase());
    assert_eq!(spec.instances[0].app, "worker");
}

#[test]
fn spec_refuses_out_of_range_limits_and_configurable_failures() {
    for (options, message) in [
        ("gate_secs = 4", "gate_secs must be between 5 and 600"),
        ("gate_secs = 601", "gate_secs must be between 5 and 600"),
        ("stable_secs = 0", "stable_secs must be between 1 and 120"),
        ("stable_secs = 121", "stable_secs must be between 1 and 120"),
        ("max_failures = 2", "unknown field `max_failures`"),
    ] {
        let error = Spec::parse(&input(options, INSTANCE)).unwrap_err();
        assert!(error.to_string().contains(message), "{error}");
    }
}

#[test]
fn spec_refuses_bad_hashes_names_and_instance_counts() {
    let valid = input("", INSTANCE);
    for (input, message) in [
        (valid.replace(HASH, "123"), "64 hexadecimal digits"),
        (valid.replace("'release'", "'../release'"), "upgrade name"),
        (input("instances = []", ""), "between 1 and 32"),
        (input("", &INSTANCE.repeat(33)), "between 1 and 32"),
    ] {
        let error = Spec::parse(&input).unwrap_err();
        assert!(error.to_string().contains(message), "{error}");
    }
}
