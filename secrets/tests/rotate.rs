mod support;

use std::fs::{self, Permissions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use oxidepm_adapter_kit::scrub::digest_hex;
use oxidepm_adapter_proto::messages::{ActorView, InvokeParams};
use oxidepm_adapter_secrets::{Error, SecretsService, State};
use oxidepm_runtime_testkit::{core_bins, wait_for, Env, Run};
use serde_json::{json, Value};
use support::{
    approval, approve, decide, invoke, refused, result, uses, write_policy, write_private, NAME,
};

const PURPOSE: &str = "Rotate fixture secret";
const OLD_VALUE: &str = "OLD_ROTATE_SECRET_MARKER_123456";

fn state_dir(env: &Env) -> PathBuf {
    fs::canonicalize(env.adapter_state_dir(NAME)).unwrap()
}

fn policy_with(env: &Env, extra: &str) -> String {
    let state = env.adapter_state_dir(NAME);
    format!(
        r#"[secret.RotateMe]
backend = "envfile"
key = "{}/values.env#TOKEN"
purpose = "{PURPOSE}"
apps = ["sample-app"]
ttl_secs = 90
{extra}"#,
        state.display(),
    )
}

fn envfile_bytes(value: &str) -> Vec<u8> {
    format!(
        "# Header comment kept verbatim\n\nOTHER=\"quoted value\"\nTOKEN={value}\nexport EXTRA=keep-me # inline\n"
    )
    .into_bytes()
}

fn setup(extra_policy: &str, env_bytes: &[u8]) -> Option<Env> {
    let env = support::service()?;
    write_private(&env, "values.env", env_bytes);
    write_policy(&env, &policy_with(&env, extra_policy));
    Some(env)
}

fn inbox(env: &Env) -> Vec<Value> {
    env.rpc(json!({"type": "approval.list"}))["approvals"]
        .as_array()
        .unwrap()
        .clone()
}

fn rotations(env: &Env) -> Value {
    let path = env.adapter_state_dir(NAME).join("rotations.json");
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn extract_token(env: &Env) -> String {
    let text = fs::read_to_string(state_dir(env).join("values.env")).unwrap();
    text.lines()
        .find_map(|line| line.strip_prefix("TOKEN="))
        .expect("TOKEN line missing")
        .to_owned()
}

fn agent_rpc(env: &Env, request: Value) -> Value {
    let mut socket = UnixStream::connect(env.home.join("agent.sock")).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let envelope = json!({
        "protocol": 2,
        "request_id": "rotate-test",
        "actor": "ai:fixture",
        "request": request,
    });
    writeln!(socket, "{envelope}").unwrap();
    let mut line = String::new();
    BufReader::new(socket).read_line(&mut line).unwrap();
    serde_json::from_str::<Value>(&line).unwrap()["response"].clone()
}

fn files_except(root: &Path, skip: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            files_except(&path, skip, out);
        } else if kind.is_file() && path != skip {
            out.push(path);
        }
    }
}

