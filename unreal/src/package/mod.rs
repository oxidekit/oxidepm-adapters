//! Build, cook and archive a project in separately resumable phases.

pub(crate) mod record;
pub(crate) mod revision;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use oxidepm_adapter_proto::messages::{InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::Output;
use oxidepm_time::Timestamp;
use serde_json::{json, Value};

use crate::flags::{self, Kind};
use crate::gate::{self, FailKind, GateOpts};
use crate::mutex::EngineLock;
use crate::run::{self, Refused, Request};
use crate::{compare, swap, validate};

use record::{Evidence, Name, Phase, Recipe, State, Status, Store};

const USAGE: &str =
    "usage: unreal-package build --engine DIR --project FILE [--variant normal|sm5-low]
       [--archive-root DIR] [--phase build|cook|package|all] [--budget SECS]
       [--resume ID] [--platform P] [--config C]
       [--low-config FILE] [--swap-target Config/DefaultEngine.ini]
       unreal-package validate ARCHIVE_DIR [--variant normal|sm5-low] [--project FILE]
         [--expect-pak NAME]... [--min-pak-kib N] [--shader-marker TEXT]...
       unreal-package verify ARCHIVE_DIR
       unreal-package compare SPEC
       unreal-package status ID
       unreal-package recover
       unreal-package retain --help
";
const WORK: &str = ".oxidepm/unreal";
pub(crate) const DEFAULT_ARCHIVE_ROOT: &str = ".oxidepm/unreal/archives";
const VERB_LIMIT_SECS: u64 = 3600;
// Leave time for the adapter to stop UAT, sync state and reply before the relay closes.
const BUDGET_LIMIT_SECS: u64 = 3500;
const PHASE_LIMIT: Duration = Duration::from_secs(3300);

pub(crate) fn check_variant(name: &str) -> Result<(), Refused> {
    match name {
        "normal" | "sm5-low" => Ok(()),
        _ => Err(Refused(format!(
            "unknown package variant {name:?}. Use normal or sm5-low"
        ))),
    }
}

#[derive(Default)]
enum Selection {
    #[default]
    Continue,
    All,
    One(Name),
}

impl Selection {
    fn parse(text: &str) -> Result<Self, Refused> {
        match text {
            "build" => Ok(Self::One(Name::Build)),
            "cook" => Ok(Self::One(Name::Cook)),
            "package" => Ok(Self::One(Name::Package)),
            "all" => Ok(Self::All),
            _ => Err(Refused(
                "--phase must be build, cook, package or all".into(),
            )),
        }
    }

    fn phases(&self, state: &State) -> Vec<Name> {
        match *self {
            Self::One(name) => vec![name],
            Self::All => Name::UAT.to_vec(),
            Self::Continue => {
                let start = state.next_phase.unwrap_or(Name::Build);
                Name::UAT[start as usize..].to_vec()
            }
        }
    }
}

#[derive(Default)]
struct Build {
    engine: Option<PathBuf>,
    project: Option<PathBuf>,
    variant: Option<String>,
    low_config: Option<PathBuf>,
    swap_target: Option<PathBuf>,
    archive_root: Option<PathBuf>,
    phase: Selection,
    budget: Option<u64>,
    resume: Option<String>,
    platform: Option<String>,
    config: Option<String>,
}

impl Build {
    fn parse(args: &[String]) -> Result<Self, Refused> {
        let mut build = Self::default();
        let mut seen = std::collections::HashSet::new();
        let mut args = args.iter();
        while let Some(flag) = args.next() {
            if !seen.insert(flag) {
                return Err(Refused(format!("{flag} may only be set once")));
            }
            let value = args
                .next()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| Refused(format!("{flag} needs a value")))?;
            match flag.as_str() {
                "--engine" => build.engine = Some(value.into()),
                "--project" => build.project = Some(value.into()),
                "--variant" => {
                    check_variant(value)?;
                    build.variant = Some(value.clone());
                }
                "--low-config" => build.low_config = Some(value.into()),
                "--swap-target" => build.swap_target = Some(value.into()),
                "--archive-root" => build.archive_root = Some(value.into()),
                "--phase" => build.phase = Selection::parse(value)?,
                "--budget" => {
                    let seconds = value
                        .parse::<u64>()
                        .ok()
                        .filter(|&n| n <= VERB_LIMIT_SECS)
                        .ok_or_else(|| {
                            Refused(format!(
                                "--budget must be an integer from 0 to {VERB_LIMIT_SECS}"
                            ))
                        })?;
                    build.budget = Some(seconds.min(BUDGET_LIMIT_SECS));
                }
                "--resume" => {
                    check_id(value)?;
                    build.resume = Some(value.clone());
                }
                "--platform" => build.platform = Some(build_setting(flag, value)?),
                "--config" => build.config = Some(build_setting(flag, value)?),
                _ => return Err(Refused(format!("unknown argument {flag:?}"))),
            }
        }
        Ok(build)
    }

