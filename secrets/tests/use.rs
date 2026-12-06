//! Approved runs: the value reaches only the stdin of the exact policy command, and the command
//! runs confined to its own program, the system libraries and a private working directory.
//!
//! The commands are standard system programs. A program built for the tests would sit in the
//! build directory, which the confined adapter can neither read nor start. A confined command may
//! start only copies of its own program, so the shell scripts below use built-in commands only.

mod support;

use std::fs::{self, DirBuilder, Permissions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use oxidepm_runtime_testkit::{Env, Run};
use serde_json::{json, Value};
use support::{
    approval, approve, decide, invoke, program, refused, result, uses, write_policy, write_private,
    NAME,
};

const PURPOSE: &str = "Run fixture command";

/// Read all of stdin and print it as hexadecimal on one line.
const PRINT_STDIN_HEX: &str = r#"IFS= read -r -d '' v; for ((i = 0; i < ${#v}; i++)); do printf '%02x' "'${v:i:1}"; done; echo"#;

/// `pause N` waits N seconds without starting another program: it reads from a pipe that a
/// copy of the shell holds open and never writes to.
const PAUSE: &str = r#"coproc HOLD { read -r; }; pause() { read -t "$1" -u "$HOLD"; }"#;

fn hex(text: &str) -> String {
    text.bytes().map(|byte| format!("{byte:02x}")).collect()
}

fn policy(env: &Env, argv: &[String], ttl: u32) -> String {
    let state = env.adapter_state_dir(NAME);
    format!(
        "[secret.Run]\nbackend = \"envfile\"\nkey = \"{}/values.env#TOKEN\"\npurpose = \"{PURPOSE}\"\napps = [\"unused-app\"]\nexec = {}\nttl_secs = {ttl}\n",
        state.display(),
        serde_json::to_string(argv).unwrap(),
    )
}

fn bash(script: &str) -> Vec<String> {
    vec![program("bash"), "-c".into(), script.into()]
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

/// The directory that holds each run's private working directory.
fn runs(env: &Env) -> PathBuf {
    state(env).join("run")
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

/// Run `use` in the background and call `check` each time a process whose command line holds
/// `marker` is seen. Returns the run and how often the command was seen.
fn while_running(
    env: &Env,
    id: &str,
    marker: &str,
    mut check: impl FnMut(&Process),
) -> ((Run, Value), usize) {
    thread::scope(|scope| {
        let running = scope.spawn(|| run_shown(env, id));
        let mut seen = 0;
        while !running.is_finished() {
            for process in processes() {
                if contains(&process.cmdline, marker) {
                    check(&process);
                    seen += 1;
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        (running.join().unwrap(), seen)
    })
}

#[test]
fn command_receives_the_value_on_stdin() {
    let value = "stdin-value-marker-first";
    let Some(env) = setup(value, &bash(&format!("pwd; {PRINT_STDIN_HEX}")), 120) else {
        return;
    };
    let id = approved(&env);
    let (run, used) = run_shown(&env, &id);
    assert_eq!(run.code, 0, "{}", run.all());
    // The script prints what it read only after the end of its input.
    let lines: Vec<&str> = run.stdout.lines().collect();
    let cwd = Path::new(lines[0]);
    assert_eq!(cwd.parent(), Some(runs(&env).as_path()), "{}", run.all());
    let name = cwd.file_name().unwrap().to_str().unwrap();
    assert!(
        name.len() == 32 && name.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "{name}"
    );
    assert_eq!(lines[1], hex(value), "{}", run.all());
    assert_eq!(used["state"], "consumed");
    assert_eq!(used["exit_code"], 0);
    assert_eq!(used["timed_out"], false);
    assert_eq!(used["truncated"], false);
    assert_eq!(
        used["output_bytes"],
        (lines[0].len() + lines[1].len() + 2) as u64
    );
    assert_eq!(approval(&env, &id)["state"], "consumed");
    assert!(!runs(&env).exists());
    assert!(!run.all().contains(value));
}

#[test]
fn value_is_absent_from_argv_environ_cwd_files_logs_audit_status_and_result() {
    let value = "absent-value-marker-second";
    let argv = [
        program("bash"),
        "-c".into(),
        format!("{PAUSE}; IFS= read -r -d '' v; pause 2; echo done"),
        "absent-argv-marker".into(),
    ];
    let Some(env) = setup(value, &argv, 120) else {
        return;
    };
    let id = approved(&env);
    let runs = runs(&env);
    let mut empty = 0;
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
                    seen += 1;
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
                    let cwd = process.cwd.as_deref().expect("readable working directory");
                    assert_eq!(cwd.parent(), Some(runs.as_path()));
                    // The directory is removed as soon as the command ends.
                    if let Ok(entries) = fs::read_dir(cwd) {
                        assert_eq!(entries.count(), 0, "the working directory is not empty");
                        empty += 1;
                    }
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        (running.join().unwrap(), seen)
    });
    assert!(seen > 0 && empty > 0, "the command was never seen running");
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
    assert!(!runs.exists());
}

#[test]
fn output_echoing_the_value_is_redacted() {
    let value = "echo-value-marker-third";
    let script = r#"IFS= read -r -d '' v; echo "seen $v and $v"; echo "error $v" >&2; echo plain"#;
    let Some(env) = setup(value, &bash(script), 120) else {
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
        r#"IFS= read -r first; IFS= read -r second; "#,
        r#"printf '%s\n' "$first" "$second" "$second" "$first"; echo "joined $first $second end""#,
    );
    let Some(env) = setup(
        r#""first-line-marker\nsecond-line-marker""#,
        &bash(script),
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
    let Some(env) = setup("path-value-marker", &bash("true"), 120) else {
        return;
    };
    let state_dir = state(&env);
    let check = |argv: &[String]| {
        write_policy(&env, &policy(&env, argv, 120));
        invoke(&env, &["policy", "check"])
    };
    let tool = |path: &str| vec![path.to_owned(), "ran-marker".into()];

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
            "echo ran > ../../ran-marker".into(),
        ];
        assert_eq!(result(check(&argv))["valid"], true);
        let id = approved(&env);
        refused(invoke(&env, &["use", &id]), "exec_refused");
        assert_eq!(approval(&env, &id)["state"], "approved");
        assert_eq!(used_in_batch(&env, &id), 0);
        assert!(!state_dir.join("ran-marker").exists());
        assert!(!runs(&env).exists());
    }

    // A script is refused too: only its own file and an ELF loader could be executed, not the
    // interpreter it names.
    let script = fs::read_dir("/usr/bin")
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            fs::canonicalize(path).is_ok_and(|real| real == *path)
                && fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.mode() & 0o111 != 0)
                && fs::read(path).is_ok_and(|bytes| bytes.starts_with(b"#!/"))
        })
        .expect("a script in /usr/bin");
    let argv = vec![script.to_str().unwrap().to_owned(), "--version".into()];
    assert_eq!(result(check(&argv))["valid"], true);
    let id = approved(&env);
    refused(invoke(&env, &["use", &id]), "exec_refused");
    assert_eq!(approval(&env, &id)["state"], "approved");
    assert_eq!(used_in_batch(&env, &id), 0);

    // The resolved path itself runs, and may write in its working directory.
    let argv = tool(&program("touch"));
    assert_eq!(result(check(&argv))["valid"], true);
    let id = approved(&env);
    assert_eq!(result(invoke(&env, &["use", &id]))["exit_code"], 0);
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
    // A background copy of the shell that waits on its own, independent of the main one.
    let background =
        r#"( coproc WAIT { read -r; }; read -t 120 -u "$WAIT" ) & echo "background $!""#;
    // The command ignores the polite signal, so the group is ended after the grace period.
    let stubborn =
        format!(r#"trap '' TERM; {background}; {PAUSE}; IFS= read -r -d '' v; pause 120"#);
    let Some(env) = setup("limit-value-marker", &bash(&stubborn), 8) else {
        return;
    };
    let background_pid = |run: &Run| -> u32 {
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
    let pid = background_pid(&run);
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
            &bash(&format!("{background}; IFS= read -r -d '' v; true")),
            30,
        ),
    );
    let id = approved(&env);
    let (run, used) = run_shown(&env, &id);
    assert_eq!(run.code, 0, "{}", run.all());
    assert_eq!(used["timed_out"], false);
    assert!(used["duration_ms"].as_u64().unwrap() < 5_000);
    assert!(!alive(background_pid(&run)));
    let runs = runs(&env);
    assert!(processes().iter().all(|process| !process
        .cwd
        .as_deref()
        .is_some_and(|cwd| cwd.starts_with(&runs))));
}

