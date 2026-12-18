//! Run one Unreal program: find it in the engine, give it the standard flags, keep it in its own
//! process group, stop it at the time limit, and describe how it ended.
//!
//! The program gets a small environment of its own (no variable of the adapter or the daemon),
//! a home and a temporary directory under the work directory, and no input. Everything it prints
//! goes to a log in the work directory.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use oxidepm_adapter_unreal::parse::Parser;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::flags::{flags_for, Kind, Values};
use crate::result::{RunResult, Scan};

/// The most of a log that is kept on disk. The program is still read to its end.
const LOG_CAP_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum bytes buffered per line for scanning and log parsing.
const LINE_CAP_BYTES: usize = 64 * 1024;
static NEXT_LOG: AtomicU64 = AtomicU64::new(0);

/// What to run.
#[derive(Debug, Clone)]
pub struct Request {
    pub kind: Kind,
    /// The project directory the verb was invoked in.
    pub cwd: PathBuf,
    /// The adapter state directory shared by command invocations.
    pub state: PathBuf,
    pub engine: Option<PathBuf>,
    pub exe: Option<PathBuf>,
    pub project: Option<PathBuf>,
    pub work: PathBuf,
    pub timeout: Duration,
    pub target: Option<String>,
    pub platform: String,
    pub config: String,
    pub commandlet: Option<String>,
    pub engine_version: Option<String>,
    pub extra: Vec<String>,
    pub dry_run: bool,
    pub project_run: Option<ProjectRun>,
}

/// Additional settings for runs planned from a project-owned spec.
#[derive(Debug, Clone)]
pub struct ProjectRun {
    pub dir: PathBuf,
    pub env: BTreeMap<String, String>,
    pub deadline: Option<Instant>,
}

impl Request {
    pub fn project_run(kind: Kind, cwd: &Path, state: &Path, work: PathBuf) -> Self {
        Self {
            kind,
            cwd: cwd.into(),
            state: state.into(),
            engine: None,
            exe: None,
            project: None,
            work,
            timeout: Duration::ZERO,
            target: None,
            platform: "Linux".into(),
            config: "Development".into(),
            commandlet: None,
            engine_version: None,
            extra: Vec::new(),
            dry_run: true,
            project_run: Some(ProjectRun {
                dir: cwd.into(),
                env: BTreeMap::new(),
                deadline: None,
            }),
        }
    }
}

/// A request that cannot be run, and why.
#[derive(Debug, PartialEq, Eq)]
pub struct Refused(pub String);

fn refuse<T>(why: impl Into<String>) -> Result<T, Refused> {
    Err(Refused(why.into()))
}

/// The path of `path` (relative to `cwd`, or absolute) when it stays inside `cwd`.
pub(crate) fn inside(cwd: &Path, path: &Path, what: &str) -> Result<PathBuf, Refused> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    if joined.components().any(|c| c == Component::ParentDir) {
        return refuse(format!("{what} {} must not contain '..'", path.display()));
    }
    if !joined.starts_with(cwd) {
        return refuse(format!(
            "{what} {} is outside the project directory {}",
            path.display(),
            cwd.display()
        ));
    }
    Ok(joined)
}

pub(crate) fn check_executable(path: &Path, what: &str) -> Result<(), Refused> {
    match fs::metadata(path) {
        Ok(m) if m.is_file() && m.permissions().mode() & 0o111 != 0 => Ok(()),
        Ok(_) => refuse(format!(
            "{what} {} is not an executable file",
            path.display()
        )),
        Err(e) => refuse(format!("{what} {}: {e}", path.display())),
    }
}

pub(crate) fn canonical_inside(cwd: &Path, path: &Path, what: &str) -> Result<PathBuf, Refused> {
    let path = inside(cwd, path, what)?;
    let real = path
        .canonicalize()
        .map_err(|e| Refused(format!("{what} {}: {e}", path.display())))?;
    if !real.starts_with(cwd) {
        return refuse(format!(
            "{what} {} leads outside {}",
            path.display(),
            cwd.display()
        ));
    }
    Ok(real)
}

