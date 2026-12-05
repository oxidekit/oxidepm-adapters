use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{ActorView, InvokeParams, InvokeResult, OutputStream};
use oxidepm_adapter_runs::verbs::execute;
use oxidepm_adapter_runs_kit::approval::HostCall;
use oxidepm_adapter_runs_remote::{invoke, SshOutput, SshRunner};
use serde_json::{json, Value};

const PUBLISH: &str = "publish.toml";
const LINT: &str = "lint.json";
const BUILD: &str = "build.json";
const TREE: &str = "current-tree";
const HOST: &str = "docs-fixture.invalid";
const REMOTE: &str = "/docs/site";
const ID: &str = "apr_0123456789abcdef0123456789abcdef";

struct Rig {
    _root: tempfile::TempDir,
    cwd: PathBuf,
    state: PathBuf,
    calls: Mutex<Vec<Value>>,
    approval: Mutex<Value>,
}

impl Rig {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("project");
        let state = root.path().join("state/runs-remote");
        fs::create_dir_all(cwd.join("public")).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::write(cwd.join("public/index.html"), "new site").unwrap();
        let rig = Self {
            _root: root,
            cwd,
            state,
            calls: Mutex::default(),
            approval: Mutex::default(),
        };
        rig.write_spec("http://127.0.0.1:1/", REMOTE);
        rig.summary(LINT, "PASS", TREE);
        rig.summary(BUILD, "PASS", TREE);
        rig
    }

    fn write_spec(&self, url: &str, remote: &str) {
        fs::write(
            self.cwd.join(PUBLISH),
            format!(
                r#"name = "website"
host = "{HOST}"
site_dir = "public"
remote_dir = "{remote}"
remote_base = "/docs"
tree = "{TREE}"
live_wait_secs = 0

[gates]
lint_summary = "{LINT}"
build_summary = "{BUILD}"

[[live]]
url = "{url}"
expect = "new site"
"#
            ),
        )
        .unwrap();
    }

    fn summary(&self, file: &str, verdict: &str, tree: &str) {
        let summary = json!({
            "schema": "runs-summary",
            "version": 1,
            "run_id": "site-check",
            "campaign": "site-check",
            "source_id": null,
            "tree_hash": tree,
            "verdict": verdict,
            "rows": [{
                "id": "check",
                "verdict": "PASS",
                "code": null,
                "text": "check passed",
                "log": "runs/logs/site-check.log",
                "log_sha256": "0".repeat(64),
                "ended_ms": 1
            }],
            "areas_declared": [],
            "areas_covered": [],
            "finished_ms": 2
        });
        fs::write(self.cwd.join(file), serde_json::to_vec(&summary).unwrap()).unwrap();
    }

    fn edit_spec(&self, edit: impl FnOnce(String) -> String) {
        let path = self.cwd.join(PUBLISH);
        fs::write(&path, edit(fs::read_to_string(&path).unwrap())).unwrap();
    }

    fn run(&self, flags: &[&str]) -> (InvokeResult, Vec<String>) {
        self.run_as(flags, "human", false)
    }

    fn run_as(&self, flags: &[&str], actor: &str, dry_run: bool) -> (InvokeResult, Vec<String>) {
        let mut printed = Vec::new();
        let reply = invoke(
            self,
            self,
            &self.state,
            InvokeParams {
                verb: "runs-remote".into(),
                argv: ["docs-publish", PUBLISH]
                    .into_iter()
                    .chain(flags.iter().copied())
                    .map(str::to_owned)
                    .collect(),
                cwd: self.cwd.to_str().unwrap().into(),
                actor: ActorView {
                    label: "operator".into(),
                    class: actor.into(),
                },
                dry_run,
                tty: false,
            },
            &mut |_: OutputStream, line| printed.push(line.to_owned()),
        );
        (reply, printed)
    }

    fn assert_no_writes(&self) {
        assert!(self.calls.lock().unwrap().is_empty());
        assert!(!self.state.join("runs/records.jsonl").exists());
    }

    fn refused(&self, message: &str) {
        let (reply, _) = self.run(&["--request"]);
        assert_eq!(reply.exit_code, 1, "{reply:?}");
        assert!(reply.result.unwrap()["error"]
            .as_str()
            .unwrap()
            .contains(message));
        self.assert_no_writes();
    }
}

