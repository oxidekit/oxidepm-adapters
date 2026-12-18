mod support;

use std::path::Path;

use oxidepm_adapter_kit::state::StateDir;
use oxidepm_adapter_privilege_rules::DraftService;
use oxidepm_adapter_proto::{
    manifest::Manifest,
    messages::{ActorView, InvokeParams},
};
use oxidepm_runtime_testkit::wait_for;
use oxidepm_time::{SignedDuration, Timestamp};
use serde_json::{json, Value};
use support::{approve, enabled, successful, NAME};

const WRONG_DIGEST: &str = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
const WARNING: &str =
    "This feature is worthless while an agent can read your sudo password or terminal, or run as you.";
const NOT_VISIBLE: &str =
    "installed file contents are not readable by this adapter; the audit relies on your attestation";

fn start() -> Timestamp {
    "2030-01-01T00:00:00Z".parse().unwrap()
}

fn configure(path: &Path) {
    StateDir::open(path)
        .unwrap()
        .write_private(
            "commands.json",
            br#"{"grantee":"operator","commands":[
                {"id":"REPORT","program":"/opt/fixture/report","args":["status"],"run_as":"root"},
                {"id":"OTHER","program":"/opt/fixture/other","args":["status"],"run_as":"root"}
            ]}"#,
        )
        .unwrap();
}

fn setup() -> (tempfile::TempDir, DraftService) {
    let dir = tempfile::tempdir().unwrap();
    configure(dir.path());
    let service = DraftService::new(dir.path().into());
    (dir, service)
}

async fn invoke(
    service: &DraftService,
    now: Timestamp,
    argv: &[&str],
    class: &str,
    dry_run: bool,
) -> (i32, Value) {
    let result = service
        .handle(
            &InvokeParams {
                verb: NAME.into(),
                argv: argv.iter().map(|arg| (*arg).into()).collect(),
                cwd: "/".into(),
                actor: ActorView {
                    class: class.into(),
                    label: "fixture".into(),
                },
                dry_run,
                tty: false,
            },
            now,
        )
        .await;
    (result.exit_code, result.result.unwrap())
}

async fn run(service: &DraftService, now: Timestamp, argv: &[&str]) -> Value {
    let (code, value) = invoke(service, now, argv, "human", false).await;
    assert_eq!(code, 0, "{value}");
    value
}

async fn add(service: &DraftService, now: Timestamp, id: &str, lifetime: SignedDuration) {
    run(
        service,
        now,
        &[
            "add",
            id,
            "--tag",
            "sample",
            "--reason",
            "Example rule",
            "--expires",
            &(now + lifetime).rfc3339_plus00(),
        ],
    )
    .await;
}

async fn generate(service: &DraftService, now: Timestamp) -> String {
    run(service, now, &["generate"]).await["sha256"]
        .as_str()
        .unwrap()
        .into()
}

fn item<'a>(result: &'a Value, kind: &str) -> Option<&'a Value> {
    result["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["kind"] == kind)
}

fn changes(result: &Value) -> Vec<(&str, &str)> {
    result["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|change| {
            (
                change["transition"].as_str().unwrap(),
                change["kind"].as_str().unwrap(),
            )
        })
        .collect()
}

#[tokio::test]
async fn attest_with_matching_digest_clears_drift() {
    let (dir, service) = setup();
    let now = start();
    let digest = generate(&service, now).await;
    run(&service, now, &["attest", WRONG_DIGEST]).await;
    let before = run(&service, now, &["audit", "--json"]).await;
    assert!(item(&before, "drift").is_some());

    let later = now + SignedDuration::from_mins(10);
    let note = format!("\x1b\n\u{202e}{}", "x".repeat(110));
    run(&service, later, &["attest", &digest, "--note", &note]).await;
    let after = run(&service, later, &["audit", "--json"]).await;
    assert!(item(&after, "drift").is_none());
    assert_eq!(changes(&after), [("resolved", "drift")]);
    let receipt: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("receipt.json")).unwrap()).unwrap();
    assert_eq!(receipt["attestation"]["digest"], digest);
    assert_eq!(receipt["attestation"]["compared_to"], digest);
    assert_eq!(receipt["attestation"]["note"], "x".repeat(80));
    assert_eq!(receipt["attestation"]["at"], json!(later));
}

