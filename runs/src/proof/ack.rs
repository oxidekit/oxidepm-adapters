use std::fs::OpenOptions;
use std::io::{self, Read};
use std::path::Path;

use oxidepm_adapter_proto::messages::InvokeParams;
use oxidepm_adapter_runs_kit::actor::require_human;
use oxidepm_adapter_runs_kit::approval::{Gate, HostCall};
use oxidepm_adapter_runs_kit::plan::Plan;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::local::VERB;
use crate::files::{check_private_dir, open_private};
use crate::record::{Record, State, Store};
use crate::skeleton::{lock_campaign, valid_campaign};
use crate::summary::{ProofLevel, Summary, SummaryVerdict};
use crate::verbs::{exec_option, usage, Reply};

const KIND: &str = "runs.proof.ack";
const PURPOSE: &str = "Record that a person saw this proof. ";
const MAX_SUMMARY_BYTES: u64 = 512 * 1024;

#[derive(Serialize, Deserialize)]
struct Acknowledgement {
    approval_id: String,
    decider: String,
    note: String,
    summary_sha256: String,
}

pub(super) fn ack(
    state: &Path,
    call: &InvokeParams,
    host: Option<&dyn HostCall>,
    id: &str,
    args: &[String],
) -> io::Result<Reply> {
    require_human(&call.actor)
        .map_err(|message| io::Error::new(io::ErrorKind::PermissionDenied, message))?;
    if call.dry_run {
        return Err(usage("acknowledging proof requires a live invocation"));
    }
    let mut args = args.to_vec();
    let note = exec_option(&mut args, "--note")?.map(|note| {
        note.chars().filter(|&ch| !ch.is_control() && !matches!(
            ch,
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )).take(200).collect::<String>()
    });
    let approval_id = exec_option(&mut args, "--approval")?;
    if !args.is_empty() {
        return Err(usage(super::USAGE));
    }
    let store = Store::open(state)?;
    let history = history(&store, id)?;
    let finished = completed(&history)?;
    let _lock = lock_campaign(&store, &finished.run.campaign)?
        .ok_or_else(|| io::Error::other("this campaign has an active run or acknowledgement"))?;
    let (_, sha256) = read_summary(&store, finished)?
        .ok_or_else(|| usage("the proof summary checksum has changed"))?;
    let host = host.ok_or_else(|| io::Error::other("proof acknowledgement needs the daemon"))?;
    let gate = Gate {
        host,
        adapter: "runs",
        actor: &call.actor,
        dry_run: call.dry_run,
    };
    if let Some(approval_id) = approval_id {
        let approval = get_approval(host, &approval_id)?;
        let saved_note = approval["purpose"]
            .as_str()
            .and_then(|purpose| purpose.strip_prefix(PURPOSE))
            .ok_or_else(|| usage("the approval does not match this proof"))?;
        let note = note.as_deref().unwrap_or(saved_note);
        let plan = plan(id, &sha256, note)?;
        let claimed = gate.consume(&plan, &approval_id)?;
        if !claimed.decider.starts_with("human:") {
            return Err(io::Error::other(
                "proof acknowledgement requires a human decision",
            ));
        }
        let ack = Acknowledgement {
            summary_sha256: sha256,
            decider: claimed.decider,
            approval_id: claimed.id,
            note: note.into(),
        };
        let record = store.append(
            &finished.run,
            State::Acknowledged,
            serde_json::to_value(ack)?,
        )?;
        Ok(Reply {
            exit_code: 0,
            text: format!("proof {id} acknowledged\n"),
            data: json!({"run_id": id, "record": crate::record::view(&record)}),
        })
    } else {
        let note = note.as_deref().unwrap_or_default();
        let approval = gate.request(&plan(id, &sha256, note)?, &format!("{PURPOSE}{note}"))?;
        let approval_id = approval["id"].as_str().unwrap_or_default();
        Ok(Reply {
            exit_code: 0,
            text: format!("approval {approval_id}\nRun oxidepm approvals approve {approval_id} in a terminal.\n"),
            data: json!({"run_id": id, "approval": approval}),
        })
    }
}