    fn new_state(
        &self,
        cwd: &Path,
        state_dir: &Path,
        dry_run: bool,
    ) -> Result<(State, Option<fs::File>), Refused> {
        let engine = self
            .engine
            .as_deref()
            .ok_or_else(|| Refused("build needs --engine".into()))?;
        let project = self
            .project
            .as_deref()
            .ok_or_else(|| Refused("build needs --project".into()))?;
        let engine = check_engine(cwd, engine)?;
        let project = check_project(cwd, project)?;
        let project_dir = project.parent().expect("project file has a parent");
        let variant = self.variant.as_deref().unwrap_or("normal");
        let project_lock = lock_project(state_dir, cwd, project_dir, variant, dry_run)?;
        let swap_config = self.swap_config(cwd, project_dir, variant)?;
        if let Some(config) = swap_config.as_ref().filter(|_| !dry_run) {
            config.check_writable(cwd, project_dir)?;
        }
        let archive_root = self
            .archive_root
            .as_deref()
            .unwrap_or_else(|| Path::new(DEFAULT_ARCHIVE_ROOT));
        let archive_root = run::inside(cwd, archive_root, "archive root")?;
        record::check_directory(cwd, &archive_root).map_err(io_error("archive root"))?;

        let engine_version = run::read_engine_version(&engine);
        let flags = flags::package_flags_for(engine_version.as_deref());
        let (commit, dirty) = if dry_run {
            // Dry-run sandbox profiles do not allow subprocesses.
            ("COMMIT8".to_owned(), false)
        } else {
            revision::read(&project, state_dir)?
        };
        let time = Timestamp::now();
        let created_ms = time.unix_millis();
        let id = format!(
            "pkg-{created_ms}-{}",
            record::nonce().map_err(io_error("package ID"))?
        );
        let suffix = if variant == "sm5-low" { "-sm5low" } else { "" };
        let archive_dir =
            record::choose_archive(cwd, &archive_root, time, &commit, suffix, dry_run)
                .map_err(io_error("archive directory"))?;
        Ok((
            State::new(
                id,
                Recipe {
                    cwd: cwd.to_owned(),
                    project,
                    engine,
                    engine_version,
                    variant: variant.into(),
                    swap_config,
                    platform: self.platform.clone().unwrap_or_else(|| "Linux".into()),
                    config: self.config.clone().unwrap_or_else(|| "Development".into()),
                    commit,
                    dirty,
                    archive_dir,
                    flags,
                },
                created_ms,
            ),
            project_lock,
        ))
    }

    fn swap_config(
        &self,
        cwd: &Path,
        project_dir: &Path,
        variant: &str,
    ) -> Result<Option<swap::Config>, Refused> {
        if variant == "sm5-low" {
            let low = self
                .low_config
                .as_deref()
                .ok_or_else(|| Refused("sm5-low needs --low-config".into()))?;
            return swap::Config::validate(cwd, project_dir, low, self.swap_target.as_deref())
                .map(Some);
        }
        if self.low_config.is_some() || self.swap_target.is_some() {
            return Err(Refused(
                "--low-config and --swap-target need --variant sm5-low".into(),
            ));
        }
        Ok(None)
    }