#[tokio::test]
async fn changed_rules_after_attestation_show_drift() {
    let (_dir, service) = setup();
    let now = start();
    let digest = generate(&service, now).await;
    run(&service, now, &["attest", &digest]).await;
    assert!(item(&run(&service, now, &["audit"]).await, "drift").is_none());
    let later = now + SignedDuration::from_hours(1);
    add(
        &service,
        later,
        "REPORT",
        SignedDuration::from_hours(8 * 24),
    )
    .await;
    let report = run(&service, later, &["audit", "--json"]).await;
    assert_eq!(changes(&report), [("new", "drift")]);
    assert_eq!(item(&report, "drift").unwrap()["age_seconds"], 0);
}

#[tokio::test]
async fn stale_attestation_is_flagged() {
    let (_dir, service) = setup();
    let now = start();
    let digest = generate(&service, now).await;
    run(&service, now, &["attest", &digest]).await;
    let boundary = now + SignedDuration::from_hours(14 * 24);
    assert!(item(
        &run(&service, boundary, &["audit"]).await,
        "attestation_stale"
    )
    .is_none());
    let later = boundary + SignedDuration::from_mins(10);
    assert!(item(&run(&service, later, &["audit"]).await, "attestation_stale").is_some());
}

#[tokio::test]
async fn expired_rule_in_the_installed_copy_is_flagged() {
    let (_dir, service) = setup();
    let now = start();
    add(&service, now, "REPORT", SignedDuration::from_hours(1)).await;
    let old = generate(&service, now).await;
    run(&service, now, &["attest", &old]).await;

    let later = now + SignedDuration::from_hours(2);
    let replacement = generate(&service, later).await;
    assert_ne!(old, replacement);
    let report = run(&service, later, &["audit", "--json"]).await;
    let expired = item(&report, "rule_expired_still_installed").unwrap();
    assert_eq!(expired["rules"], json!(["REPORT"]));
    run(&service, later, &["attest", &replacement]).await;
    let report = run(&service, later + SignedDuration::from_mins(10), &["audit"]).await;
    assert!(item(&report, "rule_expired_still_installed").is_none());
    assert!(changes(&report).contains(&("resolved", "rule_expired_still_installed")));
}

#[tokio::test]
async fn expiring_soon_is_flagged_once() {
    let (dir, service) = setup();
    let now = start();
    add(&service, now, "REPORT", SignedDuration::from_hours(3 * 24)).await;
    let first = run(&service, now, &["audit", "--json"]).await;
    assert_eq!(changes(&first), [("new", "expiring_soon")]);
    let restarted = DraftService::new(dir.path().into());
    let later = now + SignedDuration::from_mins(10);
    let second = run(&restarted, later, &["audit", "--json"]).await;
    assert!(changes(&second).is_empty());
    assert_eq!(item(&second, "expiring_soon").unwrap()["age_seconds"], 600);
}

#[tokio::test]
async fn items_do_not_repeat_and_resolve() {
    let (_dir, service) = setup();
    let now = start();
    let digest = generate(&service, now).await;
    run(&service, now, &["attest", WRONG_DIGEST]).await;
    let first = run(&service, now, &["audit", "--json"]).await;
    assert_eq!(changes(&first), [("new", "drift")]);
    let five = now + SignedDuration::from_mins(5);
    let limited = run(&service, five, &["audit"]).await;
    assert_eq!(limited["rate_limited"], true);
    assert!(changes(&limited).is_empty());
    let ten = now + SignedDuration::from_mins(10);
    assert!(changes(&run(&service, ten, &["audit"]).await).is_empty());
    run(&service, ten, &["attest", &digest]).await;
    let twenty = now + SignedDuration::from_mins(20);
    assert_eq!(
        changes(&run(&service, twenty, &["audit"]).await),
        [("resolved", "drift")]
    );
    assert!(
        changes(&run(&service, twenty + SignedDuration::from_mins(10), &["audit"]).await)
            .is_empty()
    );
}

#[tokio::test]
async fn bad_hex_is_refused() {
    let (_dir, service) = setup();
    for digest in [
        "abc".to_owned(),
        "F".repeat(64),
        "g".repeat(64),
        "０".repeat(64),
    ] {
        let (code, reply) = invoke(&service, start(), &["attest", &digest], "human", false).await;
        assert_eq!(code, 1);
        assert_eq!(reply["code"], "invalid_digest");
    }
    let args = ["attest", WRONG_DIGEST];
    for (class, dry, expected) in [
        ("ai", false, "human_required"),
        ("human", true, "live_required"),
    ] {
        let (code, reply) = invoke(&service, start(), &args, class, dry).await;
        assert_eq!(code, 1);
        assert_eq!(reply["code"], expected);
    }
}

