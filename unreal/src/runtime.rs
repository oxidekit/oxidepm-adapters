//! The `unreal` runtime: what the daemon runs for an app whose runtime is `unreal`.
//!
//! The daemon runs the steps and the plan itself; this only answers. It reads no file and starts
//! no process, so the engine version comes from the app's `adapters.unreal` options.
//!
//! The app's `command` is the `.uproject` file for `ubt`, `uat` and `editor-cmd`, which run the
//! engine program of that name (it has to be on the search path: `Build.sh`, `RunUAT.sh`,
//! `UnrealEditor-Cmd`) with the standard flags of the engine version. For `game` the command is
//! the packaged game's executable inside the app directory; it needs a build step first
//! (`options.build` is `ubt` or `uat`), which the daemon runs before it starts the game.
//!
//! Options (all optional unless said): `kind` (`ubt`, `uat`, `editor-cmd`, `game`; default
//! `game` when the command is not a `.uproject`, else `uat`), `engine_version` (`5.5`),
//! `target`, `platform` (`Linux`), `config` (`Development`), `commandlet` (needed for
//! `editor-cmd`), `build` (`ubt` or `uat`, for `game`), `work` (a directory inside the app
//! directory, default `.oxidepm/unreal`).

use std::path::{Component, Path};

use oxidepm_adapter_proto::messages::{
    Capture, PlanParams, PlanResult, PrepareParams, PrepareResult, SpecView, Step,
};
use oxidepm_adapter_sdk::{Refusal, RuntimeProvider};
use serde_json::Value;

use crate::flags::{flags_for, Kind, Values};

pub struct Unreal;

/// How long one step may take; the daemon holds the step to its own cap as well.
const STEP_SECS: u64 = 3600;

const UBT: &str = "Build.sh";
const UAT: &str = "RunUAT.sh";
const EDITOR_CMD: &str = "UnrealEditor-Cmd";

fn text<'a>(spec: &'a SpecView, key: &str) -> Result<Option<&'a str>, Refusal> {
    match spec.options.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.is_empty() && !s.contains('\0') => Ok(Some(s)),
        Some(_) => Err(Refusal::new(format!(
            "option {key} of the unreal runtime must be a non-empty text"
        ))),
    }
}

fn is_project(command: &str) -> bool {
    command.ends_with(".uproject")
}

fn kind_of(spec: &SpecView) -> Result<Kind, Refusal> {
    match text(spec, "kind")? {
        Some(name) => Kind::parse(name).ok_or_else(|| {
            Refusal::new(format!(
                "kind {name:?} is not one of ubt, uat, editor-cmd, game"
            ))
        }),
        None if is_project(spec.command.trim()) => Ok(Kind::Uat),
        None => Ok(Kind::Game),
    }
}

/// A path under the app directory, from text that may be relative. No `..`, nothing outside.
fn under_cwd(spec: &SpecView, path: &str, what: &str) -> Result<String, Refusal> {
    let p = Path::new(path);
    if p.components().any(|c| c == Component::ParentDir) {
        return Err(Refusal::new(format!("{what} {path:?} must not contain '..'")));
    }
    let full = if p.is_absolute() {
        p.to_path_buf()
    } else {
        Path::new(&spec.cwd).join(p)
    };
    if !full.starts_with(&spec.cwd) {
        return Err(Refusal::new(format!(
            "{what} {path:?} is outside the app directory"
        )));
    }
    Ok(full.to_string_lossy().to_string())
}

struct Job {
    kind: Kind,
    program: &'static str,
    args: Vec<String>,
    notes: Vec<String>,
}