impl HostCall for Rig {
    fn request(&self, request: Value) -> io::Result<Value> {
        self.calls.lock().unwrap().push(request.clone());
        let mut entry = self.approval.lock().unwrap();
        match request["type"].as_str().unwrap() {
            "approval.request" => {
                *entry = json!({
                    "id": ID,
                    "requester": "adapter:runs-remote",
                    "kind": request["kind"],
                    "subject": request["subject"],
                    "subject_sha256": request["subject_sha256"],
                    "state": "pending",
                });
            }
            "approval.consume" => {
                if request["id"] != entry["id"] || entry["state"] != "approved" {
                    return Ok(json!({"type": "error", "code": "E_APPROVAL_CONFLICT"}));
                }
                for key in ["kind", "subject", "subject_sha256"] {
                    if request[key] != entry[key] {
                        return Ok(json!({"type": "error", "code": "E_APPROVAL_CONFLICT"}));
                    }
                }
                entry["state"] = json!("consumed");
                entry["decider"] = json!("human:operator");
            }
            _ => panic!("unexpected approval call"),
        }
        Ok(json!({"type": "approval", "approval": *entry}))
    }
}

#[test]
fn the_default_and_dry_run_print_the_same_offline_plan() {
    let rig = Rig::new();
    let (reply, printed) = rig.run(&[]);
    let (dry, _) = rig.run_as(&[], "human", true);
    assert_eq!(reply.exit_code, 0, "{reply:?}");
    let plan = reply.result.unwrap();
    assert_eq!(dry.result.unwrap(), plan);
    assert_eq!(plan["host"], HOST);
    assert_eq!(plan["remote_dir"], REMOTE);
    assert_eq!(plan["site"]["files"], 1);
    assert_eq!(plan["site"]["digest"].as_str().unwrap().len(), 64);
    assert_eq!(plan["plan_digest"].as_str().unwrap().len(), 64);
    assert!(printed.iter().any(|line| line.contains("rsync")));
    assert!(printed.iter().any(|line| line.contains("ssh")));
    assert!(printed.iter().any(|line| line.contains("curl")));
    assert!(printed
        .iter()
        .any(|line| line.contains("swapped back once")));
    rig.assert_no_writes();
}

#[test]
fn requesting_approval_binds_the_plan_without_contacting_the_host() {
    let rig = Rig::new();
    let preview = rig.run(&[]).0.result.unwrap();
    let (reply, printed) = rig.run(&["--request"]);
    assert_eq!(reply.exit_code, 0, "{reply:?}");
    let pending = reply.result.unwrap();
    assert_eq!(pending["approval_id"], ID);
    assert!(printed.iter().any(|line| line.contains(ID)));
    assert!(!rig.state.join("runs").exists());
    let calls = rig.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["kind"], "runs.docs-publish");
    assert_eq!(calls[0]["subject_sha256"], preview["plan_digest"]);
}

#[test]
fn approval_flags_are_refused_for_dry_run_and_non_human_calls() {
    let rig = Rig::new();
    for flags in [&["--request"][..], &["--approval", ID][..]] {
        for (actor, dry_run, error) in [
            ("ai", false, "only a person"),
            ("human", true, "live invocation"),
        ] {
            let (reply, _) = rig.run_as(flags, actor, dry_run);
            assert_ne!(reply.exit_code, 0, "{reply:?}");
            assert!(reply.result.unwrap()["error"]
                .as_str()
                .unwrap()
                .contains(error));
        }
    }
    rig.assert_no_writes();
}

#[async_trait]
impl SshRunner for Rig {
    async fn run(&self, argv: &[String]) -> io::Result<SshOutput> {
        panic!("unexpected ssh call: {argv:?}");
    }
}

#[test]
fn a_failed_lint_summary_blocks_approval() {
    let rig = Rig::new();
    rig.summary(LINT, "FAIL", TREE);
    rig.refused("lint_summary");
}

