mod support;

use std::process::{Command, Stdio};

use oxidepm_adapter_kit::state::StateDir;
use oxidepm_runtime_testkit::{core_bins, Adapter, Env, Run};
use serde_json::{json, Value};

use support::{assert_confined, enable, fixture_manifest, import, info};

const NAME: &str = "secrets";

fn invoke(env: &Env, args: &[&str]) -> Run {
    let mut command = vec!["--json", NAME];
    command.extend_from_slice(args);
    env.cli_raw(&command)
}

fn result(run: &Run) -> Value {
    serde_json::from_str::<Value>(&run.stdout).unwrap()["result"].clone()
}

#[test]
fn real_manifest_starts_disabled_requires_consent_and_obeys_reported_enforcement() {
    let mut adapter = Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-secrets"),
    );
    let (product, fingerprint) = import(&adapter);
    assert_eq!(info(&product, NAME)["enabled"], false);
    assert_ne!(invoke(&product, &["status"]).code, 0);
    let no_consent = product.cli_raw(&["adapter", "enable", NAME]);
    assert_ne!(no_consent.code, 0);
    assert!(
        no_consent.all().contains("needs your consent"),
        "{}",
        no_consent.all()
    );
    // The grant prompt names the program grant as broad and explains it.
    let prompt = &no_consent.stdout;
    assert!(
        prompt.contains("policy, not a wall while agents run as the same user"),
        "{prompt}"
    );
    assert!(prompt.contains("ANY program.  [BROAD]"), "{prompt}");
    assert!(
        prompt.contains("this adapter may start ANY program"),
        "{prompt}"
    );
    assert_eq!(info(&product, NAME)["enabled"], false);

    let pathname = product.rpc(json!({"type":"daemon_status"}))["sandbox"]["landlock_unix_connect"]
        .as_bool()
        .unwrap();
    let outcome = enable(&product, NAME, &fingerprint);
    let service = if pathname {
        assert_eq!(outcome.code, 0, "{}", outcome.all());
        product
    } else {
        assert_ne!(outcome.code, 0);
        assert!(
            outcome
                .all()
                .contains("requires the sandbox to enforce network"),
            "{}",
            outcome.all()
        );
        assert_eq!(info(&product, NAME)["enabled"], false);
        adapter.manifest = fixture_manifest(&adapter.manifest).to_string();
        let (fixture, fingerprint) = import(&adapter);
        let run = enable(&fixture, NAME, &fingerprint);
        assert_eq!(run.code, 0, "{}", run.all());
        fixture
    };
    assert_confined(&service, NAME);

    let state = StateDir::open(service.adapter_state_dir(NAME)).unwrap();
    state
        .write_private(
            "policy.toml",
            br#"
[secret."Build"]
backend = "envfile"
key = "/sample/SYNTHETIC_POINTER_MARKER.env#TOKEN"
purpose = "Read sample"
apps = ["sample"]
exec = ["/opt/sample", "SYNTHETIC_ARGV_MARKER"]
"#,
        )
        .unwrap();
    let list = invoke(&service, &["list"]);
    assert_eq!(list.code, 0, "{}", list.all());
    assert_eq!(result(&list)["secrets"][0]["name"], "Build");
    assert!(!list.all().contains("SYNTHETIC_"));
    let plain_list = service.cli_raw(&[NAME, "list"]);
    assert_eq!(plain_list.code, 0, "{}", plain_list.all());
    assert!(plain_list.stdout.contains("Read sample"));
    assert!(!plain_list.all().contains("SYNTHETIC_"));
    let status = invoke(&service, &["status"]);
    assert_eq!(status.code, 0, "{}", status.all());
    assert_eq!(result(&status)["entries"], 1);
    let check = service.cli_raw(&["--json", "--dry-run", NAME, "policy", "check"]);
    assert_eq!(check.code, 0, "{}", check.all());
    assert_eq!(result(&check)["valid"], true);

    let actor = Command::new(&core_bins().cli)
        .args([NAME, "list"])
        .env("HOME", &service.home)
        .env("OXIDEPM_HOME", &service.home)
        .env("OXIDEPM_ACTOR", "ai:x")
        .current_dir(service.project())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!actor.status.success());
    assert!(String::from_utf8_lossy(&actor.stderr).contains("it is a caution verb"));
    assert!(!String::from_utf8_lossy(&actor.stdout).contains("Read sample"));

    state
        .write_private("policy.toml", b"[[SYNTHETIC_PARSE_MARKER")
        .unwrap();
    let invalid = invoke(&service, &["policy", "check"]);
    assert_ne!(invalid.code, 0);
    assert_eq!(result(&invalid)["code"], "invalid_policy");
    assert!(!invalid.all().contains("SYNTHETIC_"));
    assert!(!service.daemon_stderr().contains("SYNTHETIC_"));
}
