//! Approved runs: the value reaches only the stdin of the exact policy command.
//!
//! The commands are standard system programs. A program built for the tests would sit in the
//! build directory, which the confined adapter can neither read nor start.

mod support;

use std::fs::{self, DirBuilder, Permissions};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use oxidepm_adapter_kit::scrub::digest_hex;
use oxidepm_runtime_testkit::{Env, Run};
use serde_json::{json, Value};
use support::{
    approval, approve, decide, invoke, program, refused, result, uses, write_policy, write_private,
    NAME,
};

const PURPOSE: &str = "Run fixture command";

fn policy(env: &Env, argv: &[String], ttl: u32) -> String {
    let state = env.adapter_state_dir(NAME);
    format!(
        "[secret.Run]\nbackend = \"envfile\"\nkey = \"{}/values.env#TOKEN\"\npurpose = \"{PURPOSE}\"\napps = [\"unused-app\"]\nexec = {}\nttl_secs = {ttl}\n",
        state.display(),
        serde_json::to_string(argv).unwrap(),
    )
}

fn sh(script: &str) -> Vec<String> {
    vec![program("sh"), "-c".into(), script.into()]
}

/// The enabled adapter with `value` under `TOKEN` and a policy that runs `argv`.
fn setup(value: &str, argv: &[String], ttl: u32) -> Option<Env> {
    let env = support::service()?;
    write_private(&env, "values.env", format!("TOKEN={value}\n").as_bytes());
    write_policy(&env, &policy(&env, argv, ttl));
    Some(env)
}

fn request(env: &Env) -> String {
    let requested = result(invoke(
        env,
        &["request", "Run", "--purpose", PURPOSE, "--run"],
    ));
    requested["requests"][0]["id"].as_str().unwrap().into()
}

fn approved(env: &Env) -> String {
    let id = request(env);
    approve(env, &id);
    id
}

/// `secrets use ID` without `--json`, so the command's output is shown. The last line is the
/// verb's result.
fn run_shown(env: &Env, id: &str) -> (Run, Value) {
    let run = env.cli_raw(&[NAME, "use", id]);
    let last = run
        .stdout
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .unwrap_or_default();
    let value = serde_json::from_str(last).unwrap_or_else(|_| panic!("{}", run.all()));
    (run, value)
}

fn state(env: &Env) -> PathBuf {
    fs::canonicalize(env.adapter_state_dir(NAME)).unwrap()
}

fn notes(env: &Env) -> Vec<String> {
    uses(env)["audit"]
        .as_array()
        .unwrap()
        .iter()
        .map(|note| note.as_str().unwrap().to_owned())
        .collect()
}

/// The use count of the request group holding approval `id`.
fn used_in_batch(env: &Env, id: &str) -> Value {
    let uses = uses(env);
    uses["batches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|batch| {
            batch["grants"]
                .as_array()
                .unwrap()
                .iter()
                .any(|grant| grant["id"] == id)
        })
        .map(|batch| batch["used"].clone())
        .unwrap_or(Value::Null)
}

fn alive(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit_once(") ")
            .is_some_and(|(_, rest)| !rest.starts_with('Z'))
    })
}

struct Process {
    cmdline: Vec<u8>,
    environ: Option<Vec<u8>>,
    cwd: Option<PathBuf>,
}

fn processes() -> Vec<Process> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.parse::<u32>().is_ok())
        })
        .filter_map(|entry| {
            let path = entry.path();
            Some(Process {
                cmdline: fs::read(path.join("cmdline")).ok()?,
                environ: fs::read(path.join("environ")).ok(),
                cwd: fs::read_link(path.join("cwd")).ok(),
            })
        })
        .collect()
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

/// Every regular file below `root`, except `skip`.
fn files(root: &Path, skip: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            files(&path, skip, out);
        } else if kind.is_file() && path != skip {
            out.push(path);
        }
    }
}

#[test]
fn command_receives_the_value_on_stdin() {
    let value = "stdin-value-marker-first";
    let Some(env) = setup(value, &sh("pwd; sha256sum"), 120) else {
        return;
    };
    let id = approved(&env);
    let (run, used) = run_shown(&env, &id);
    assert_eq!(run.code, 0, "{}", run.all());
    // sha256sum prints its digest only after the end of its input.
    let digest = format!("{}  -", digest_hex(value.as_bytes()));
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(
        lines[..2],
        [state(&env).join("run").to_str().unwrap(), digest.as_str()],
        "{}",
        run.all()
    );
    assert_eq!(used["state"], "consumed");
    assert_eq!(used["exit_code"], 0);
    assert_eq!(used["timed_out"], false);
    assert_eq!(used["truncated"], false);
    assert_eq!(
        used["output_bytes"],
        (lines[0].len() + digest.len() + 2) as u64
    );
    assert_eq!(approval(&env, &id)["state"], "consumed");
    assert!(!state(&env).join("run").exists());
    assert!(!run.all().contains(value));
}

