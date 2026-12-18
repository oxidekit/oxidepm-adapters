mod support;

use std::process::{Command, Stdio};

use oxidepm_adapter_kit::state::StateDir;
use oxidepm_runtime_testkit::core_bins;
use oxidepm_time::{SignedDuration, Timestamp};
use serde_json::json;
use support::{approve, enabled, successful, NAME};

#[test]
fn drafts_are_generated_only_by_a_consented_human_in_the_private_state_directory() {
    let env = enabled();
    let state_path = env.adapter_state_dir(NAME);
    let state = StateDir::open(&state_path).unwrap();
    state.write_private("commands.json", br#"{
        "grantee":"operator","commands":[{"id":"SAMPLE","program":"/opt/fixture/sample","args":[],"run_as":"root"}]
    }"#).unwrap();
    let expiry = (Timestamp::now() + SignedDuration::from_hours(2)).rfc3339_plus00();
    let added = successful(env.cli_raw(&[
        "--json",
        NAME,
        "add",
        "SAMPLE",
        "--tag",
        "sample",
        "--reason",
        "Fixture draft",
        "--expires",
        &expiry,
    ]));
    assert_eq!(added["id"], "SAMPLE");

    let agent = Command::new(&core_bins().cli)
        .args([NAME, "generate"])
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .env("OXIDEPM_ACTOR", "ai:x")
        .current_dir(env.project())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!agent.status.success());
    assert!(String::from_utf8_lossy(&agent.stderr).contains("it is a caution verb"));
    assert!(!state_path.join("generated").exists());
    let generated = successful(env.cli_raw(&["--json", NAME, "generate"]));
    assert_eq!(generated["validation"], "unvalidated");
    assert!(state_path.join("generated/50-oxidepm-operator").is_file());
    assert!(!env.project().join("generated").exists());
}

#[test]
fn a_human_can_adopt_and_check_a_proposal_under_the_sandbox() {
    let env = enabled();
    let state_path = env.adapter_state_dir(NAME);
    let state = StateDir::open(&state_path).unwrap();
    state
        .write_private("commands.json", br#"{"grantee":"operator","commands":[]}"#)
        .unwrap();
    let proposals = StateDir::open(state_path.join("proposals")).unwrap();
    proposals.write_private(
        "report.json",
        br#"{"program":"/opt/fixture/report","args":["status"],"runas":"root","reason":"Read the report","ttl_hours":24}"#,
    ).unwrap();

    successful(env.cli_raw(&["--json", NAME, "adopt", "report", "--tag", "report"]));
    assert!(state_path.join("proposals/adopted/report.json").is_file());
    let requested = successful(env.cli_raw(&["--json", NAME, "request"]));
    let id = requested["id"].as_str().unwrap();
    approve(&env, id);
    let checked = successful(env.cli_raw(&["--json", NAME, "check", id]));
    assert_eq!(checked["sha256"], requested["sha256"]);
    assert_eq!(checked["validation"], "checked");
    assert_eq!(
        env.rpc(json!({"type":"approval.show","id":id}))["approval"]["state"],
        "consumed"
    );
}