#[test]
fn a_failed_build_summary_blocks_approval() {
    let rig = Rig::new();
    rig.summary(BUILD, "FAIL", TREE);
    rig.refused("build_summary");
}

#[test]
fn a_partial_pass_blocks_approval() {
    let rig = Rig::new();
    rig.summary(BUILD, "PARTIAL PASS", TREE);
    rig.refused("PARTIAL PASS");
}

#[test]
fn different_summary_trees_block_approval() {
    let rig = Rig::new();
    rig.summary(BUILD, "PASS", "other-tree");
    rig.refused("build_summary");
}

#[test]
fn a_missing_tree_or_mismatched_tree_label_blocks_approval() {
    let rig = Rig::new();
    rig.summary(LINT, "PASS", "");
    rig.refused("lint_summary");
    rig.summary(LINT, "PASS", TREE);
    rig.edit_spec(|spec| spec.replace(TREE, "other-tree"));
    rig.refused("tree");
}

#[test]
fn an_invalid_summary_schema_blocks_approval() {
    let rig = Rig::new();
    let path = rig.cwd.join(LINT);
    let mut summary: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    summary["version"] = json!(2);
    fs::write(path, serde_json::to_vec(&summary).unwrap()).unwrap();
    rig.refused("lint_summary");
}

#[test]
fn symlinks_in_the_site_block_approval() {
    let rig = Rig::new();
    symlink("index.html", rig.cwd.join("public/link.html")).unwrap();
    rig.refused("site_dir");
    fs::remove_file(rig.cwd.join("public/link.html")).unwrap();
    symlink("public", rig.cwd.join("site-link")).unwrap();
    rig.edit_spec(|spec| spec.replace("\"public\"", "\"site-link\""));
    rig.refused("site_dir");
}

#[test]
fn a_site_outside_the_working_directory_is_refused() {
    let rig = Rig::new();
    let outside = rig._root.path().join("elsewhere");
    fs::create_dir(&outside).unwrap();
    rig.edit_spec(|spec| spec.replace("public", outside.to_str().unwrap()));
    rig.refused("site_dir");
}

#[test]
fn an_oversized_site_is_refused() {
    let rig = Rig::new();
    let file = fs::File::create(rig.cwd.join("public/big")).unwrap();
    file.set_len(1024 * 1024 * 1024 + 1).unwrap();
    rig.refused("site_dir");
}

#[test]
fn a_remote_directory_must_be_strictly_inside_its_base() {
    let rig = Rig::new();
    for remote in ["/docsite/site", "/docs", "/docs/../elsewhere"] {
        rig.write_spec("http://127.0.0.1:1/", remote);
        rig.refused("remote_dir");
    }
}

#[test]
fn live_checks_require_http_urls_without_credentials() {
    let rig = Rig::new();
    for url in [
        "https://user:password@docs.invalid/",
        "https://@docs.invalid/",
        "file:///etc/hostname",
    ] {
        rig.write_spec(url, REMOTE);
        rig.refused("live");
    }
}

#[test]
fn campaign_summaries_carry_the_configured_tree() {
    let rig = Rig::new();
    fs::write(
        rig.cwd.join("lint.toml"),
        format!(
            r#"name = "lint"
tree = "{TREE}"
[[rows]]
id = "lint"
argv = ["sh", "-c", "printf 'LINT OK\\n'"]
timeout_secs = 5
pass_line = "^LINT OK$"
"#
        ),
    )
    .unwrap();
    let state = rig.state.with_file_name("runs");
    fs::create_dir_all(&state).unwrap();
    let run = execute(
        &state,
        &InvokeParams {
            verb: "runs-campaign".into(),
            argv: vec!["start".into(), "lint.toml".into()],
            cwd: rig.cwd.to_str().unwrap().into(),
            actor: ActorView {
                class: "human".into(),
                label: "operator".into(),
            },
            dry_run: false,
            tty: false,
        },
    )
    .unwrap();
    assert_eq!(run.data["verdict"], "PASS", "{}", run.text);
    let path = Path::new(run.data["summary"].as_str().unwrap());
    let summary: Value = serde_json::from_slice(&fs::read(state.join(path)).unwrap()).unwrap();
    assert_eq!(summary["tree_hash"], TREE);
}