/// The version in the engine's own `Build.version`, as `major.minor.patch`.
pub fn read_engine_version(engine: &Path) -> Option<String> {
    let text = fs::read_to_string(engine.join("Engine/Build/Build.version")).ok()?;
    let doc: Value = serde_json::from_str(&text).ok()?;
    let part = |key: &str| doc.get(key).and_then(Value::as_u64).filter(|n| *n < 1000);
    Some(format!(
        "{}.{}.{}",
        part("MajorVersion")?,
        part("MinorVersion")?,
        part("PatchVersion")?
    ))
}

/// The program of a kind inside an engine directory.
pub fn engine_program(engine: &Path, kind: Kind) -> Option<PathBuf> {
    match kind {
        Kind::Ubt => Some(engine.join("Engine/Build/BatchFiles/Linux/Build.sh")),
        Kind::Uat => Some(engine.join("Engine/Build/BatchFiles/RunUAT.sh")),
        Kind::EditorCmd => Some(engine.join("Engine/Binaries/Linux/UnrealEditor-Cmd")),
        Kind::Game => None,
    }
}

/// Everything decided before the program starts.
#[derive(Debug)]
struct Prepared {
    program: PathBuf,
    dir: PathBuf,
    args: Vec<String>,
    engine_version: Option<String>,
    warnings: Vec<String>,
    log: PathBuf,
}

fn prepare(req: &Request, stamp: &str) -> Result<Prepared, Refused> {
    let cwd = req
        .cwd
        .canonicalize()
        .map_err(|e| Refused(format!("project directory: {e}")))?;
    let strict = req.project_run.is_some();
    let dir = if let Some(project_run) = &req.project_run {
        let path = canonical_inside(&cwd, &project_run.dir, "run directory")?;
        if !path.is_dir() {
            return refuse("the run directory must be a directory");
        }
        path
    } else {
        req.cwd.clone()
    };
    let work = inside(&cwd, &req.work, "work directory")?;
    let logs = work.join("logs");
    let home = work.join("home");
    let tmp = work.join("tmp");
    // A symbolic link on the way could lead outside the project: look before creating anything.
    let existing = work
        .ancestors()
        .find(|a| a.exists())
        .and_then(|a| a.canonicalize().ok());
    if !existing.is_some_and(|a| a.starts_with(&cwd)) {
        return refuse("the work directory leads outside the project directory");
    }
    for path in [&logs, &home, &tmp] {
        if path.symlink_metadata().is_ok() {
            canonical_inside(&cwd, path, "work directory")?;
        }
    }
    if !req.dry_run {
        fs::create_dir_all(&logs).map_err(|e| Refused(format!("work directory: {e}")))?;
        fs::create_dir_all(&home).map_err(|e| Refused(format!("work directory: {e}")))?;
        fs::create_dir_all(&tmp).map_err(|e| Refused(format!("work directory: {e}")))?;
        let real = work
            .canonicalize()
            .map_err(|e| Refused(format!("work directory: {e}")))?;
        if !real.starts_with(&cwd) {
            return refuse("the work directory leads outside the project directory");
        }
        for path in [&logs, &home, &tmp] {
            canonical_inside(&cwd, path, "work directory")?;
        }
    }
    let log = logs.join(format!("{}-{stamp}.log", req.kind.name()));
    let engine_log = logs.join(format!("{}-{stamp}-engine.log", req.kind.name()));

    let (program, engine_version) = match req.kind {
        Kind::Game => {
            let Some(exe) = &req.exe else {
                return refuse("game needs --exe, the packaged game's executable");
            };
            let exe = canonical_inside(&cwd, exe, "the packaged game")?;
            check_executable(&exe, "the packaged game")?;
            (exe, req.engine_version.clone())
        }
        kind => {
            let Some(engine) = &req.engine else {
                return refuse(format!(
                    "{} needs --engine, the engine directory",
                    kind.name()
                ));
            };
            if !engine.is_absolute() {
                return refuse("--engine must be an absolute path");
            }
            let engine = if strict {
                engine
                    .canonicalize()
                    .map_err(|e| Refused(format!("engine directory: {e}")))?
            } else {
                engine.clone()
            };
            let program = engine_program(&engine, kind).expect("engine kinds have a program");
            let program = if strict {
                canonical_inside(&engine, &program, "engine program")?
            } else {
                program
            };
            check_executable(&program, "the engine program")?;
            let version = read_engine_version(&engine).or_else(|| req.engine_version.clone());
            (program, version)
        }
    };

    let project = match (&req.project, req.kind) {
        (Some(p), _) => {
            let p = canonical_inside(&cwd, p, "project")?;
            if p.extension().and_then(|e| e.to_str()) != Some("uproject") {
                return refuse(format!("{} is not a .uproject file", p.display()));
            }
            if !p.is_file() {
                return refuse(format!("project {} does not exist", p.display()));
            }
            Some(p)
        }
        (None, Kind::Game) => None,
        (None, _) => return refuse("a .uproject file is needed (--project)"),
    };

    let values = Values {
        project: project
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        log: engine_log.display().to_string(),
        work: work.display().to_string(),
        platform: req.platform.clone(),
        config: req.config.clone(),
    };
    let mut flags = flags_for(req.kind, engine_version.as_deref(), &values);
    if req.kind == Kind::Game && engine_version.is_none() {
        flags.warning = None;
    }
    let mut args = Vec::new();
    if req.kind == Kind::Ubt {
        let target = match (&req.target, &project) {
            (Some(t), _) => t.clone(),
            (None, Some(p)) => p
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string(),
            _ => String::new(),
        };
        args.extend([target, req.platform.clone(), req.config.clone()]);
    }
    args.extend(flags.args);
    if req.kind == Kind::EditorCmd {
        let Some(commandlet) = &req.commandlet else {
            return refuse("editor-cmd needs --commandlet NAME");
        };
        args.push(format!("-run={commandlet}"));
    }
    args.extend(req.extra.iter().cloned());
    Ok(Prepared {
        program,
        dir,
        args,
        engine_version,
        warnings: flags.warning.into_iter().collect(),
        log,
    })
}

