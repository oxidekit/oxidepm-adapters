use std::{fs, path::Path};

use chrono::{DateTime, Utc};
use oxidepm_adapter_kit::state::StateDir;
use oxidepm_adapter_privilege_rules::DraftService;
use oxidepm_adapter_proto::messages::{ActorView, InvokeParams, InvokeResult};
use serde_json::{json, Value};

fn setup() -> (tempfile::TempDir, DraftService) {
    let temp = tempfile::tempdir().unwrap();
    let state = StateDir::open(temp.path()).unwrap();
    state.write_private("commands.json", br#"{
        "grantee":"operator",
        "commands":[{"id":"REPORT","program":"/opt/fixture/report","args":["status"],"run_as":"root"}]
    }"#).unwrap();
    StateDir::open(temp.path().join("proposals")).unwrap();
    let service = DraftService::new(temp.path().into());
    (temp, service)
}

async fn run(service: &DraftService, args: &[&str], class: &str, dry_run: bool) -> InvokeResult {
    let now: DateTime<Utc> = "2030-01-01T00:00:00Z".parse().unwrap();
    service
        .handle(
            &InvokeParams {
                verb: "privilege-rules".into(),
                argv: args.iter().map(|arg| (*arg).into()).collect(),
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
        .await
}

fn record(program: &str, reason: &str) -> Value {
    json!({"program":program,"args":["check"],"runas":"root","reason":reason,"ttl_hours":24})
}

fn write_proposal(state: &Path, name: &str, data: Value) {
    fs::write(state.join("proposals").join(name), data.to_string()).unwrap();
}

fn success(result: InvokeResult) -> Value {
    assert_eq!(result.exit_code, 0, "{:?}", result.result);
    result.result.unwrap()
}

fn refusal(result: InvokeResult, code: &str) {
    assert_ne!(result.exit_code, 0);
    assert_eq!(result.result.unwrap()["code"], code);
}

#[tokio::test]
async fn proposal_text_is_inert_and_cleaned() {
    let (temp, service) = setup();
    write_proposal(
        temp.path(),
        "report.json",
        record("/opt/fixture/report", "A\x1b\n\u{202e}B"),
    );
    let listed = success(run(&service, &["proposals"], "human", true).await);
    assert_eq!(listed["proposals"][0]["name"], "report");
    assert_eq!(listed["proposals"][0]["reason"], "AB");
    assert!(!temp.path().join("rules.json").exists());
    assert!(!temp.path().join("generated").exists());
    assert!(!temp.path().join("receipt.json").exists());
}

#[tokio::test]
async fn oversize_or_odd_proposal_files_are_ignored() {
    use rustix::fs::{mknodat, FileType, Mode, CWD};
    use std::os::unix::fs::symlink;

    let (temp, service) = setup();
    let proposals = temp.path().join("proposals");
    for name in ["Valid.json", "dot.name.json", "file.txt", "bad_name.json"] {
        write_proposal(temp.path(), name, record("/opt/fixture/report", "reason"));
    }
    fs::create_dir(proposals.join("directory.json")).unwrap();
    symlink(proposals.join("Valid.json"), proposals.join("symlink.json")).unwrap();
    mknodat(
        CWD,
        proposals.join("fifo.json"),
        FileType::Fifo,
        Mode::RUSR,
        0,
    )
    .unwrap();
    fs::write(proposals.join("oversize.json"), vec![b'x'; 4097]).unwrap();
    let listed = success(run(&service, &["proposals"], "human", true).await);
    assert_eq!(listed["proposals"], json!([]));
    for index in 0..40 {
        write_proposal(
            temp.path(),
            &format!("p-{index:02}.json"),
            record("/opt/fixture/report", "reason"),
        );
    }
    let listed = success(run(&service, &["proposals"], "human", true).await);
    assert_eq!(listed["proposals"].as_array().unwrap().len(), 32);
}

#[tokio::test]
async fn adopt_applies_the_deny_list() {
    let (temp, service) = setup();
    write_proposal(temp.path(), "report.json", record("/usr/bin/vim", "reason"));
    refusal(
        run(
            &service,
            &["adopt", "report", "--tag", "daily"],
            "human",
            false,
        )
        .await,
        "denied_program",
    );
    assert!(temp.path().join("proposals/report.json").is_file());
    assert!(!temp.path().join("rules.json").exists());
}

#[tokio::test]
async fn adoption_needs_a_live_human_and_archives_a_valid_proposal() {
    let (temp, service) = setup();
    let args = ["adopt", "report", "--tag", "daily"];
    let mut proposal = record("/opt/fixture/report", "reason");
    proposal["ttl_hours"] = json!(721);
    write_proposal(temp.path(), "report.json", proposal.clone());
    refusal(run(&service, &args, "human", false).await, "invalid_expiry");
    proposal["ttl_hours"] = json!(24);
    write_proposal(temp.path(), "report.json", proposal);
    refusal(run(&service, &args, "ai", false).await, "human_required");
    refusal(run(&service, &args, "human", true).await, "live_required");
    let rule = success(run(&service, &args, "human", false).await);
    assert_eq!(rule["expires"], "2030-01-02T00:00:00Z");
    assert!(!temp.path().join("proposals/report.json").exists());
    assert!(temp.path().join("proposals/adopted/report.json").is_file());
    let generated = success(run(&service, &["generate"], "human", false).await);
    let bytes = fs::read_to_string(temp.path().join(generated["path"].as_str().unwrap())).unwrap();
    assert!(bytes.contains("operator ALL=(root) NOPASSWD: NOEXEC: /opt/fixture/report check\n"));
}