fn contains_bytes(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

fn run_plain(env: &Env, args: &[&str]) -> Run {
    let mut cmd = vec![NAME];
    cmd.extend_from_slice(args);
    env.cli_raw(&cmd)
}

#[test]
fn checklist_lists_every_dependant_in_order_and_cleans_hostile_text() {
    let extra = "dependants = [\"keyring unlock hook\", \"\\u001b[31msudoers\\u202e\\n note\", \"backup tool\"]\n";
    let Some(env) = setup(extra, &envfile_bytes(OLD_VALUE)) else {
        return;
    };
    let expected_checklist = json!([
        "keyring unlock hook",
        "[31msudoers note",
        "backup tool",
        "The old value stops working here.",
        "Nothing is changed in the places listed.",
        "No host or account is contacted.",
    ]);

    let dry = env.cli_raw(&["--json", "--dry-run", NAME, "rotate", "RotateMe"]);
    let dry_res = result(dry);
    assert_eq!(dry_res["dry_run"], true);
    assert_eq!(dry_res["checklist"], expected_checklist);
    assert!(inbox(&env).is_empty());

    let plain = run_plain(&env, &["rotate", "RotateMe"]);
    assert_eq!(plain.code, 0, "{}", plain.all());
    assert!(!plain.stdout.contains('\x1b'));
    assert!(!plain.stdout.contains('\u{202e}'));
    let pos1 = plain.stdout.find("keyring unlock hook").unwrap();
    let pos2 = plain.stdout.find("[31msudoers note").unwrap();
    let pos3 = plain.stdout.find("backup tool").unwrap();
    let pos4 = plain
        .stdout
        .find("The old value stops working here.")
        .unwrap();
    let pos5 = plain
        .stdout
        .find("Nothing is changed in the places listed.")
        .unwrap();
    let pos6 = plain
        .stdout
        .find("No host or account is contacted.")
        .unwrap();
    assert!(pos1 < pos2 && pos2 < pos3 && pos3 < pos4 && pos4 < pos5 && pos5 < pos6);

    let last = plain
        .stdout
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .unwrap();
    let val: Value = serde_json::from_str(last).unwrap();
    assert_eq!(val["checklist"], expected_checklist);
    let id = val["id"].as_str().unwrap();
    let row = approval(&env, id);
    assert_eq!(row["state"], "pending");
    assert_eq!(row["requester"], "adapter:secrets");
    let key_ptr = format!("{}/values.env#TOKEN", env.adapter_state_dir(NAME).display());
    let policy_digest = digest_hex(policy_with(&env, extra).as_bytes());
    let key_digest = digest_hex(key_ptr.as_bytes());
    let expected_digest =
        digest_hex(format!("secrets.rotate|RotateMe|{key_digest}|{policy_digest}|0").as_bytes());
    assert_eq!(row["subject_sha256"], expected_digest);
}

#[test]
fn dry_run_creates_no_approval_and_no_file_change() {
    let initial = envfile_bytes(OLD_VALUE);
    let Some(env) = setup("dependants = [\"backup tool\"]\n", &initial) else {
        return;
    };
    let dry = env.cli_raw(&["--json", "--dry-run", NAME, "rotate", "RotateMe"]);
    assert_eq!(result(dry)["dry_run"], true);
    assert!(inbox(&env).is_empty());
    assert_eq!(
        fs::read(state_dir(&env).join("values.env")).unwrap(),
        initial
    );
    assert!(!state_dir(&env).join("rotations.json").exists());

    let req = result(invoke(&env, &["rotate", "RotateMe"]));
    let id = req["id"].as_str().unwrap();
    approve(&env, id);
    let dry_apply = env.cli_raw(&["--json", "--dry-run", NAME, "rotate-apply", id]);
    refused(dry_apply, "live_required");
    assert_eq!(approval(&env, id)["state"], "approved");
    assert_eq!(
        fs::read(state_dir(&env).join("values.env")).unwrap(),
        initial
    );
}

#[test]
fn rotate_refuses_unknown_name_non_envfile_and_missing_file_or_key_before_approval() {
    let Some(env) = setup("", &envfile_bytes(OLD_VALUE)) else {
        return;
    };
    let state = env.adapter_state_dir(NAME);
    let multi_policy = format!(
        r#"[secret.RotateMe]
backend = "envfile"
key = "{}/values.env#TOKEN"
purpose = "{PURPOSE}"
apps = ["sample-app"]

[secret.PassOnly]
backend = "pass"
key = "fixture/token"
purpose = "{PURPOSE}"
apps = ["sample-app"]
"#,
        state.display(),
    );
    write_policy(&env, &multi_policy);

    refused(invoke(&env, &["rotate", "UnknownSecret"]), "denied");
    refused(invoke(&env, &["rotate", "PassOnly"]), "backend_unavailable");

    fs::remove_file(state_dir(&env).join("values.env")).unwrap();
    refused(invoke(&env, &["rotate", "RotateMe"]), "file_missing");

    write_private(&env, "values.env", b"OTHER=something-else\n");
    refused(invoke(&env, &["rotate", "RotateMe"]), "missing_key");

    assert!(inbox(&env).is_empty());
}

#[test]
fn ai_actor_is_refused_for_rotate_and_rotate_apply() {
    let initial = envfile_bytes(OLD_VALUE);
    let Some(env) = setup("", &initial) else {
        return;
    };
    let req = result(invoke(&env, &["rotate", "RotateMe"]));
    let id = req["id"].as_str().unwrap();
    approve(&env, id);

    for args in [&["rotate", "RotateMe"][..], &["rotate-apply", id]] {
        let answer = agent_rpc(
            &env,
            json!({
                "type": "adapter",
                "op": "invoke",
                "verb": NAME,
                "cwd": env.project(),
                "argv": args,
            }),
        );
        assert_eq!(answer["code"], "E_POLICY_DENIED", "{answer}");

        let cli = Command::new(&core_bins().cli)
            .arg(NAME)
            .args(args)
            .env("HOME", &env.home)
            .env("OXIDEPM_HOME", &env.home)
            .env("OXIDEPM_ACTOR", "ai:demo")
            .current_dir(env.project())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!cli.status.success());
    }

    assert_eq!(approval(&env, id)["state"], "approved");
    assert_eq!(
        fs::read(state_dir(&env).join("values.env")).unwrap(),
        initial
    );
    assert_eq!(inbox(&env).len(), 1);
}