#[test]
fn value_is_absent_from_argv_environ_cwd_files_logs_audit_status_and_result() {
    let value = "absent-value-marker-second";
    let argv = [
        program("sh"),
        "-c".into(),
        "cat > /dev/null; sleep 2; echo done".into(),
        "absent-argv-marker".into(),
    ];
    let Some(env) = setup(value, &argv, 120) else {
        return;
    };
    let id = approved(&env);
    let run_dir = state(&env).join("run");
    let (run, seen) = thread::scope(|scope| {
        let running = scope.spawn(|| run_shown(&env, &id));
        let mut seen = 0;
        while !running.is_finished() {
            for process in processes() {
                assert!(
                    !contains(&process.cmdline, value),
                    "a command line holds the value"
                );
                if let Some(environ) = &process.environ {
                    assert!(!contains(environ, value), "an environment holds the value");
                }
                if contains(&process.cmdline, "absent-argv-marker") {
                    // The approved command itself: the exact argv, two fixed variables and
                    // the private working directory, which holds nothing.
                    let expected: Vec<u8> = argv
                        .iter()
                        .flat_map(|arg| [arg.as_bytes(), b"\0"].concat())
                        .collect();
                    assert_eq!(process.cmdline, expected);
                    let environ = process.environ.as_deref().expect("readable environment");
                    let mut variables: Vec<&[u8]> = environ
                        .split(|byte| *byte == 0)
                        .filter(|variable| !variable.is_empty())
                        .collect();
                    variables.sort();
                    assert_eq!(variables, [&b"LANG=C"[..], b"PATH=/usr/bin:/bin"]);
                    assert_eq!(process.cwd.as_deref(), Some(run_dir.as_path()));
                    // The directory is removed as soon as the command ends.
                    if let Ok(entries) = fs::read_dir(&run_dir) {
                        assert_eq!(entries.count(), 0, "the working directory is not empty");
                        seen += 1;
                    }
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        (running.join().unwrap(), seen)
    });
    assert!(seen > 0, "the command was never seen running");
    let (run, used) = run;
    assert_eq!(run.code, 0, "{}", run.all());
    assert_eq!(used["exit_code"], 0);
    assert!(run.stdout.contains("done"));

    let status = invoke(&env, &["status"]);
    let list = invoke(&env, &["list"]);
    let mut artifacts = vec![
        run.all(),
        used.to_string(),
        status.all(),
        list.all(),
        approval(&env, &id).to_string(),
        env.daemon_stderr(),
    ];
    let source = state(&env).join("values.env");
    assert!(fs::read_to_string(&source).unwrap().contains(value));
    let mut paths = Vec::new();
    files(
        &fs::canonicalize(env.dir.path()).unwrap(),
        &source,
        &mut paths,
    );
    assert!(paths.iter().any(|path| path.ends_with("uses.json")));
    assert!(paths.iter().any(|path| path.ends_with("audit.jsonl")));
    for path in paths {
        let bytes = fs::read(&path).unwrap_or_default();
        assert!(
            !contains(&bytes, value),
            "{} holds the value",
            path.display()
        );
        artifacts.push(String::from_utf8_lossy(&bytes).into_owned());
    }
    for text in artifacts {
        assert!(!text.contains(value));
    }
    assert!(!run_dir.exists());
}

#[test]
fn output_echoing_the_value_is_redacted() {
    let value = "echo-value-marker-third";
    let script = r#"v=$(cat); echo "seen $v and $v"; echo "error $v" >&2; echo plain"#;
    let Some(env) = setup(value, &sh(script), 120) else {
        return;
    };
    let id = approved(&env);
    let (run, used) = run_shown(&env, &id);
    assert_eq!(run.code, 0, "{}", run.all());
    assert!(
        run.stdout.contains("seen <redacted> and <redacted>\n"),
        "{}",
        run.all()
    );
    assert!(run.stdout.contains("plain\n"));
    assert!(run.stderr.contains("error <redacted>\n"), "{}", run.all());
    assert!(!run.all().contains(value));
    assert!(!run.all().contains("marker-third"));
    assert_eq!(used["truncated"], false);
}

#[test]
fn multi_line_value_is_redacted_per_line() {
    let script = concat!(
        r#"v=$(cat); printf '%s\n' "$v"; printf '%s\n' "$v" | sort -r; "#,
        r#"echo "joined $(printf '%s' "$v" | tr '\n' ' ') end""#,
    );
    let Some(env) = setup(
        r#""first-line-marker\nsecond-line-marker""#,
        &sh(script),
        120,
    ) else {
        return;
    };
    let id = approved(&env);
    let (run, used) = run_shown(&env, &id);
    assert_eq!(run.code, 0, "{}", run.all());
    assert_eq!(used["exit_code"], 0);
    assert!(!run.all().contains("line-marker"), "{}", run.all());
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(
        lines[..5],
        [
            "<redacted>",
            "<redacted>",
            "<redacted>",
            "<redacted>",
            "joined <redacted> <redacted> end"
        ],
        "{}",
        run.all()
    );
}

#[test]
fn exec_path_must_match_policy_and_be_absolute() {
    let Some(env) = setup("path-value-marker", &sh("true"), 120) else {
        return;
    };
    let state_dir = state(&env);
    let check = |argv: &[String]| {
        write_policy(&env, &policy(&env, argv, 120));
        invoke(&env, &["policy", "check"])
    };
    let tool = |path: &str| vec![path.to_owned(), "../ran-marker".into()];

    // Refused by the policy loader.
    let open_dir = env.dir.path().join("open");
    DirBuilder::new().mode(0o777).create(&open_dir).unwrap();
    fs::set_permissions(&open_dir, Permissions::from_mode(0o777)).unwrap();
    fs::copy(program("touch"), open_dir.join("touch")).unwrap();
    for program in [
        "bin/touch".to_owned(),
        "./touch".into(),
        format!("{}/tool", state_dir.display()),
        format!("{}/tool", env.adapter_state_dir(NAME).display()),
        "/opt/fixture/.password-store/tool".into(),
        open_dir.join("touch").to_str().unwrap().into(),
    ] {
        refused(check(&tool(&program)), "invalid_policy");
    }

    // Allowed by the loader but refused at use, before anything is claimed: a link and a
    // missing program.
    assert_ne!(fs::canonicalize("/bin/sh").unwrap(), Path::new("/bin/sh"));
    for program in ["/bin/sh", "/usr/bin/oxidepm-fixture-missing-program"] {
        let argv = vec![
            program.to_owned(),
            "-c".into(),
            "echo ran > ../ran-marker".into(),
        ];
        assert_eq!(result(check(&argv))["valid"], true);
        let id = approved(&env);
        refused(invoke(&env, &["use", &id]), "exec_refused");
        assert_eq!(approval(&env, &id)["state"], "approved");
        assert_eq!(used_in_batch(&env, &id), 0);
        assert!(!state_dir.join("ran-marker").exists());
    }

    // The resolved path itself runs.
    let argv = tool(&program("touch"));
    assert_eq!(result(check(&argv))["valid"], true);
    let id = approved(&env);
    assert_eq!(result(invoke(&env, &["use", &id]))["exit_code"], 0);
    assert!(state_dir.join("ran-marker").exists());
}

#[test]
fn shell_metacharacters_in_policy_argv_are_inert() {
    let words = [
        "$(touch ../injected)",
        "`touch ../injected`",
        ";",
        "touch",
        "../injected",
        "&&",
        "|",
        ">",
        "../injected",
        "$HOME",
        "${PATH}",
    ];
    let mut argv = vec![program("echo")];
    argv.extend(words.iter().map(|word| (*word).to_owned()));
    let Some(env) = setup("meta-value-marker", &argv, 120) else {
        return;
    };
    let id = approved(&env);
    let (run, used) = run_shown(&env, &id);
    assert_eq!(run.code, 0, "{}", run.all());
    assert_eq!(used["exit_code"], 0);
    assert_eq!(run.stdout.lines().next(), Some(words.join(" ").as_str()));
    assert!(!state(&env).join("injected").exists());
}

#[test]
fn time_limit_ends_the_command_group_and_its_background_processes() {
    // The command ignores the polite signal, so the group is ended after the grace period.
    let stubborn = r#"trap '' TERM; sleep 120 & echo "background $!"; cat > /dev/null; while :; do sleep 1; done"#;
    let Some(env) = setup("limit-value-marker", &sh(stubborn), 8) else {
        return;
    };
    let background = |run: &Run| -> u32 {
        run.stdout
            .lines()
            .find_map(|line| line.strip_prefix("background "))
            .unwrap_or_else(|| panic!("{}", run.all()))
            .parse()
            .unwrap()
    };
    let id = approved(&env);
    let started = Instant::now();
    let (run, used) = run_shown(&env, &id);
    let elapsed = started.elapsed();
    assert_ne!(run.code, 0, "{}", run.all());
    assert_eq!(used["timed_out"], true);
    assert_eq!(used["exit_code"], Value::Null);
    assert_eq!(used["signal"], 9);
    let duration = used["duration_ms"].as_u64().unwrap();
    assert!((10_000..17_000).contains(&duration), "{duration}");
    assert!(elapsed >= Duration::from_secs(10));
    let pid = background(&run);
    assert!(
        !alive(pid),
        "the background process outlived the time limit"
    );
    assert!(notes(&env).contains(&format!(
        "ran Run (approval {id}): stopped at the time limit"
    )));

    // A command that ends on its own still takes what it started in its group with it.
    write_policy(
        &env,
        &policy(
            &env,
            &sh(r#"sleep 120 & echo "background $!"; cat > /dev/null"#),
            30,
        ),
    );
    let id = approved(&env);
    let (run, used) = run_shown(&env, &id);
    assert_eq!(run.code, 0, "{}", run.all());
    assert_eq!(used["timed_out"], false);
    assert!(used["duration_ms"].as_u64().unwrap() < 5_000);
    assert!(!alive(background(&run)));
    let run_dir = state(&env).join("run");
    assert!(processes()
        .iter()
        .all(|process| process.cwd.as_deref() != Some(&run_dir)));
}

#[test]
fn consume_happens_before_spawn_and_failed_command_still_uses_the_approval() {
    // The command sees the adapter's records as they are when it starts, then fails.
    let script = "cat > /dev/null; cat ../uses.json; echo; exit 3";
    let Some(env) = setup("consume-value-marker", &sh(script), 120) else {
        return;
    };
    let id = approved(&env);
    let (run, used) = run_shown(&env, &id);
    assert_ne!(run.code, 0, "{}", run.all());
    assert_eq!(used["state"], "consumed");
    assert_eq!(used["exit_code"], 3);
    let seen: Value = serde_json::from_str(run.stdout.lines().next().unwrap()).unwrap();
    assert_eq!(seen["batches"], json!([]));
    assert!(seen["audit"].as_array().unwrap().contains(&json!(format!(
        "used Run by run (approval {id}, use 1 of 1)"
    ))));
    assert_eq!(approval(&env, &id)["state"], "consumed");
    refused(invoke(&env, &["use", &id]), "unknown_grant");
    let notes = notes(&env);
    assert!(notes.contains(&format!("ran Run (approval {id}): exit code 3")));
    assert_eq!(
        notes
            .iter()
            .filter(|note| note.starts_with("ran Run"))
            .count(),
        1
    );
}

#[test]
fn use_without_a_decided_approval_does_nothing() {
    let Some(env) = setup(
        "undecided-value-marker",
        &sh("echo ran > ../ran-marker"),
        120,
    ) else {
        return;
    };
    let pending = request(&env);
    refused(invoke(&env, &["use", &pending]), "not_approved");
    assert_eq!(approval(&env, &pending)["state"], "pending");
    let denied = request(&env);
    decide(&env, &denied, "deny");
    refused(invoke(&env, &["use", &denied]), "not_approved");
    assert_eq!(approval(&env, &denied)["state"], "denied");
    assert!(!state(&env).join("ran-marker").exists());
    assert!(!state(&env).join("run").exists());
    assert!(notes(&env).iter().all(|note| !note.starts_with("ran ")));
}

#[test]
fn backend_error_leaves_the_approval_unused() {
    let Some(env) = setup("backend-value-marker", &sh("cat > ../received"), 120) else {
        return;
    };
    let id = approved(&env);
    let source = state(&env).join("values.env");
    fs::remove_file(&source).unwrap();
    refused(invoke(&env, &["use", &id]), "file_missing");
    write_private(&env, "values.env", b"OTHER=backend-other-value\n");
    refused(invoke(&env, &["use", &id]), "missing_key");
    assert_eq!(approval(&env, &id)["state"], "approved");
    assert_eq!(used_in_batch(&env, &id), 0);
    assert!(!state(&env).join("received").exists());

    write_private(&env, "values.env", b"TOKEN=backend-value-marker\n");
    let used = result(invoke(&env, &["use", &id]));
    assert_eq!(used["exit_code"], 0);
    assert_eq!(used["use"], 1);
    assert_eq!(
        fs::read(state(&env).join("received")).unwrap(),
        b"backend-value-marker"
    );
}