/// The program and arguments of `kind` for this app.
fn job(spec: &SpecView, kind: Kind) -> Result<Job, Refusal> {
    let work = under_cwd(spec, text(spec, "work")?.unwrap_or(".oxidepm/unreal"), "work")?;
    let platform = text(spec, "platform")?.unwrap_or("Linux");
    let config = text(spec, "config")?.unwrap_or("Development");
    let command = spec.command.trim();
    let project = if is_project(command) {
        under_cwd(spec, command, "project")?
    } else if kind == Kind::Game {
        String::new()
    } else {
        return Err(Refusal::new(format!(
            "{command:?} is not a .uproject file (the command of a {} app is the project)",
            kind.name()
        )));
    };
    let stamp = "run";
    let values = Values {
        project: project.clone(),
        log: format!("{work}/logs/{}-{stamp}-engine.log", kind.name()),
        work: work.clone(),
        platform: platform.to_string(),
        config: config.to_string(),
    };
    let version = text(spec, "engine_version")?;
    let flags = flags_for(kind, version, &values);
    let mut notes = Vec::new();
    if let Some(w) = flags.warning {
        if kind != Kind::Game || version.is_some() {
            notes.push(w);
        }
    }
    let mut args = Vec::new();
    let program = match kind {
        Kind::Ubt => {
            let target = match text(spec, "target")? {
                Some(t) => t.to_string(),
                None => Path::new(&project)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string(),
            };
            args.extend([target, platform.to_string(), config.to_string()]);
            UBT
        }
        Kind::Uat => UAT,
        Kind::EditorCmd => EDITOR_CMD,
        Kind::Game => "",
    };
    args.extend(flags.args);
    if kind == Kind::EditorCmd {
        let commandlet = text(spec, "commandlet")?
            .ok_or_else(|| Refusal::new("an editor-cmd app needs the option commandlet"))?;
        args.push(format!("-run={commandlet}"));
    }
    args.extend(spec.args.iter().cloned());
    Ok(Job {
        kind,
        program,
        args,
        notes,
    })
}

fn step(id: &str, program: &str, args: Vec<String>, description: String) -> Step {
    let mut argv = vec![program.to_string()];
    argv.extend(args);
    Step {
        id: id.to_string(),
        argv,
        cwd: None,
        env_add: Default::default(),
        timeout_secs: STEP_SECS,
        capture: Capture::None,
        capture_max: None,
        optional: false,
        description,
    }
}

impl RuntimeProvider for Unreal {
    fn prepare(&self, params: &PrepareParams) -> Result<PrepareResult, Refusal> {
        let spec = &params.spec;
        if spec.runtime != "unreal" {
            return Err(Refusal::new(format!(
                "runtime-unreal does not provide the runtime '{}'",
                spec.runtime
            )));
        }
        let kind = kind_of(spec)?;
        if kind != Kind::Game {
            // The program itself is the app: nothing to build first.
            let job = job(spec, kind)?;
            return Ok(PrepareResult {
                steps: Vec::new(),
                notes: job.notes,
            });
        }
        let build = text(spec, "build")?.ok_or_else(|| {
            Refusal::new("a game app needs the option build (ubt or uat): the daemon only starts a game that a build step made")
        })?;
        let build_kind = match Kind::parse(build) {
            Some(k @ (Kind::Ubt | Kind::Uat)) => k,
            _ => {
                return Err(Refusal::new(format!(
                    "build {build:?} is not ubt or uat"
                )))
            }
        };
        // The build runs the engine program on the project named by the option `project`.
        let project = text(spec, "project")?
            .ok_or_else(|| Refusal::new("a game app needs the option project (the .uproject to build)"))?;
        let mut build_spec = spec.clone();
        build_spec.command = project.to_string();
        build_spec.args = Vec::new();
        let job = job(&build_spec, build_kind)?;
        let mut notes = job.notes.clone();
        notes.push(format!("builds with {}", job.program));
        Ok(PrepareResult {
            steps: vec![step(
                "build",
                job.program,
                job.args,
                format!("{} build of {project}", build_kind.name()),
            )],
            notes,
        })
    }

    fn plan(&self, params: &PlanParams) -> Result<PlanResult, Refusal> {
        let spec = &params.spec;
        if spec.runtime != "unreal" {
            return Err(Refusal::new(format!(
                "runtime-unreal does not provide the runtime '{}'",
                spec.runtime
            )));
        }
        let kind = kind_of(spec)?;
        let job = job(spec, kind)?;
        if job.kind == Kind::Game {
            let binary = under_cwd(spec, spec.command.trim(), "command")?;
            return Ok(PlanResult {
                program: binary.clone(),
                args: job.args,
                cwd: spec.cwd.clone(),
                extra_env: Default::default(),
                binary_path: Some(binary),
            });
        }
        Ok(PlanResult {
            program: job.program.to_string(),
            args: job.args,
            cwd: spec.cwd.clone(),
            extra_env: Default::default(),
            binary_path: None,
        })
    }
}