#[test]
fn adapter_returns_human_required_for_ai_actor_on_rotation_verbs() {
    let dir = tempfile::tempdir().unwrap();
    let service = SecretsService::new(State::open(dir.path()));
    let ai = ActorView {
        class: "ai".into(),
        label: "ai:demo".into(),
    };
    for argv in [
        vec!["rotate".to_owned(), "RotateMe".to_owned()],
        vec![
            "rotate-apply".to_owned(),
            "apr_00000000000000000000000000000001".to_owned(),
        ],
    ] {
        let call = InvokeParams {
            verb: "secrets".into(),
            argv,
            cwd: "/".into(),
            dry_run: false,
            actor: ai.clone(),
            tty: false,
        };
        let err = service.check_actor(&call.actor).unwrap_err();
        assert_eq!(err, Error::HumanRequired);
        assert_eq!(err.code(), "human_required");
    }
}

#[test]
fn apply_without_approved_approval_does_nothing_and_leaves_file_identical() {
    let initial = envfile_bytes(OLD_VALUE);
    let Some(env) = setup("", &initial) else {
        return;
    };
    let pending = result(invoke(&env, &["rotate", "RotateMe"]))["id"]
        .as_str()
        .unwrap()
        .to_owned();
    refused(invoke(&env, &["rotate-apply", &pending]), "not_approved");
    assert_eq!(approval(&env, &pending)["state"], "pending");

    let denied = result(invoke(&env, &["rotate", "RotateMe"]))["id"]
        .as_str()
        .unwrap()
        .to_owned();
    decide(&env, &denied, "deny");
    refused(invoke(&env, &["rotate-apply", &denied]), "not_approved");
    assert_eq!(approval(&env, &denied)["state"], "denied");

    refused(
        invoke(
            &env,
            &["rotate-apply", "apr_00000000000000000000000000000099"],
        ),
        "unknown_grant",
    );
    assert_eq!(
        fs::read(state_dir(&env).join("values.env")).unwrap(),
        initial
    );
    assert!(!state_dir(&env).join("rotations.json").exists());
}