#[test]
fn consume_happens_before_spawn_and_failed_command_still_uses_the_approval() {
    let script = format!("{PAUSE}; IFS= read -r -d '' v; pause 2; exit 3");
    let argv = [
        program("bash"),
        "-c".into(),
        script,
        "consume-argv-marker".into(),
    ];
    let Some(env) = setup("consume-value-marker", &argv, 120) else {
        return;
    };
    let id = approved(&env);
    // While the command runs, the approval is already spent and the use counted.
    let mut spent = 0;
    let ((run, used), seen) = while_running(&env, &id, "consume-argv-marker", |_| {
        let records = uses(&env);
        assert_eq!(records["batches"], json!([]));
        assert!(records["audit"]
            .as_array()
            .unwrap()
            .contains(&json!(format!(
                "used Run by run (approval {id}, use 1 of 1)"
            ))));
        if approval(&env, &id)["state"] == "consumed" {
            spent += 1;
        }
    });
    assert!(seen > 0, "the command was never seen running");
    assert_eq!(spent, seen);
    assert_ne!(run.code, 0, "{}", run.all());
    assert_eq!(used["state"], "consumed");
    assert_eq!(used["exit_code"], 3);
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
        &bash("echo ran > ../../ran-marker"),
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
    assert!(!runs(&env).exists());
    assert!(notes(&env).iter().all(|note| !note.starts_with("ran ")));
}