    fn check_resume(&self, cwd: &Path, recipe: &Recipe) -> Result<(), Refused> {
        if cwd != recipe.cwd {
            return Err(Refused(
                "resume the package from its original working directory".into(),
            ));
        }
        let project = check_project(cwd, self.project.as_deref().unwrap_or(&recipe.project))?;
        let engine = check_engine(cwd, self.engine.as_deref().unwrap_or(&recipe.engine))?;
        let archive_dir = run::inside(cwd, &recipe.archive_dir, "archive directory")?;
        let archive_root = archive_dir
            .parent()
            .ok_or_else(|| Refused("invalid archive directory".into()))?;
        let chosen_root = self
            .archive_root
            .as_deref()
            .map(|root| run::inside(cwd, root, "archive root"))
            .transpose()?;
        if project != recipe.project
            || engine != recipe.engine
            || chosen_root.is_some_and(|root| root != archive_root)
            || self
                .variant
                .as_ref()
                .is_some_and(|value| value != &recipe.variant)
            || self
                .platform
                .as_ref()
                .is_some_and(|value| value != &recipe.platform)
            || self
                .config
                .as_ref()
                .is_some_and(|value| value != &recipe.config)
        {
            return Err(Refused(
                "resume must use the original package settings".into(),
            ));
        }
        if run::read_engine_version(&engine) != recipe.engine_version {
            return Err(Refused(
                "the engine version changed since the package was started".into(),
            ));
        }
        Ok(())
    }
}

fn build_setting(name: &str, value: &str) -> Result<String, Refused> {
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(Refused(format!(
            "{name} must be letters, digits and underscores"
        )));
    }
    Ok(value.to_owned())
}

pub(crate) fn check_id(id: &str) -> Result<(), Refused> {
    let valid = id
        .strip_prefix("pkg-")
        .and_then(|s| s.split_once('-'))
        .is_some_and(|(time, nonce)| {
            time.parse::<u64>().is_ok()
                && time.bytes().all(|b| b.is_ascii_digit())
                && nonce.len() == 6
                && nonce.bytes().all(|b| b.is_ascii_hexdigit())
        });
    if !valid {
        return Err(Refused("invalid package ID".into()));
    }
    Ok(())
}

fn check_engine(cwd: &Path, engine: &Path) -> Result<PathBuf, Refused> {
    if !engine.is_absolute() {
        return Err(Refused("--engine must be an absolute path".into()));
    }
    let engine = engine
        .canonicalize()
        .map_err(io_error("engine directory"))?;
    if engine.to_str().is_none() {
        return Err(Refused(
            "the engine directory must have a UTF-8 path".into(),
        ));
    }
    if engine.starts_with(cwd) || cwd.starts_with(&engine) {
        return Err(Refused(
            "the read-only engine and working directory must be separate".into(),
        ));
    }
    let program = run::engine_program(&engine, Kind::Uat).expect("UAT has a program");
    run::check_executable(&program, "the engine program")?;
    Ok(engine)
}

pub(crate) fn check_project(cwd: &Path, project: &Path) -> Result<PathBuf, Refused> {
    let project = run::inside(cwd, project, "project")?;
    let project = project.canonicalize().map_err(io_error("project"))?;
    if !project.starts_with(cwd) {
        return Err(Refused(
            "the project leads outside the working directory".into(),
        ));
    }
    if project.to_str().is_none()
        || project.extension().and_then(|e| e.to_str()) != Some("uproject")
        || !project.is_file()
    {
        return Err(Refused(
            "project must be a .uproject file with a UTF-8 path".into(),
        ));
    }
    Ok(project)
}

fn io_error(what: &str) -> impl FnOnce(io::Error) -> Refused + '_ {
    move |error| Refused(format!("{what}: {error}"))
}

fn load(state_dir: &Path, id: &str) -> Result<(Store, State), Refused> {
    check_id(id)?;
    (|| {
        let store = Store::open(state_dir, false)?;
        let state = store.load(id)?;
        Ok((store, state))
    })()
    .map_err(|e: io::Error| match e.kind() {
        io::ErrorKind::NotFound => Refused(format!("unknown package {id}")),
        _ => Refused(format!("cannot read package {id}: {e}")),
    })
}

fn lock(state_dir: &Path, id: &str) -> Result<EngineLock, Refused> {
    EngineLock::try_package(state_dir, id)
        .map_err(io_error("package lock"))?
        .ok_or_else(|| Refused(format!("package {id} is already running")))
}