fn kill_group(pid: u32) {
    // SAFETY: a plain signal to the process group the child leads (it was started with its own).
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

/// Run `req`. `Err` means nothing was started.
pub fn run(req: &Request, stop: &AtomicBool) -> Result<RunResult, Refused> {
    let stamp = {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = NEXT_LOG.fetch_add(1, Ordering::Relaxed);
        format!("{nanos}-{}-{seq}", std::process::id())
    };
    let prepared = prepare(req, &stamp)?;
    let mut argv = vec![prepared.program.display().to_string()];
    argv.extend(prepared.args.iter().cloned());
    let mut base = RunResult {
        ok: true,
        exit_code: None,
        signal: None,
        wall_s: 0.0,
        elapsed: Duration::ZERO,
        log: prepared.log.display().to_string(),
        log_complete: false,
        log_sha256: None,
        key_lines: Vec::new(),
        parsed: Default::default(),
        engine_version: prepared.engine_version.clone(),
        kind: req.kind.name().to_string(),
        timed_out: false,
        stopped: false,
        dry_run: req.dry_run,
        argv,
        warnings: prepared.warnings.clone(),
    };
    if req.dry_run {
        return Ok(base);
    }

    let call_deadline = req
        .project_run
        .as_ref()
        .and_then(|options| options.deadline);
    if call_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        base.ok = false;
        base.timed_out = true;
        return Ok(base);
    }

    let work = prepared
        .log
        .parent()
        .and_then(Path::parent)
        .expect("log is in work/logs");
    let (reader, writer) = std::io::pipe().map_err(|e| Refused(format!("pipe: {e}")))?;
    let writer2 = writer
        .try_clone()
        .map_err(|e| Refused(format!("pipe: {e}")))?;
    let mut command = Command::new(&prepared.program);
    command
        .args(&prepared.args)
        .current_dir(&prepared.dir)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", work.join("home"))
        .env("TMPDIR", work.join("tmp"))
        .env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
        .env("DOTNET_NOLOGO", "1")
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(writer2)
        .process_group(0);
    if let Some(project_run) = &req.project_run {
        command.envs(&project_run.env);
    }
    let started = Instant::now();
    let mut child = command
        .spawn()
        .map_err(|e| Refused(format!("cannot start {}: {e}", prepared.program.display())))?;
    drop(command);
    let pid = child.id();

    let mut log = File::create_new(&prepared.log).map_err(|e| {
        kill_group(pid);
        let _ = child.wait();
        Refused(format!("log {}: {e}", prepared.log.display()))
    })?;
    let project_run = req.project_run.is_some();
    let reader_thread = std::thread::spawn(move || {
        let (scan, parsed, complete, digest, _) =
            drain_output(reader, &mut log, LOG_CAP_BYTES, LINE_CAP_BYTES, project_run);
        (scan, parsed, complete, digest)
    });

    let deadline =
        call_deadline.map_or(started + req.timeout, |end| end.min(started + req.timeout));
    let mut timed_out = false;
    let mut stopped = false;
    let status = loop {
        if stop.load(Ordering::Relaxed) {
            stopped = true;
            kill_group(pid);
            break child.wait().ok();
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                timed_out = true;
                kill_group(pid);
                break child.wait().ok();
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => {
                kill_group(pid);
                break child.wait().ok();
            }
        }
    };
    // Whatever the program left behind in its group goes with it, and closes the pipe.
    kill_group(pid);
    let elapsed = started.elapsed();
    let (scan, parsed, log_complete, log_sha256) = reader_thread.join().unwrap_or_default();

    let exit_code = status.and_then(|s| s.code());
    let mut result = base;
    result.ok = !timed_out && !stopped && exit_code == Some(0);
    result.exit_code = exit_code;
    result.signal = status.and_then(|s| s.signal());
    result.wall_s = (elapsed.as_secs_f64() * 1000.0).round() / 1000.0;
    result.elapsed = elapsed;
    result.timed_out = timed_out;
    result.stopped = stopped;
    result.key_lines = scan.key_lines;
    result.parsed = parsed;
    result.log_complete = log_complete;
    result.log_sha256 = log_sha256;
    if result.engine_version.is_none() {
        result.engine_version = scan.engine_version;
    }
    Ok(result)
}