#[test]
fn apply_rotates_one_line_tracks_generations_and_markers_and_forbids_reuse() {
    let initial = envfile_bytes(OLD_VALUE);
    let Some(env) = setup("rotate_length = 40\n", &initial) else {
        return;
    };

    // First rotation (0 -> 1)
    let req1 = result(invoke(&env, &["rotate", "RotateMe"]));
    let id1 = req1["id"].as_str().unwrap().to_owned();
    approve(&env, &id1);
    let applied1 = result(invoke(&env, &["rotate-apply", &id1]));
    assert_eq!(applied1["state"], "rotated");
    assert_eq!(applied1["generation"], 1);
    assert!(applied1["rotated_at"].is_string());

    let env_path = state_dir(&env).join("values.env");
    let mode = fs::metadata(&env_path).unwrap().mode() & 0o7777;
    assert_eq!(mode, 0o600);
    let gen1_val = extract_token(&env);
    assert_eq!(gen1_val.len(), 40);
    assert!(gen1_val.bytes().all(|b| b.is_ascii_alphanumeric()));
    assert_ne!(gen1_val, OLD_VALUE);
    // Every other line and comment is byte-for-byte identical.
    assert_eq!(fs::read(&env_path).unwrap(), envfile_bytes(&gen1_val));

    // rotations.json mode 0600, generation 1, marker != previous_marker.
    let rot_path = state_dir(&env).join("rotations.json");
    assert_eq!(fs::metadata(&rot_path).unwrap().mode() & 0o7777, 0o600);
    let rot1 = rotations(&env);
    let rec1 = &rot1["secrets"]["RotateMe"];
    assert_eq!(rec1["generation"], 1);
    let marker1 = rec1["marker"].as_str().unwrap().to_owned();
    let prev1 = rec1["previous_marker"].as_str().unwrap().to_owned();
    assert_eq!(marker1.len(), 16);
    assert_eq!(prev1.len(), 16);
    assert!(marker1
        .bytes()
        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    assert!(prev1
        .bytes()
        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    assert_ne!(marker1, prev1);

    // Status exposes generation and rotated_at, never marker or salt.
    let status1 = result(invoke(&env, &["status"]));
    assert_eq!(status1["rotations"][0]["name"], "RotateMe");
    assert_eq!(status1["rotations"][0]["generation"], 1);
    assert_eq!(status1["rotations"][0]["rotated_at"], rec1["rotated_at"]);
    let status_text = status1.to_string();
    assert!(!status_text.contains(&marker1));
    assert!(!status_text.contains(&prev1));
    assert!(!status_text.contains("marker"));
    assert!(!status_text.contains("salt"));

    // Audit note present.
    assert!(uses(&env)["audit"]
        .as_array()
        .unwrap()
        .contains(&json!(format!(
            "rotated RotateMe (approval {id1}): generation 1"
        ))));

    // Approval cannot be reused.
    refused(invoke(&env, &["rotate-apply", &id1]), "unknown_grant");

    // Second rotation (1 -> 2)
    let req2 = result(invoke(&env, &["rotate", "RotateMe"]));
    let id2 = req2["id"].as_str().unwrap().to_owned();
    approve(&env, &id2);
    let applied2 = result(invoke(&env, &["rotate-apply", &id2]));
    assert_eq!(applied2["generation"], 2);

    let gen2_val = extract_token(&env);
    assert_eq!(gen2_val.len(), 40);
    assert!(gen2_val.bytes().all(|b| b.is_ascii_alphanumeric()));
    assert_ne!(gen2_val, gen1_val);
    assert_eq!(fs::read(&env_path).unwrap(), envfile_bytes(&gen2_val));

    let rot2 = rotations(&env);
    let rec2 = &rot2["secrets"]["RotateMe"];
    assert_eq!(rec2["generation"], 2);
    let marker2 = rec2["marker"].as_str().unwrap();
    let prev2 = rec2["previous_marker"].as_str().unwrap();
    assert_eq!(prev2, marker1);
    assert_ne!(marker2, marker1);

    assert!(uses(&env)["audit"]
        .as_array()
        .unwrap()
        .contains(&json!(format!(
            "rotated RotateMe (approval {id2}): generation 2"
        ))));

    // An approval bound to generation 2 is invalidated if another rotation advances to generation 3.
    let stale_id = result(invoke(&env, &["rotate", "RotateMe"]))["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let winner_id = result(invoke(&env, &["rotate", "RotateMe"]))["id"]
        .as_str()
        .unwrap()
        .to_owned();
    approve(&env, &stale_id);
    approve(&env, &winner_id);
    assert_eq!(
        result(invoke(&env, &["rotate-apply", &winner_id]))["generation"],
        3
    );
    refused(
        invoke(&env, &["rotate-apply", &stale_id]),
        "approval_binding",
    );

    // Cross-verb approval misuse is refused in both directions.
    let use_id = result(invoke(
        &env,
        &[
            "request",
            "RotateMe",
            "--purpose",
            PURPOSE,
            "--app",
            "sample-app",
        ],
    ))["requests"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    approve(&env, &use_id);
    refused(invoke(&env, &["rotate-apply", &use_id]), "approval_binding");
    let rot_id = result(invoke(&env, &["rotate", "RotateMe"]))["id"]
        .as_str()
        .unwrap()
        .to_owned();
    approve(&env, &rot_id);
    refused(invoke(&env, &["use", &rot_id]), "approval_binding");
}

#[test]
fn unsupported_shapes_are_refused_and_file_stays_byte_identical() {
    let Some(env) = setup("", &envfile_bytes(OLD_VALUE)) else {
        return;
    };
    let req = result(invoke(&env, &["rotate", "RotateMe"]));
    let id = req["id"].as_str().unwrap().to_owned();
    approve(&env, &id);

    for (bytes, expected_code) in [
        (
            &b"TOKEN=\"quoted-value-sample\"\n"[..],
            "unsupported_format",
        ),
        (&b"TOKEN='single-quoted-sample'\n"[..], "unsupported_format"),
        (
            &b"TOKEN=\"line-one\\nline-two\"\n"[..],
            "unsupported_format",
        ),
        (&b"export TOKEN=exported-sample\n"[..], "unsupported_format"),
        (
            &b"TOKEN=first-sample\nTOKEN=second-sample\n"[..],
            "duplicate_key",
        ),
        (&b"OTHER=no-token-here\n"[..], "missing_key"),
    ] {
        write_private(&env, "values.env", bytes);
        refused(invoke(&env, &["rotate-apply", &id]), expected_code);
        assert_eq!(fs::read(state_dir(&env).join("values.env")).unwrap(), bytes);
        assert_eq!(approval(&env, &id)["state"], "approved");
    }
    assert!(!state_dir(&env).join("rotations.json").exists());
}

#[test]
fn failure_before_consume_leaves_approval_usable_and_cleans_temp_file() {
    let initial = envfile_bytes(OLD_VALUE);
    let Some(env) = setup("", &initial) else {
        return;
    };
    let req = result(invoke(&env, &["rotate", "RotateMe"]));
    let id = req["id"].as_str().unwrap().to_owned();
    approve(&env, &id);

    // Make the state directory read-only so staging the temp file fails before consume.
    let sdir = state_dir(&env);
    fs::set_permissions(&sdir, Permissions::from_mode(0o500)).unwrap();
    let failed = invoke(&env, &["rotate-apply", &id]);
    fs::set_permissions(&sdir, Permissions::from_mode(0o700)).unwrap();

    refused(failed, "rotate_write");
    assert_eq!(approval(&env, &id)["state"], "approved");
    assert_eq!(fs::read(sdir.join("values.env")).unwrap(), initial);
    // No stray temporary files remain.
    for entry in fs::read_dir(&sdir).unwrap() {
        let name = entry.unwrap().file_name();
        let name = name.to_str().unwrap();
        assert!(!name.contains(".tmp"), "stray temp file: {name}");
    }

    // With write permission restored, the same approval still works.
    let ok = result(invoke(&env, &["rotate-apply", &id]));
    assert_eq!(ok["state"], "rotated");
    assert_eq!(ok["generation"], 1);
}

#[test]
fn policy_edit_between_request_and_apply_invalidates_approval() {
    let initial = envfile_bytes(OLD_VALUE);
    let Some(env) = setup("dependants = [\"first\"]\n", &initial) else {
        return;
    };
    let req = result(invoke(&env, &["rotate", "RotateMe"]));
    let id = req["id"].as_str().unwrap().to_owned();
    approve(&env, &id);

    write_policy(&env, &policy_with(&env, "dependants = [\"changed\"]\n"));
    refused(invoke(&env, &["rotate-apply", &id]), "policy_changed");
    assert_eq!(
        fs::read(state_dir(&env).join("values.env")).unwrap(),
        initial
    );

    // Restoring policy does not resurrect the revoked grant.
    write_policy(&env, &policy_with(&env, "dependants = [\"first\"]\n"));
    refused(invoke(&env, &["rotate-apply", &id]), "unknown_grant");
}

#[test]
fn old_and_new_values_appear_only_in_the_envfile() {
    let initial = envfile_bytes(OLD_VALUE);
    let Some(env) = setup("dependants = [\"backup tool\"]\n", &initial) else {
        return;
    };
    let rotate_run = invoke(&env, &["rotate", "RotateMe"]);
    let rotate_all = rotate_run.all();
    let id = result(rotate_run)["id"].as_str().unwrap().to_owned();
    approve(&env, &id);
    let apply_run = invoke(&env, &["rotate-apply", &id]);
    assert_eq!(apply_run.code, 0, "{}", apply_run.all());

    let new_value = extract_token(&env);
    assert_ne!(new_value, OLD_VALUE);
    assert_eq!(new_value.len(), 32);

    let status_run = invoke(&env, &["status"]);
    let list_run = invoke(&env, &["list"]);
    let check_run = invoke(&env, &["policy", "check"]);
    assert_eq!(status_run.code, 0, "{}", status_run.all());
    assert_eq!(list_run.code, 0, "{}", list_run.all());
    assert_eq!(check_run.code, 0, "{}", check_run.all());

    let audit_dir = env.home.join("audit");
    assert!(wait_for(5, || {
        fs::read_to_string(audit_dir.join("audit.jsonl"))
            .unwrap_or_default()
            .contains("Adapter reported a note")
    }));

    let command_outputs = [
        rotate_all,
        apply_run.all(),
        status_run.all(),
        list_run.all(),
        check_run.all(),
        approval(&env, &id).to_string(),
        env.daemon_stderr(),
    ];
    for text in &command_outputs {
        assert!(!text.contains(OLD_VALUE), "old value leaked in output");
        assert!(!text.contains(&new_value), "new value leaked in output");
    }

    let source = state_dir(&env).join("values.env");
    let mut paths = Vec::new();
    files_except(
        &fs::canonicalize(env.dir.path()).unwrap(),
        &source,
        &mut paths,
    );
    assert!(paths.iter().any(|p| p.ends_with("uses.json")));
    assert!(paths.iter().any(|p| p.ends_with("rotations.json")));
    assert!(paths.iter().any(|p| p.ends_with("audit.jsonl")));
    for path in paths {
        let bytes = fs::read(&path).unwrap_or_default();
        assert!(
            !contains_bytes(&bytes, OLD_VALUE),
            "old value leaked into {}",
            path.display()
        );
        assert!(
            !contains_bytes(&bytes, &new_value),
            "new value leaked into {}",
            path.display()
        );
    }
}