#[tokio::test]
async fn growing_sets_of_expiring_rules_worsen_once() {
    let (_dir, service) = setup();
    let now = start();
    add(&service, now, "REPORT", SignedDuration::from_hours(2 * 24)).await;
    assert_eq!(
        changes(&run(&service, now, &["audit"]).await),
        [("new", "expiring_soon")]
    );
    let later = now + SignedDuration::from_mins(10);
    add(&service, later, "OTHER", SignedDuration::from_hours(2 * 24)).await;
    assert_eq!(
        changes(&run(&service, later, &["audit"]).await),
        [("worsening", "expiring_soon")]
    );
}

#[test]
fn readme_and_manifest_carry_the_warning() {
    let manifest = Manifest::parse(include_bytes!("../manifest.json")).unwrap();
    assert!(manifest.description.ends_with(WARNING));
    let readme = include_str!("../README.md");
    let opening: String = readme.chars().take(600).collect();
    assert!(opening.contains(WARNING));
    assert_eq!(readme.split("\n\n").nth(1).unwrap(), WARNING);
}

#[test]
fn adapter_has_no_read_grant_outside_state() {
    let manifest = Manifest::parse(include_bytes!("../manifest.json")).unwrap();
    assert_eq!(manifest.permissions.fs.read, ["$STATE"]);
    assert_eq!(manifest.permissions.fs.write, ["$STATE"]);
}

#[test]
fn the_daemon_reports_startup_audit_and_accepts_attestation() {
    let env = enabled();
    let state_path = env.adapter_state_dir(NAME);
    configure(&state_path);
    assert!(wait_for(5, || {
        let run = env.cli_raw(&["--json", NAME, "status"]);
        run.code == 0 && successful(run)["last_audit"].is_string()
    }));
    let request = successful(env.cli_raw(&["--json", NAME, "request"]));
    let id = request["id"].as_str().unwrap();
    approve(&env, id);
    let checked = successful(env.cli_raw(&["--json", NAME, "check", id]));
    let digest = checked["sha256"].as_str().unwrap();
    let attested = successful(env.cli_raw(&["--json", NAME, "attest", digest]));
    assert_eq!(attested["digest"], digest);
    let status = successful(env.cli_raw(&["--json", NAME, "status"]));
    assert_eq!(status["not_visible"], NOT_VISIBLE);
    assert_eq!(status["attestation"]["digest"], digest);
    let manual = successful(env.cli_raw(&["--json", NAME, "audit"]));
    assert_eq!(manual["rate_limited"], true);
}

#[tokio::test]
async fn scheduled_audits_record_changes_for_status() {
    let (dir, service) = setup();
    let now = start();
    let digest = generate(&service, now).await;
    let state = StateDir::open(dir.path()).unwrap();
    let mut receipt: Value =
        serde_json::from_slice(&state.read_private("receipt.json", 4096).unwrap()).unwrap();
    receipt["checked"] = receipt["generated"].clone();
    receipt["checked"]["at"] = json!(now);
    state
        .write_private("receipt.json", &serde_json::to_vec(&receipt).unwrap())
        .unwrap();

    service.audit_tick(now).await;
    let first = run(&service, now, &["status"]).await;
    assert_eq!(changes(&first), [("new", "never_attested")]);

    run(&service, now, &["attest", &digest]).await;
    let later = now + SignedDuration::from_mins(10);
    service.audit_tick(later).await;
    let second = run(&service, later, &["status"]).await;
    assert_eq!(changes(&second), [("resolved", "never_attested")]);
    assert!(item(&second, "never_attested").is_none());
}

#[tokio::test]
async fn the_audit_interval_has_a_ten_minute_minimum() {
    use std::time::Duration;

    let (dir, service) = setup();
    assert_eq!(
        service.audit_interval(),
        Some(Duration::from_secs(6 * 3600))
    );
    let state = StateDir::open(dir.path()).unwrap();
    state
        .write_private("audit-config.json", br#"{"audit_interval_minutes":9}"#)
        .unwrap();
    let short = DraftService::new(dir.path().into());
    assert_eq!(short.audit_interval(), None);
    let (code, reply) = invoke(&short, start(), &["audit"], "human", false).await;
    assert_eq!(code, 1);
    assert_eq!(reply["code"], "invalid_audit_config");
    state
        .write_private("audit-config.json", br#"{"audit_interval_minutes":10}"#)
        .unwrap();
    let minimum = DraftService::new(dir.path().into());
    assert_eq!(minimum.audit_interval(), Some(Duration::from_secs(600)));
}