#[test]
fn backend_error_leaves_the_approval_unused() {
    let Some(env) = setup("backend-value-marker", &bash(PRINT_STDIN_HEX), 120) else {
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
    assert!(notes(&env).iter().all(|note| !note.starts_with("ran ")));
    assert!(!runs(&env).exists());

    write_private(&env, "values.env", b"TOKEN=backend-value-marker\n");
    let (run, used) = run_shown(&env, &id);
    assert_eq!(run.code, 0, "{}", run.all());
    assert_eq!(used["exit_code"], 0);
    assert_eq!(used["use"], 1);
    assert_eq!(
        run.stdout.lines().next(),
        Some(hex("backend-value-marker").as_str())
    );
}

#[test]
fn command_cannot_reach_other_secrets_the_policy_or_the_adapter_records() {
    let value = "isolated-value-marker";
    let other = "other-secret-marker";
    // Try to read each path, then to open each path for writing without changing it, then list
    // the state directory and the working directory, and report every descriptor beyond the
    // standard three.
    let script = concat!(
        r#"IFS= read -r -d '' v; for ((i = 0; i < ${#v}; i++)); do printf '%02x' "'${v:i:1}"; done; echo; "#,
        r#"for f in "$1" "$2" "$3" "$4" "$5"; do "#,
        r#"if { x=$(< "$f"); } 2>/dev/null; then echo "read $f"; else echo "no-read $f"; fi; done; "#,
        r#"for f in "$3" "$4" "$5" "$6" "$7" own-file; do "#,
        r#"if { : >> "$f"; } 2>/dev/null; then echo "write $f"; else echo "no-write $f"; fi; done; "#,
        r#"for d in "$8/" ./; do "#,
        r#"if compgen -f -- "$d" > /dev/null; then echo "list $d"; else echo "no-list $d"; fi; done; "#,
        r#"for fd in {3..253}; do if ( exec 2>/dev/null; exec 254>&"$fd" ); then echo "open fd $fd"; fi; done"#,
    );
    let Some(env) = support::service() else {
        return;
    };
    let state = state(&env);
    let database = fs::canonicalize(oxidepm_core::Paths::new(&env.home).db()).unwrap();
    let path = |name: &str| state.join(name).to_str().unwrap().to_owned();
    let mut argv = bash(script);
    argv.push("probe".into());
    argv.extend([
        path("values.env"),
        path("other.env"),
        path("policy.toml"),
        path("uses.json"),
        database.to_str().unwrap().into(),
        path("created-by-command"),
        path("run/created-by-command"),
        state.to_str().unwrap().into(),
    ]);
    write_private(&env, "values.env", format!("TOKEN={value}\n").as_bytes());
    write_private(&env, "other.env", format!("TOKEN={other}\n").as_bytes());
    write_policy(
        &env,
        &format!(
            "{}\n[secret.Other]\nbackend = \"envfile\"\nkey = \"{}#TOKEN\"\npurpose = \"Other\"\napps = [\"unused-app\"]\n",
            policy(&env, &argv, 120),
            path("other.env"),
        ),
    );
    // Make sure the records exist before the command starts.
    let _ = request(&env);
    let records = fs::read(state.join("uses.json")).unwrap();
    let id = approved(&env);
    let before = fs::read(state.join("uses.json")).unwrap();
    assert_ne!(records, before);
    let database_before = fs::metadata(&database).unwrap();

    let (run, used) = run_shown(&env, &id);
    assert_eq!(run.code, 0, "{}", run.all());
    assert_eq!(used["exit_code"], 0);
    let lines: Vec<&str> = run.stdout.lines().collect();
    // The command still receives exactly its own value.
    assert_eq!(lines[0], hex(value), "{}", run.all());
    let mut expected: Vec<String> = Vec::new();
    for index in 1..=5 {
        expected.push(format!("no-read {}", argv[3 + index]));
    }
    for index in 3..=7 {
        expected.push(format!("no-write {}", argv[3 + index]));
    }
    expected.push("write own-file".into());
    expected.push(format!("no-list {}/", state.display()));
    expected.push("list ./".into());
    assert_eq!(lines[1..1 + expected.len()], expected, "{}", run.all());
    // No descriptor of the adapter reaches the command.
    assert!(!run.stdout.contains("open fd"), "{}", run.all());
    assert!(!run.all().contains(other));
    assert!(!state.join("created-by-command").exists());
    assert_eq!(
        fs::metadata(&database).unwrap().modified().unwrap(),
        database_before.modified().unwrap()
    );
    // The adapter itself still records the run afterwards.
    assert!(notes(&env).contains(&format!("ran Run (approval {id}): exit code 0")));
}

#[test]
fn command_cannot_open_any_socket() {
    let python = Path::new("/usr/bin/python3");
    if !python.exists() {
        eprintln!("skipped: this system has no /usr/bin/python3");
        return;
    }
    // A policy argument is one line without brackets, so the helper is defined through `exec`.
    let script = concat!(
        r#"exec("import socket, sys\ndef attempt(name, make):\n try:\n  make()\n  print(name, 'opened')\n except OSError:\n  print(name, 'refused')\n"); "#,
        r#"attempt('inet', lambda: socket.socket(socket.AF_INET, socket.SOCK_STREAM)); "#,
        r#"attempt('inet6', lambda: socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)); "#,
        r#"attempt('unix', lambda: socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)); "#,
        r#"attempt('pair', lambda: socket.socketpair()); "#,
        r#"attempt('netlink', lambda: socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, 0)); "#,
        r#"attempt('daemon', lambda: socket.socket(socket.AF_UNIX).connect(sys.argv.pop())); "#,
        r#"print('received', sys.stdin.buffer.read().hex())"#,
    );
    let value = "socket-value-marker";
    let Some(env) = support::service() else {
        return;
    };
    let socket = env.home.join("daemon.sock");
    let argv = vec![
        fs::canonicalize(python)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned(),
        "-I".into(),
        "-c".into(),
        script.into(),
        socket.to_str().unwrap().into(),
    ];
    write_private(&env, "values.env", format!("TOKEN={value}\n").as_bytes());
    write_policy(&env, &policy(&env, &argv, 120));
    let id = approved(&env);
    let (run, used) = run_shown(&env, &id);
    assert_eq!(run.code, 0, "{}", run.all());
    assert_eq!(used["exit_code"], 0);
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(
        lines[..7],
        [
            "inet refused",
            "inet6 refused",
            "unix refused",
            "pair refused",
            "netlink refused",
            "daemon refused",
            format!("received {}", hex(value)).as_str(),
        ],
        "{}",
        run.all()
    );
}

#[test]
fn confining_a_command_leaves_the_adapter_unrestricted() {
    let value = "repeat-value-marker";
    let Some(env) = setup(value, &bash(PRINT_STDIN_HEX), 120) else {
        return;
    };
    // Each run is followed by records the adapter writes in its state directory: the next
    // request, the approval's use and the note of the run.
    let mut ids = Vec::new();
    for _ in 0..3 {
        let id = approved(&env);
        let (run, used) = run_shown(&env, &id);
        assert_eq!(run.code, 0, "{}", run.all());
        assert_eq!(used["exit_code"], 0);
        assert_eq!(run.stdout.lines().next(), Some(hex(value).as_str()));
        ids.push(id);
    }
    let notes = notes(&env);
    for id in &ids {
        assert!(notes.contains(&format!("ran Run (approval {id}): exit code 0")));
    }
    assert_eq!(result(invoke(&env, &["policy", "check"]))["valid"], true);
    assert_eq!(invoke(&env, &["status"]).code, 0);
    assert!(!runs(&env).exists());
}