fn lock_project(
    state_dir: &Path,
    cwd: &Path,
    project: &Path,
    variant: &str,
    dry_run: bool,
) -> Result<Option<fs::File>, Refused> {
    if dry_run {
        return Ok(None);
    }
    let project_lock = swap::try_project_lock(cwd, project, variant == "sm5-low")
        .map_err(io_error("project lock"))?
        .ok_or_else(|| Refused(format!("project is busy: {}", project.display())))?;
    swap::ensure_clear(state_dir, project).map_err(io_error("check project config"))?;
    Ok(Some(project_lock))
}

struct Runner<'a> {
    state_dir: &'a Path,
    out: &'a Output,
    stop: &'a AtomicBool,
    deadline: Instant,
}

impl Runner<'_> {
    fn status(&self, id: &str) -> Result<InvokeResult, Refused> {
        let (_, state) = load(self.state_dir, id)?;
        let evidence = if state.phase(Name::Package).status == Status::Done {
            record::open_below(&state.recipe.cwd, &state.recipe.archive_dir, false, false)
                .and_then(|dir| state.read_evidence(&dir))
                .ok()
                .flatten()
        } else {
            None
        };
        self.out.stdout(format!(
            "package {}\narchive: {}\n",
            state.id,
            state.recipe.archive_dir.display()
        ));
        for phase in &state.phases {
            self.out.stdout(format!(
                "{}: {}\n",
                phase.name.as_str(),
                phase_status(phase.status)
            ));
        }
        Ok(reply(&state, false, evidence.as_ref(), None, 0))
    }

    fn build(&self, build: Build, cwd: &Path, dry_run: bool) -> Result<InvokeResult, Refused> {
        for path in [
            WORK,
            ".oxidepm/unreal/logs",
            ".oxidepm/unreal/home",
            ".oxidepm/unreal/tmp",
            ".oxidepm/unreal/ddc",
        ] {
            record::check_directory(cwd, &cwd.join(path)).map_err(io_error("work directory"))?;
        }
        if let Some(id) = &build.resume {
            let (store, mut state) = load(self.state_dir, id)?;
            let _lock = if dry_run {
                None
            } else {
                let lock = lock(self.state_dir, id)?;
                // Another invocation may have advanced the package before we acquired the lock.
                state = store.load(id).map_err(io_error("package state"))?;
                Some(lock)
            };
            if state.finished {
                return Err(Refused(format!("package {id} is already finished")));
            }
            if state.failed() {
                return Err(Refused(format!("package {id} has failed; start a new run")));
            }
            build.check_resume(cwd, &state.recipe)?;
            let project = state
                .recipe
                .project
                .parent()
                .expect("checked project has a parent");
            let _project_lock =
                lock_project(self.state_dir, cwd, project, &state.recipe.variant, dry_run)?;
            check_variant(&state.recipe.variant)?;
            if (state.recipe.variant == "sm5-low") != state.recipe.swap_config.is_some() {
                return Err(Refused("invalid package variant configuration".into()));
            }
            if let Some(config) = &state.recipe.swap_config {
                if state.phase(Name::Package).status != Status::Done
                    || build.low_config.is_some()
                    || build.swap_target.is_some()
                {
                    config.recheck(
                        cwd,
                        project,
                        build.low_config.as_deref(),
                        build.swap_target.as_deref(),
                    )?;
                    if !dry_run {
                        config.check_writable(cwd, project)?;
                    }
                }
            } else if build.low_config.is_some() || build.swap_target.is_some() {
                return Err(Refused("the recorded package has no config swap".into()));
            }
            let archive = record::open_below(cwd, &state.recipe.archive_dir, false, false)
                .map_err(io_error("archive directory"))?;
            if state.phase(Name::Package).status != Status::Done
                && state
                    .read_evidence(&archive)
                    .map_err(io_error("package manifest"))?
                    .is_some()
            {
                return Err(Refused(format!("package {id} already has a manifest")));
            }
            if dry_run {
                return self.preview(state, &build.phase);
            }
            self.execute(state, &store, &archive, &build.phase)
        } else {
            let (mut state, _project_lock) = build.new_state(cwd, self.state_dir, dry_run)?;
            if dry_run {
                return self.preview(state, &build.phase);
            }
            state.next_phase = build.phase.phases(&state).first().copied();
            let store =
                Store::open(self.state_dir, true).map_err(io_error("package state directory"))?;
            let _lock = lock(self.state_dir, &state.id)?;
            store
                .save(&state, false)
                .map_err(io_error("create package state"))?;
            let archive = record::open_below(cwd, &state.recipe.archive_dir, false, false)
                .map_err(io_error("archive directory"))?;
            self.execute(state, &store, &archive, &build.phase)
        }
    }

    fn preview(&self, mut state: State, selection: &Selection) -> Result<InvokeResult, Refused> {
        self.out.stdout(format!(
            "package {} (dry run)\narchive: {}\n",
            state.id,
            state.recipe.archive_dir.display()
        ));
        self.warnings(&state);
        let phases = selection.phases(&state);
        let preview_validation =
            phases.contains(&Name::Package) || state.phase(Name::Package).status == Status::Done;
        for name in phases {
            if state.phase(name).status == Status::Done {
                continue;
            }
            let preview = run::run(&self.request(&state.recipe, name, true), self.stop)?;
            self.out
                .stdout(format!("{}: {}\n", name.as_str(), json!(preview.argv)));
            state.phase_mut(name).argv = preview.argv;
        }
        if preview_validation {
            self.out.stdout("validate: inspect the completed archive\n");
        }
        Ok(reply(&state, true, None, None, 0))
    }

    fn execute(
        &self,
        mut state: State,
        store: &Store,
        archive: &fs::File,
        selection: &Selection,
    ) -> Result<InvokeResult, Refused> {
        self.out.stdout(format!(
            "package {}\narchive: {}\n",
            state.id,
            state.recipe.archive_dir.display()
        ));
        self.warnings(&state);
        let mut error = None;
        if state.phase(Name::Package).status != Status::Done {
            let phases = selection.phases(&state);
            let ran = self.run_phases(&mut state, store, phases);
            match ran {
                Ok(phase_error) => error = phase_error,
                Err(error) => return self.execution_error(&state, None, error),
            }
            if state.phase(Name::Package).status != Status::Done {
                if state.paused {
                    self.out.stdout(format!(
                        "paused; next phase: {}\n",
                        state.next_phase.expect("paused has a phase").as_str()
                    ));
                }
                let code = i32::from(state.failed());
                return Ok(reply(&state, false, None, error.as_deref(), code));
            }
        } else if let Some(config) = &state.recipe.swap_config {
            let report = state
                .swap
                .as_mut()
                .ok_or_else(|| Refused("missing package swap state".into()))?;
            if !report.restored && !report.blocked {
                // Recovery may have completed a swap after the last phase was saved.
                config.verify_original(
                    &state.recipe.cwd,
                    state
                        .recipe
                        .project
                        .parent()
                        .expect("checked project has a parent"),
                )?;
                report.restored = true;
            }
        }
        let evidence = match state
            .read_evidence(archive)
            .and_then(|existing| match existing {
                Some(evidence) => Ok(evidence),
                None => state.write_manifest(archive),
            }) {
            Ok(evidence) => evidence,
            Err(error) => {
                return self.execution_error(
                    &state,
                    None,
                    io_error("write package manifest")(error),
                );
            }
        };
        self.out
            .stdout(format!("manifest: {}\n", state.manifest_path().display()));
        self.out.stdout(format!("{}\n", json!(evidence)));
        let mut validation = None;
        if !state.restore_blocked() {
            match self.validate_archive(&mut state, store, archive) {
                Ok(result) => validation = result,
                Err(error) => return self.execution_error(&state, Some(&evidence), error),
            }
        }
        state.finished = !state.paused;
        if state.finished {
            state.next_phase = None;
        }
        if let Err(error) = store.save(&state, true) {
            return self.execution_error(
                &state,
                Some(&evidence),
                io_error("finish package state")(error),
            );
        }
        let mut result = reply(
            &state,
            false,
            Some(&evidence),
            error.as_deref(),
            i32::from(state.failed()),
        );
        if let (Some(validation), Some(value)) = (validation, &mut result.result) {
            value["validation"] = validation;
        }
        Ok(result)
    }

    fn validate_archive(
        &self,
        state: &mut State,
        store: &Store,
        archive: &fs::File,
    ) -> Result<Option<Value>, Refused> {
        let limit = validate::Limit {
            stop: self.stop,
            deadline: self.deadline,
        };
        state.next_phase = Some(Name::Validate);
        if limit.poll().is_err() {
            state.paused = true;
            self.out.stdout("paused; next phase: validate\n");
            return Ok(None);
        }
        let mut phase = Phase::new(Name::Validate);
        phase.status = Status::Running;
        phase.started_ms = Some(Timestamp::now().unix_millis());
        *state.phase_mut(Name::Validate) = phase;
        state.paused = false;
        store
            .save(state, true)
            .map_err(io_error("start package validation"))?;
        self.out.stderr("unreal-package: starting validate\n");

        let recipe = &state.recipe;
        let options = validate::Options::from_build(&recipe.variant, &recipe.project);
        let result = validate::inspect(
            &recipe.cwd,
            &recipe.archive_dir,
            archive,
            &options,
            false,
            limit,
            self.out,
        )?;
        let stopped = limit.poll().is_err();
        let validation = state.phase_mut(Name::Validate);
        validation.ended_ms = Some(Timestamp::now().unix_millis());
        if stopped {
            validation.status = Status::PhaseTimeout;
            validation.fail_kind = Some(FailKind::Timeout);
            state.paused = true;
            self.out.stdout("paused; next phase: validate\n");
        } else {
            validation.exit_code = Some(result.exit_code);
            validation.status = if result.exit_code == 0 {
                Status::Done
            } else {
                Status::Failed
            };
        }
        Ok(result.result)
    }

    fn execution_error(
        &self,
        state: &State,
        evidence: Option<&Evidence>,
        error: Refused,
    ) -> Result<InvokeResult, Refused> {
        if state.swap.is_none() {
            return Err(error);
        }
        self.out.stderr(format!("unreal-package: {}\n", error.0));
        let code = if state.restore_blocked() { 1 } else { 2 };
        Ok(reply(state, false, evidence, Some(&error.0), code))
    }

    fn run_phases(
        &self,
        state: &mut State,
        store: &Store,
        phases: Vec<Name>,
    ) -> Result<Option<String>, Refused> {
        let Some(config) = &state.recipe.swap_config else {
            return self.phases(state, store, phases);
        };
        if self.stop.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(Refused("packaging stopped".into()));
        }
        if Instant::now() >= self.deadline
            || phases
                .iter()
                .all(|&name| state.phase(name).status == Status::Done)
        {
            return self.phases(state, store, phases);
        }
        let cwd = state.recipe.cwd.clone();
        let project = state
            .recipe
            .project
            .parent()
            .expect("checked project has a parent");
        let swap =
            match swap::Swap::begin(&cwd, project, self.state_dir, config, swap::Failpoint::None) {
                Ok(swap) => swap,
                Err(failure) => {
                    if let Some(report) = failure.report {
                        state.swap = Some(report);
                        store
                            .save(state, true)
                            .map_err(io_error("save swap result"))?;
                    }
                    return Err(failure.error);
                }
            };
        state.swap = Some(swap.report());
        let (ran, outcome) = swap::with_guard(swap, || {
            store
                .save(state, true)
                .map_err(io_error("save active swap"))?;
            self.phases(state, store, phases)
        });
        let ran = ran.unwrap_or_else(|_| Err(Refused("packaging panicked".into())));
        let report = state.swap.as_mut().expect("the swap has a report");
        report.record(&outcome);
        if let Some(detail) = outcome.detail() {
            self.out.stderr(format!("unreal-package: {detail}\n"));
        }
        store
            .save(state, true)
            .map_err(io_error("save swap result"))?;
        match (ran, outcome) {
            (Ok(_), swap::RestoreOutcome::Blocked(detail)) => Ok(Some(detail)),
            (Err(Refused(error)), swap::RestoreOutcome::Blocked(detail)) => {
                Err(Refused(format!("{error}\n{detail}")))
            }
            (result, _) => result,
        }
    }

    fn warnings(&self, state: &State) {
        for warning in &state.recipe.flags.warnings {
            self.out
                .stderr(format!("unreal-package: warning: {warning}\n"));
        }
    }

    fn phases(
        &self,
        state: &mut State,
        store: &Store,
        phases: Vec<Name>,
    ) -> Result<Option<String>, Refused> {
        for name in phases.iter().copied() {
            if state.phase(name).status == Status::Done {
                continue;
            }
            state.next_phase = Some(name);
            if Instant::now() >= self.deadline {
                state.paused = true;
                store
                    .save(state, true)
                    .map_err(io_error("pause package state"))?;
                return Ok(None);
            }

            let opts = GateOpts::until(self.deadline.min(Instant::now() + PHASE_LIMIT));
            let mut phase = Phase::new(name);
            phase.status = Status::Running;
            phase.started_ms = Some(Timestamp::now().unix_millis());
            state.phases[name as usize] = phase;
            state.paused = false;
            store
                .save(state, true)
                .map_err(io_error("start package phase"))?;
            self.out
                .stderr(format!("unreal-package: starting {}\n", name.as_str()));
            let request = self.request(&state.recipe, name, false);
            let phase = state.phase_mut(name);
            let error = match gate::run_gated(&request, &opts, self.out, self.stop) {
                Ok(result) => {
                    phase.status = if result.run.ok {
                        Status::Done
                    } else if result.run.timed_out {
                        Status::PhaseTimeout
                    } else {
                        Status::Failed
                    };
                    if !result.attempts.is_empty() {
                        phase.log = Some(result.run.log);
                        phase.argv = result.run.argv;
                    }
                    phase.exit_code = result.run.exit_code;
                    phase.fail_kind = result.fail_kind;
                    result.error
                }
                Err(Refused(why)) => {
                    phase.status = Status::Failed;
                    phase.fail_kind = Some(FailKind::Build);
                    Some(why)
                }
            };
            phase.ended_ms = Some(Timestamp::now().unix_millis());
            self.out.stdout(format!(
                "{}: {}\n",
                name.as_str(),
                phase_status(phase.status)
            ));
            if let Some(log) = &phase.log {
                self.out.stdout(format!("log: {log}\n"));
            }
            if let Some(error) = &error {
                self.out.stderr(format!("unreal-package: {error}\n"));
            }
            match phase.status {
                Status::Failed => state.next_phase = None,
                Status::PhaseTimeout => state.paused = true,
                Status::Done => state.next_phase = next_after(state, name),
                _ => unreachable!("a phase has finished"),
            }
            store
                .save(state, true)
                .map_err(io_error("save package phase"))?;
            if state.failed() || state.paused || name == Name::Package {
                return Ok(error);
            }
        }
        Ok(None)
    }

    fn request(&self, recipe: &Recipe, name: Name, dry_run: bool) -> Request {
        let flags = &recipe.flags.package_phases;
        let extra = match name {
            Name::Build => flags.build.clone(),
            Name::Cook => flags.cook.clone(),
            Name::Package => flags
                .package
                .iter()
                .map(|arg| arg.replace("{archive}", &recipe.archive_dir.to_string_lossy()))
                .collect(),
            Name::Validate => unreachable!("validation runs inside the adapter"),
        };
        Request {
            kind: Kind::Uat,
            cwd: recipe.cwd.clone(),
            state: self.state_dir.to_owned(),
            engine: Some(recipe.engine.clone()),
            exe: None,
            project: Some(recipe.project.clone()),
            work: WORK.into(),
            timeout: PHASE_LIMIT,
            target: None,
            platform: recipe.platform.clone(),
            config: recipe.config.clone(),
            commandlet: None,
            engine_version: recipe.engine_version.clone(),
            extra,
            dry_run,
            project_run: None,
        }
    }
}