pub(super) fn show(state: &Path, host: Option<&dyn HostCall>, id: &str) -> io::Result<Reply> {
    let store = Store::open(state)?;
    let history = history(&store, id)?;
    let finished = completed(&history)?;
    let summary = read_summary(&store, finished)?;
    let mut proof_level = ProofLevel::BotProven;
    let mut note = String::new();
    if let (Some(host), Some((_, digest))) = (host, &summary) {
        let ack = history
            .iter()
            .rev()
            .filter(|record| record.state == State::Acknowledged)
            .filter_map(|record| {
                serde_json::from_value::<Acknowledgement>(record.detail.clone()).ok()
            })
            .find(|ack| &ack.summary_sha256 == digest);
        if let Some(ack) = ack {
            let binding = plan(id, digest, &ack.note)?;
            if get_approval(host, &ack.approval_id).is_ok_and(|approval| {
                approval["requester"] == "adapter:runs"
                    && approval["state"] == "consumed"
                    && approval["kind"] == KIND
                    && approval["subject"] == binding.subject
                    && approval["subject_sha256"] == binding.digest()
                    && approval["decider"] == ack.decider
                    && ack.decider.starts_with("human:")
            }) {
                proof_level = ProofLevel::PlayerSeen;
            }
        }
    }
    let verdict = if finished.state == State::Passed {
        SummaryVerdict::Pass
    } else {
        SummaryVerdict::Fail
    };
    if summary.is_none() {
        note = "the proof summary checksum has changed\n".into();
    }
    let verdict_text = if verdict == SummaryVerdict::Pass {
        "PASS"
    } else {
        "FAIL"
    };
    let level_text = match proof_level {
        ProofLevel::BotProven => "bot-proven",
        ProofLevel::PlayerSeen => "player-seen",
    };
    let mut data = json!({
        "run_id": id,
        "name": finished.run.campaign,
        "proof_level": proof_level,
        "verdict": verdict,
        "summary": finished.detail["summary"],
        "summary_sha256": finished.detail["summary_sha256"],
        "summary_verified": summary.is_some(),
    });
    if let Some((summary, _)) = summary {
        data["rows"] = serde_json::to_value(&summary.rows)?;
        for row in summary.rows.iter().filter(|row| row.code.is_some()) {
            note.push_str(&format!("{}: {}\n", row.id, row.text));
        }
    }
    Ok(Reply {
        exit_code: 0,
        text: format!("proof {id} {verdict_text} ({level_text})\n{note}"),
        data,
    })
}

fn plan(id: &str, sha256: &str, note: &str) -> io::Result<Plan> {
    Plan::new(
        KIND,
        format!("proof {id}"),
        json!({
            "run_id": id,
            "summary_sha256": sha256,
            "note": note,
        }),
    )
}

fn history(store: &Store, id: &str) -> io::Result<Vec<Record>> {
    if !valid_campaign(id) {
        return Err(usage("invalid proof run id"));
    }
    // Verify the chain before using a record as evidence.
    store.verify()?;
    store.history(id)
}

fn completed(records: &[Record]) -> io::Result<&Record> {
    records
        .iter()
        .rev()
        .find(|record| {
            record.run.verb == VERB
                && matches!(record.state, State::Passed | State::Failed)
                && record.detail["proof_level"] == "bot-proven"
                && record.detail["summary_sha256"].is_string()
        })
        .ok_or_else(|| usage("no completed proof with this run id"))
}

fn read_summary(store: &Store, finished: &Record) -> io::Result<Option<(Summary, String)>> {
    let dir = store.dir().join("summaries");
    check_private_dir(&dir)?;
    let mut bytes = Vec::new();
    open_private(
        &dir.join(format!("{}.json", finished.run.run_id)),
        OpenOptions::new().read(true),
    )?
    .take(MAX_SUMMARY_BYTES + 1)
    .read_to_end(&mut bytes)?;
    let digest = format!("{:x}", Sha256::digest(&bytes));
    if bytes.len() as u64 > MAX_SUMMARY_BYTES || finished.detail["summary_sha256"] != digest {
        return Ok(None);
    }
    let summary: Summary = serde_json::from_slice(&bytes)?;
    Ok(Some((summary, digest)))
}