fn drain_output(
    reader: impl std::io::Read,
    log: &mut impl Write,
    log_cap: u64,
    line_cap: usize,
    hash: bool,
) -> (
    Scan,
    oxidepm_adapter_unreal::parse::LogReport,
    bool,
    Option<String>,
    usize,
) {
    let mut scan = Scan::default();
    let mut parser = Parser::default();
    let mut written = 0u64;
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    let mut peak_buf = 0usize;
    let mut complete = true;
    let mut digest = hash.then(Sha256::new);
    let mut saw_bytes = false;
    let mut dropping = false;

    loop {
        let chunk = match reader.fill_buf() {
            Ok([]) => break,
            Ok(chunk) => chunk,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                complete = false;
                break;
            }
        };
        let (slice, ended_line) = match chunk.iter().position(|&b| b == b'\n') {
            Some(pos) => (&chunk[..=pos], true),
            None => (chunk, false),
        };
        let consumed = slice.len();
        saw_bytes = true;

        let saved = consumed.min(log_cap.saturating_sub(written) as usize);
        if saved != consumed {
            complete = false;
        }
        if saved != 0 {
            match log.write_all(&slice[..saved]) {
                Ok(()) => {
                    if let Some(digest) = &mut digest {
                        digest.update(&slice[..saved]);
                    }
                }
                Err(_) => {
                    complete = false;
                    digest = None;
                }
            }
            written += saved as u64;
        }

        if !dropping {
            let room = line_cap.saturating_sub(buf.len());
            let take = consumed.min(room);
            buf.extend_from_slice(&slice[..take]);
            peak_buf = peak_buf.max(buf.len());
            if take < consumed {
                dropping = true;
            }
        }

        reader.consume(consumed);

        if ended_line {
            parser.line_bytes(&buf);
            scan.line(String::from_utf8_lossy(&buf).trim_end_matches(['\n', '\r']));
            buf.clear();
            saw_bytes = false;
            dropping = false;
        }
    }
    if saw_bytes {
        parser.line_bytes(&buf);
        scan.line(String::from_utf8_lossy(&buf).trim_end_matches(['\n', '\r']));
    }
    (
        scan,
        parser.finish(),
        complete,
        digest.map(|digest| format!("{:x}", digest.finalize())),
        peak_buf,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(req: &Request) -> Result<RunResult, Refused> {
        super::run(req, &AtomicBool::new(false))
    }

    use std::os::unix::fs::symlink;

    fn fixtures() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
    }

    /// A program that loads `fake.env` (knobs of the fixture) from its own directory and runs the
    /// fixture `which`.
    fn wrapper(path: &Path, which: &str, prologue: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            format!(
                "#!/bin/sh\n. \"$(dirname \"$0\")/fake.env\"\n{prologue}\nexec {} \"$@\"\n",
                fixtures().join(which).display()
            ),
        )
        .unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    struct Fake {
        dir: tempfile::TempDir,
        engine: PathBuf,
        project: PathBuf,
        args_log: PathBuf,
    }

    impl Fake {
        fn new(mode: &str) -> Fake {
            Fake::with(mode, "", "")
        }

        fn with(mode: &str, extra_env: &str, prologue: &str) -> Fake {
            let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or("/var/tmp".into()))
                .unwrap();
            let root = dir.path().canonicalize().unwrap();
            let engine = root.join("engine");
            let project_dir = root.join("project");
            fs::create_dir_all(&project_dir).unwrap();
            fs::write(project_dir.join("SampleGame.uproject"), "{}").unwrap();
            let args_log = root.join("args.log");
            fs::create_dir_all(engine.join("Engine/Build")).unwrap();
            fs::write(
                engine.join("Engine/Build/Build.version"),
                r#"{"MajorVersion": 5, "MinorVersion": 5, "PatchVersion": 2}"#,
            )
            .unwrap();
            let env = format!(
                "FAKE_MODE={mode}\nFAKE_ARGS_LOG={}\nexport FAKE_MODE FAKE_ARGS_LOG\n{extra_env}\n",
                args_log.display()
            );
            for (rel, fixture) in [
                ("Engine/Build/BatchFiles/Linux/Build.sh", "fake-ubt"),
                ("Engine/Build/BatchFiles/RunUAT.sh", "fake-uat"),
                ("Engine/Binaries/Linux/UnrealEditor-Cmd", "fake-editor-cmd"),
            ] {
                let path = engine.join(rel);
                wrapper(&path, fixture, prologue);
                fs::write(path.with_file_name("fake.env"), &env).unwrap();
            }
            wrapper(&project_dir.join("Game.sh"), "fake-packaged-game", prologue);
            fs::write(project_dir.join("fake.env"), &env).unwrap();
            Fake {
                dir,
                engine,
                project: project_dir,
                args_log,
            }
        }

        fn request(&self, kind: Kind) -> Request {
            Request {
                kind,
                cwd: self.project.clone(),
                state: self.dir.path().to_path_buf(),
                engine: Some(self.engine.clone()),
                exe: Some("Game.sh".into()),
                project: Some("SampleGame.uproject".into()),
                work: ".oxidepm/unreal".into(),
                timeout: Duration::from_secs(30),
                target: None,
                platform: "Linux".into(),
                config: "Development".into(),
                commandlet: Some("FixtureCommandlet".into()),
                engine_version: None,
                extra: Vec::new(),
                dry_run: false,
                project_run: None,
            }
        }

        fn args(&self) -> Vec<Vec<String>> {
            fs::read_to_string(&self.args_log)
                .unwrap_or_default()
                .lines()
                .map(|l| l.split('\t').map(str::to_string).collect())
                .collect()
        }
    }

    #[test]
    fn each_kind_runs_with_the_baked_flags_and_gives_the_result() {
        let fake = Fake::new("success");
        for (kind, marker, flags) in [
            (
                Kind::Ubt,
                "Result: Succeeded",
                vec![
                    "SampleGame",
                    "Linux",
                    "Development",
                    "-NoEngineChanges",
                    "-MaxParallelActions=8",
                ],
            ),
            (
                Kind::Uat,
                "AutomationTool exiting with ExitCode=0",
                vec![
                    "BuildCookRun",
                    "-SkipZenStore",
                    "-platform=Linux",
                    "-ubtargs=-NoEngineChanges -MaxParallelActions=8",
                ],
            ),
            (
                Kind::EditorCmd,
                "FIXTURE_MARKER: PASS",
                vec!["-run=FixtureCommandlet", "-SkipZenStore", "-unattended"],
            ),
            (Kind::Game, "FIXTURE_MARKER: PASS", vec!["-unattended"]),
        ] {
            let result = run(&fake.request(kind)).unwrap();
            assert!(result.ok, "{kind:?}: {result:?}");
            assert_eq!(result.exit_code, Some(0));
            assert!(result.wall_s >= 0.0 && !result.timed_out);
            assert!(
                result.key_lines.iter().any(|l| l.contains(marker)),
                "{kind:?}: {:?}",
                result.key_lines
            );
            let log = fs::read_to_string(&result.log).unwrap();
            assert!(log.contains(marker), "{kind:?}: {log}");
            let seen = fake.args().pop().unwrap();
            for flag in flags {
                assert!(
                    seen.contains(&flag.to_string()),
                    "{kind:?}: {flag} not in {seen:?}"
                );
            }
            assert!(
                seen.iter()
                    .any(|a| a.starts_with("-abslog=") && a.contains(".oxidepm/unreal/logs/")),
                "{seen:?}"
            );
            if kind != Kind::Game {
                assert_eq!(result.engine_version.as_deref(), Some("5.5.2"));
            } else {
                assert_eq!(result.engine_version.as_deref(), Some("5.5.0"));
            }
        }
    }

    #[test]
    fn a_nonzero_exit_fails_cleanly_with_the_exit_code_and_the_error_line() {
        let fake = Fake::with("nonzero", "FAKE_EXIT_CODE=7\nexport FAKE_EXIT_CODE", "");
        for kind in [Kind::Ubt, Kind::Uat, Kind::EditorCmd, Kind::Game] {
            let result = run(&fake.request(kind)).unwrap();
            assert!(!result.ok, "{kind:?}");
            assert_eq!(result.exit_code, Some(7), "{kind:?}");
            assert!(!result.timed_out);
            assert!(
                result
                    .key_lines
                    .iter()
                    .any(|l| l.to_lowercase().contains("error")
                        || l.contains("Failure")
                        || l.contains("ExitCode=7")
                        || l.contains("error code: 7")),
                "{kind:?}: {:?}",
                result.key_lines
            );
        }
    }

    #[test]
    fn a_conflicting_instance_is_reported_in_the_key_lines() {
        let fake = Fake::new("conflict");
        let result = run(&fake.request(Kind::Ubt)).unwrap();
        assert!(!result.ok);
        assert_eq!(result.exit_code, Some(10));
        assert!(
            result
                .key_lines
                .iter()
                .any(|l| l.contains("conflicting instance")),
            "{:?}",
            result.key_lines
        );
    }

    #[test]
    fn a_program_that_hangs_is_stopped_at_the_time_limit() {
        let fake = Fake::new("hang");
        let mut req = fake.request(Kind::Uat);
        req.timeout = Duration::from_millis(600);
        let started = Instant::now();
        let result = run(&req).unwrap();
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(result.timed_out && !result.ok);
        assert_eq!(result.exit_code, None);
        assert!(result.wall_s >= 0.5);
        let log = fs::read_to_string(&result.log).unwrap();
        assert!(log.contains("FAKE_HANG_READY"), "{log}");
    }

    fn gone(pid: i32) -> bool {
        match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => true,
            Ok(stat) => stat[stat.rfind(')').unwrap() + 2..].starts_with('Z'),
        }
    }

    #[test]
    fn what_the_program_leaves_in_its_group_is_ended_with_it() {
        let fake = Fake::with(
            "success",
            "",
            "sleep 300 >/dev/null 2>&1 &\necho $! > \"$(dirname \"$0\")/stray.pid\"",
        );
        let result = run(&fake.request(Kind::Ubt)).unwrap();
        assert!(result.ok);
        let pid: i32 =
            fs::read_to_string(fake.engine.join("Engine/Build/BatchFiles/Linux/stray.pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while !gone(pid) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(gone(pid), "the stray child {pid} is still running");
    }

    #[test]
    fn the_program_gets_a_small_environment_of_its_own() {
        let fake = Fake::with("success", "", "env | sort > \"$(dirname \"$0\")/env.txt\"");
        std::env::set_var("UNREAL_TEST_SECRET", "x");
        let result = run(&fake.request(Kind::Ubt)).unwrap();
        assert!(result.ok);
        let env =
            fs::read_to_string(fake.engine.join("Engine/Build/BatchFiles/Linux/env.txt")).unwrap();
        assert!(!env.contains("UNREAL_TEST_SECRET"), "{env}");
        assert!(
            env.contains("HOME=") && env.contains(".oxidepm/unreal/home"),
            "{env}"
        );
        assert!(
            env.contains("TMPDIR=") && env.contains("PATH=/usr/bin:/bin"),
            "{env}"
        );
    }

    #[test]
    fn a_dry_run_starts_nothing_and_writes_nothing() {
        let fake = Fake::new("success");
        let mut req = fake.request(Kind::Ubt);
        req.dry_run = true;
        let result = run(&req).unwrap();
        assert!(result.dry_run && result.ok);
        assert!(
            result.argv[0].ends_with("Build.sh")
                && result.argv.contains(&"-NoEngineChanges".to_string())
        );
        assert!(!fake.project.join(".oxidepm").exists());
        assert!(fake.args().is_empty());
    }

    #[test]
    fn an_unknown_engine_version_warns_and_uses_the_conservative_flags() {
        let fake = Fake::new("success");
        fs::remove_file(fake.engine.join("Engine/Build/Build.version")).unwrap();
        let mut req = fake.request(Kind::Ubt);
        req.engine_version = Some("9.1".into());
        let result = run(&req).unwrap();
        assert!(result.ok);
        assert_eq!(result.warnings.len(), 1, "{:?}", result.warnings);
        let seen = fake.args().pop().unwrap();
        assert!(
            !seen.contains(&"-MaxParallelActions=8".to_string()),
            "{seen:?}"
        );
        assert!(
            seen.contains(&"-Project=".to_string())
                || seen.iter().any(|a| a.starts_with("-Project="))
        );
    }

    #[test]
    fn extra_arguments_come_last() {
        let fake = Fake::new("success");
        let mut req = fake.request(Kind::Ubt);
        req.extra = vec!["-Foo".into(), "-Bar=1".into()];
        run(&req).unwrap();
        let seen = fake.args().pop().unwrap();
        assert_eq!(&seen[seen.len() - 2..], ["-Foo", "-Bar=1"]);
    }

    fn refused(req: &Request) -> String {
        run(req).expect_err("this request should be refused").0
    }

    #[test]
    fn requests_that_cannot_be_run_are_refused_before_anything_starts() {
        let fake = Fake::new("success");
        let mut req = fake.request(Kind::Ubt);
        req.engine = Some("engine".into());
        assert!(refused(&req).contains("absolute"));

        let mut req = fake.request(Kind::Ubt);
        req.engine = Some(fake.dir.path().join("nowhere"));
        assert!(refused(&req).contains("engine program"));

        let mut req = fake.request(Kind::Ubt);
        req.project = None;
        assert!(refused(&req).contains(".uproject"));

        let mut req = fake.request(Kind::Ubt);
        req.project = Some("../outside.uproject".into());
        assert!(refused(&req).contains(".."));

        let mut req = fake.request(Kind::Ubt);
        req.project = Some(fake.dir.path().join("outside.uproject"));
        assert!(refused(&req).contains("outside the project directory"));

        let mut req = fake.request(Kind::Ubt);
        req.project = Some("Game.sh".into());
        assert!(refused(&req).contains("not a .uproject"));

        let mut req = fake.request(Kind::Ubt);
        req.work = "../elsewhere".into();
        assert!(refused(&req).contains(".."));

        let mut req = fake.request(Kind::Ubt);
        req.work = fake.dir.path().join("elsewhere");
        assert!(refused(&req).contains("outside the project directory"));

        let mut req = fake.request(Kind::EditorCmd);
        req.commandlet = None;
        assert!(refused(&req).contains("--commandlet"));

        let mut req = fake.request(Kind::Game);
        req.exe = None;
        assert!(refused(&req).contains("--exe"));

        let mut req = fake.request(Kind::Game);
        req.exe = Some("missing.sh".into());
        assert!(refused(&req).contains("packaged game"));

        let mut req = fake.request(Kind::Uat);
        req.engine = None;
        assert!(refused(&req).contains("--engine"));
        assert!(fake.args().is_empty());
    }

    #[test]
    fn a_work_directory_that_is_a_link_out_of_the_project_is_refused() {
        let fake = Fake::new("success");
        let outside = fake.dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, fake.project.join("linked")).unwrap();
        let mut req = fake.request(Kind::Ubt);
        req.work = "linked".into();
        assert!(refused(&req).contains("leads outside"));
        assert!(!outside.join("logs").exists());
        assert!(fake.args().is_empty());
    }

    #[test]
    fn the_engine_version_is_read_from_the_version_file() {
        let fake = Fake::new("success");
        assert_eq!(read_engine_version(&fake.engine).as_deref(), Some("5.5.2"));
        fs::write(fake.engine.join("Engine/Build/Build.version"), "{").unwrap();
        assert_eq!(read_engine_version(&fake.engine), None);
        fs::write(
            fake.engine.join("Engine/Build/Build.version"),
            r#"{"MajorVersion": 5, "MinorVersion": "x", "PatchVersion": 0}"#,
        )
        .unwrap();
        assert_eq!(read_engine_version(&fake.engine), None);
    }

    #[test]
    fn stopping_ends_the_running_program_group() {
        let fake = Fake::with("hang", "", "sleep 30 &");
        let mut req = fake.request(Kind::Ubt);
        req.timeout = Duration::from_secs(4);
        let logs = fake.project.join(&req.work).join("logs");
        let stop = AtomicBool::new(false);
        let result = std::thread::scope(|scope| {
            let run = scope.spawn(|| super::run(&req, &stop).unwrap());
            let ready = oxidepm_runtime_testkit::wait_for(3, || {
                fs::read_dir(&logs).is_ok_and(|mut files| {
                    files.any(|file| {
                        file.ok()
                            .and_then(|file| fs::read_to_string(file.path()).ok())
                            .is_some_and(|text| text.contains("FAKE_HANG_READY"))
                    })
                })
            });
            stop.store(true, Ordering::Relaxed);
            let result = run.join().unwrap();
            assert!(ready, "{result:?}");
            result
        });
        assert!(result.stopped);
        assert!(!result.ok);
        assert!(!result.timed_out);
        assert!(result.exit_code.is_none());
    }

    #[test]
    fn symlink_confinement_applies_to_exe_project_and_work_subdirs() {
        let fake = Fake::new("success");
        let outside = fake.dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();

        // --exe symlink escaping the project directory
        let outside_exe = outside.join("outside-game.sh");
        fs::write(&outside_exe, "#!/bin/sh\necho escaped\n").unwrap();
        fs::set_permissions(&outside_exe, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&outside_exe, fake.project.join("linked-game.sh")).unwrap();
        let mut req = fake.request(Kind::Game);
        req.exe = Some("linked-game.sh".into());
        assert!(refused(&req).contains("leads outside"));

        // --project symlink escaping the project directory
        let outside_project = outside.join("Outside.uproject");
        fs::write(&outside_project, "{}").unwrap();
        symlink(&outside_project, fake.project.join("Linked.uproject")).unwrap();
        let mut req = fake.request(Kind::Ubt);
        req.project = Some("Linked.uproject".into());
        assert!(refused(&req).contains("leads outside"));

        // work/{logs,home,tmp} symlinks escaping the project directory
        for sub in ["logs", "home", "tmp"] {
            let work = fake.project.join(format!("work-{sub}"));
            fs::create_dir_all(&work).unwrap();
            let outside_sub = outside.join(sub);
            fs::create_dir_all(&outside_sub).unwrap();
            symlink(&outside_sub, work.join(sub)).unwrap();
            let mut req = fake.request(Kind::Ubt);
            req.work = format!("work-{sub}").into();
            assert!(
                refused(&req).contains("leads outside"),
                "work/{sub} symlink must be refused"
            );
            assert!(
                fs::read_dir(&outside_sub).unwrap().next().is_none(),
                "nothing may be written into outside {sub}"
            );
        }
    }

    #[test]
    fn oversized_line_is_bounded_and_respects_log_cap() {
        let mut input = vec![b'a'; 256 * 1024];
        input.extend_from_slice(b"\nERROR: after giant line\n");
        let mut log = Vec::new();
        let (scan, _parsed, complete, digest, peak_buf) =
            drain_output(input.as_slice(), &mut log, 128 * 1024, LINE_CAP_BYTES, true);
        assert!(peak_buf <= LINE_CAP_BYTES, "peak_buf={peak_buf}");
        assert_eq!(log.len(), 128 * 1024);
        assert!(!complete);
        assert!(digest.is_some());
        assert!(
            scan.key_lines
                .iter()
                .any(|line| line.contains("ERROR: after giant line")),
            "{:?}",
            scan.key_lines
        );
    }
}