fn next_after(state: &State, name: Name) -> Option<Name> {
    Name::ALL
        .iter()
        .skip(name as usize + 1)
        .copied()
        .find(|&next| state.phase(next).status != Status::Done)
}

fn phase_status(status: Status) -> &'static str {
    match status {
        Status::Pending => "pending",
        Status::Running => "running",
        Status::Done => "done",
        Status::Failed => "failed",
        Status::PhaseTimeout => "phase_timeout",
    }
}

fn reply(
    state: &State,
    dry_run: bool,
    evidence: Option<&Evidence>,
    error: Option<&str>,
    exit_code: i32,
) -> InvokeResult {
    let manifest = (state.finished || evidence.is_some()).then(|| state.manifest_path());
    let fail_kind = if state.restore_blocked() {
        json!("restore_blocked")
    } else if state.phase(Name::Validate).status == Status::Failed {
        json!("validation_failed")
    } else {
        json!(state.phases.iter().find_map(|phase| phase.fail_kind))
    };
    let running = state
        .phases
        .iter()
        .any(|phase| phase.status == Status::Running);
    let mut result = json!({
        "id": state.id,
        "ok": dry_run || (!state.paused && !state.failed() && !running),
        "phases": state.phases,
        "archive_dir": state.recipe.archive_dir,
        "manifest": manifest,
        "fail_kind": fail_kind,
        "paused": state.paused,
        "next_phase": state.next_phase,
        "dry_run": dry_run,
        "evidence": evidence,
    });
    if let Some(swap) = &state.swap {
        result["swap"] = json!(swap);
    }
    if let Some(error) = error {
        result["ok"] = Value::Bool(false);
        result["error"] = Value::String(error.to_owned());
    }
    InvokeResult {
        exit_code,
        result: Some(result),
    }
}