fn get_approval(host: &dyn HostCall, id: &str) -> io::Result<Value> {
    let mut response = host.request(json!({"type": "approval.show", "id": id}))?;
    if response["type"] == "approval" && response["approval"]["id"] == id {
        Ok(response["approval"].take())
    } else {
        Err(io::Error::other(format!(
            "{}: {}",
            response["code"].as_str().unwrap_or("approval denied"),
            response["message"]
                .as_str()
                .unwrap_or("unexpected approval response"),
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;

    use oxidepm_adapter_proto::messages::ActorView;

    use super::*;

    const ID: &str = "apr_0123456789abcdef0123456789abcdef";
    const SPEC: &str = r#"
name = "session"
[[rows]]
id = "game"
argv = ["sh", "-c", "echo READY"]
timeout_secs = 5
[[expect]]
id = "ready"
kind = "must"
text = "READY"
"#;

    #[derive(Default)]
    struct Inbox {
        requests: RefCell<Vec<Value>>,
        approval: RefCell<Value>,
    }

    impl HostCall for Inbox {
        fn request(&self, request: Value) -> io::Result<Value> {
            self.requests.borrow_mut().push(request.clone());
            let mut approval = self.approval.borrow_mut();
            let not_found = json!({"type":"error","code":"E_APPROVAL_NOT_FOUND"});
            match request["type"].as_str() {
                Some("approval.request") => {
                    assert_eq!(request["kind"], KIND);
                    *approval = request;
                    approval["id"] = json!(ID);
                    approval["requester"] = json!("adapter:runs");
                    approval["state"] = json!("pending");
                }
                Some("approval.show") if request["id"] == ID => {}
                Some("approval.show") => return Ok(not_found),
                Some("approval.consume") => {
                    if request["id"] != ID {
                        return Ok(not_found);
                    }
                    if ["subject_sha256", "kind", "subject"]
                        .iter()
                        .any(|key| request[key] != approval[key])
                    {
                        return Ok(
                            json!({"type":"error","message":"the action does not match the approval"}),
                        );
                    }
                    if approval["state"] != "approved" {
                        return Ok(
                            json!({"type":"error","message":format!("approval is {}", approval["state"])}),
                        );
                    }
                    approval["state"] = json!("consumed");
                }
                other => panic!("unexpected inbox operation {other:?}"),
            }
            Ok(json!({"type":"approval","approval":*approval}))
        }
    }

    #[test]
    fn acknowledgement_requires_a_matching_human_approval_and_an_intact_summary() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        fs::create_dir(&state).unwrap();
        fs::write(root.path().join("proof.toml"), SPEC).unwrap();
        let inbox = Inbox::default();
        let call = |argv: &[&str], actor: &str, dry_run| {
            super::super::invoke(
                &state,
                &InvokeParams {
                    verb: VERB.into(),
                    argv: argv.iter().map(|arg| (*arg).into()).collect(),
                    cwd: root.path().to_str().unwrap().into(),
                    dry_run,
                    actor: ActorView {
                        class: actor.into(),
                        label: "fixture".into(),
                    },
                    tty: false,
                },
                Some(&inbox),
            )
        };

        call(&["run", "proof.toml"], "human", true).unwrap();
        assert!(inbox.requests.borrow().is_empty());
        let proof = call(&["run", "proof.toml"], "human", false).unwrap();
        assert_eq!(proof.exit_code, 0, "{}", proof.text);
        let id = proof.data["run_id"].as_str().unwrap();
        let store = Store::open(&state).unwrap();
        let before = store.verify().unwrap();
        assert!(call(&["ack", id], "ai", false)
            .unwrap_err()
            .to_string()
            .contains("only a person"));
        assert!(call(&["ack", id], "human", true).is_err());
        assert!(inbox.requests.borrow().is_empty());
        call(&["ack", id, "--note", "Pad checked"], "human", false).unwrap();
        assert_eq!(inbox.requests.borrow().len(), 1);
        assert_eq!(inbox.requests.borrow()[0]["type"], "approval.request");
        assert_eq!(store.verify().unwrap(), before);
        assert_eq!(
            call(&["show", id], "human", false).unwrap().data["proof_level"],
            "bot-proven"
        );
        assert!(call(
            &[
                "ack",
                id,
                "--approval",
                "apr_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            ],
            "human",
            false
        )
        .is_err());
        assert!(call(&["ack", id, "--approval", ID], "human", false).is_err());
        inbox.approval.borrow_mut()["state"] = json!("approved");
        inbox.approval.borrow_mut()["decider"] = json!("human:fixture");
        assert!(call(
            &["ack", id, "--approval", ID, "--note", "different"],
            "human",
            false
        )
        .is_err());
        assert!(call(&["ack", id, "--approval", ID], "ai", false).is_err());
        assert_eq!(inbox.approval.borrow()["state"], "approved");
        let ack = call(&["ack", id, "--approval", ID], "human", false).unwrap();
        assert_eq!(ack.data["record"]["detail"]["note"], "Pad checked");
        assert_eq!(ack.data["record"]["detail"]["decider"], "human:fixture");
        assert_eq!(
            call(&["show", id], "human", false).unwrap().data["proof_level"],
            "player-seen"
        );
        assert!(call(&["ack", id, "--approval", ID], "human", false).is_err());
        assert_eq!(store.verify().unwrap(), before + 1);
        let path = state.join(proof.data["summary"].as_str().unwrap());
        let mut bytes = fs::read(&path).unwrap();
        bytes.push(b'\n');
        fs::write(&path, bytes).unwrap();
        assert_eq!(
            call(&["show", id], "human", false).unwrap().data["proof_level"],
            "bot-proven"
        );
    }
}