fn dispatch(
    call: &InvokeParams,
    state_dir: &Path,
    out: &Output,
    stop: &AtomicBool,
) -> Result<InvokeResult, Refused> {
    let start = Instant::now();
    let cwd = Path::new(&call.cwd)
        .canonicalize()
        .map_err(io_error("working directory"))?;
    let make_runner = |budget| Runner {
        state_dir,
        out,
        stop,
        deadline: start + Duration::from_secs(budget),
    };
    // Read-only commands and invalid usage must never run swap recovery or mutate disk.
    match call.argv.as_slice() {
        [verb, path] if verb == "compare" => {
            let deadline = start + Duration::from_secs(BUDGET_LIMIT_SECS);
            return compare::invoke(&cwd, state_dir, path, call.dry_run, deadline, out, stop);
        }
        [verb, ..] if verb == "compare" => {
            return Err(Refused("usage: unreal-package compare SPEC".into()));
        }
        [flag] if flag == "--help" || flag == "-h" => {
            out.stdout(USAGE);
            return Ok(InvokeResult {
                exit_code: 0,
                result: Some(json!({ "usage": USAGE })),
            });
        }
        [verb, archive, args @ ..] if matches!(verb.as_str(), "validate" | "verify") => {
            let limit = validate::Limit {
                stop,
                deadline: start + Duration::from_secs(BUDGET_LIMIT_SECS),
            };
            return validate::invoke(&cwd, verb, archive, args, call.dry_run, limit, out);
        }
        [verb, id] if verb == "status" => return make_runner(0).status(id),
        [verb] if verb == "recover" => {
            let recovery = swap::recover(state_dir, &cwd, call.dry_run)
                .map_err(io_error("scan swap journals"))?;
            for entry in &recovery {
                out.stderr(format!("unreal-package: {}\n", entry.message));
            }
            let ok = call.dry_run || !recovery.iter().any(swap::Recovery::blocked);
            Ok(InvokeResult {
                exit_code: i32::from(!ok),
                result: Some(json!({ "ok": ok, "dry_run": call.dry_run, "swaps": recovery })),
            })
        }
        [verb, args @ ..] if verb == "build" => {
            let recovery = swap::recover(state_dir, &cwd, call.dry_run)
                .map_err(io_error("scan swap journals"))?;
            for entry in &recovery {
                out.stderr(format!("unreal-package: {}\n", entry.message));
            }
            let build = Build::parse(args)?;
            make_runner(build.budget.unwrap_or(BUDGET_LIMIT_SECS)).build(build, &cwd, call.dry_run)
        }
        _ => Err(Refused(USAGE.into())),
    }
}

pub fn invoke(
    call: &InvokeParams,
    state_dir: &Path,
    out: &Output,
    stop: &AtomicBool,
) -> InvokeResult {
    match dispatch(call, state_dir, out, stop) {
        Ok(result) => result,
        Err(Refused(error)) => {
            out.stderr(format!("unreal-package: {error}\n"));
            InvokeResult {
                exit_code: 2,
                result: Some(json!({ "ok": false, "error": error })),
            }
        }
    }
}
