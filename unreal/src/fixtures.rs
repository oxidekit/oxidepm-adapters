//! Execute Unreal proof rows and judge their captured logs with Runs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use oxidepm_adapter_proto::messages::{InvokeParams, InvokeResult};
use oxidepm_adapter_runs::caps::{CapKind, Caps, Ended, MAX_WALL_SECS};
use oxidepm_adapter_runs::exec::Env;
use oxidepm_adapter_runs::line_judge::{FailureCode, RowVerdict};
use oxidepm_adapter_runs::proof::{self, Failure, RowLog};
use oxidepm_adapter_runs::record::{new_run_id, now_ms, scope_hash, Identity};
use oxidepm_adapter_runs::summary::{write_summary, ProofLevel, Summary, SummaryRow};
use oxidepm_adapter_sdk::Output;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use toml::{Table, Value};

use crate::flags::Kind;
use crate::gate::{self, GateOpts};
use crate::run::{self, Refused, Request};
use crate::spec;

const USAGE: &str = "usage: unreal-fixture run SPEC";
const VERB: &str = "unreal-fixture";

#[derive(Deserialize)]
struct Header {
    name: String,
    source: Option<String>,
    tree: Option<String>,
    #[serde(default)]
    profile: Vec<Profile>,
}

#[derive(Deserialize)]
struct Row {
    id: String,
    dir: Option<PathBuf>,
    timeout_secs: u64,
    #[serde(default)]
    argv: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    profile: Vec<String>,
}

#[derive(Deserialize)]
struct Profile {
    name: String,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    extra_argv: Vec<String>,
}

#[derive(Deserialize)]
#[serde(tag = "unreal", rename_all = "kebab-case", deny_unknown_fields)]
enum UnrealRow {
    Game {
        exe: PathBuf,
    },
    EditorCmd {
        engine: PathBuf,
        project: PathBuf,
        commandlet: String,
    },
}

struct Planned {
    id: String,
    profile: Option<String>,
    request: Request,
}

impl Planned {
    fn label(&self) -> String {
        match &self.profile {
            Some(profile) => format!("{}@{profile}", self.id),
            None => self.id.clone(),
        }
    }
}

struct Plan {
    proof: proof::Spec,
    identity: Identity,
    runs: Vec<Planned>,
}

impl Plan {
    fn load(cwd: &Path, state: &Path, path: &str) -> Result<Self, Refused> {
        let (mut document, source) = spec::read::<Table>(cwd, path)?;
        let header: Header = document.clone().try_into().map_err(spec::toml_error)?;
        let tables = document
            .get_mut("rows")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| Refused("the spec needs a rows array".into()))?;
        let mut rows = Vec::new();
        for table in tables {
            let table = table
                .as_table_mut()
                .ok_or_else(|| Refused("a row must be a table".into()))?;
            let mapping: Table = ["unreal", "exe", "engine", "project", "commandlet"]
                .into_iter()
                .filter_map(|key| table.remove(key).map(|value| (key.to_owned(), value)))
                .collect();
            let row: Row = table.clone().try_into().map_err(spec::toml_error)?;
            let unreal: UnrealRow = mapping.try_into().map_err(|e: toml::de::Error| {
                Refused(format!("row {}: {}", row.id, e.message()))
            })?;

            // Runs validates the common spec and judges logs. It requires a program token.
            // The Unreal mapping owns all program resolution and execution.
            let argv = std::iter::once(Value::String("true".into()))
                .chain(row.argv.iter().cloned().map(Value::String))
                .collect();
            table.insert("argv".into(), Value::Array(argv));
            rows.push((row, unreal));
        }
        let common = toml::to_string(&document).map_err(|e| Refused(format!("proof spec: {e}")))?;
        let proof = proof::Spec::parse(common.as_bytes(), cwd)
            .map_err(|e| Refused(format!("proof spec: {e}")))?;

        // The common parser checks the merged environment. Check each declaration as
        // well, including unused profiles and row settings that a profile overrides.
        for profile in &header.profile {
            check_env(&profile.env, cwd)
                .map_err(|Refused(e)| Refused(format!("profile {}: {e}", profile.name)))?;
            spec::check_extra(&profile.extra_argv)?;
        }
        let identity = Identity {
            run_id: new_run_id(),
            verb: VERB.into(),
            scope_hash: scope_hash(VERB, &header.name, cwd, &[source]),
            campaign: header.name,
            source_id: header.source,
            tree_hash: header.tree,
            caps: Caps::new(Some(MAX_WALL_SECS), None).map_err(Refused)?,
        };
        let work = Path::new(".oxidepm/unreal/fixtures").join(&identity.run_id);
        let profiles: BTreeMap<_, _> = header
            .profile
            .iter()
            .map(|p| (p.name.as_str(), p))
            .collect();
        let mut runs = Vec::new();
        for (row, unreal) in rows {
            check_env(&row.env, cwd)
                .map_err(|Refused(e)| Refused(format!("row {}: {e}", row.id)))?;
            spec::check_extra(&row.argv)?;
            let selections: Vec<_> = if row.profile.is_empty() {
                vec![None]
            } else {
                row.profile
                    .iter()
                    .map(|name| Some(profiles[name.as_str()]))
                    .collect()
            };
            let mut request = unreal
                .request(cwd, state, work.clone())
                .map_err(|Refused(e)| Refused(format!("row {}: {e}", row.id)))?;
            request.timeout = Duration::from_secs(row.timeout_secs);
            request.extra = row.argv;
            for profile in selections {
                let mut request = request.clone();
                request.work = work.join(runs.len().to_string());
                let project_run = request.project_run.as_mut().expect("project request");
                project_run.env.clone_from(&row.env);
                if let Some(dir) = &row.dir {
                    project_run.dir.clone_from(dir);
                }
                if let Some(profile) = profile {
                    project_run.env.extend(profile.env.clone());
                    request.extra.extend(profile.extra_argv.iter().cloned());
                }
                let planned = Planned {
                    id: row.id.clone(),
                    profile: profile.map(|p| p.name.clone()),
                    request,
                };
                // Full runner validation precedes every launch, including other rows.
                run::run(&planned.request, &AtomicBool::new(false))
                    .map_err(|Refused(e)| Refused(format!("{}: {e}", planned.label())))?;
                runs.push(planned);
            }
        }
        Ok(Self {
            proof,
            identity,
            runs,
        })
    }

    fn preview(&self, out: &Output) -> InvokeResult {
        out.stdout(format!(
            "dry run: would run {} Unreal fixtures for {}\n",
            self.runs.len(),
            self.identity.campaign
        ));
        let rows: Vec<_> = self.runs.iter().map(|planned| json!({
            "id": planned.id, "profile": planned.profile, "kind": planned.request.kind.name(),
            "timeout_secs": planned.request.timeout.as_secs(),
        })).collect();
        InvokeResult {
            exit_code: 0,
            result: Some(json!({ "dry_run": true, "name": self.identity.campaign, "rows": rows })),
        }
    }

    fn execute(
        self,
        state: &Path,
        deadline: Instant,
        out: &Output,
        stop: &AtomicBool,
    ) -> Result<InvokeResult, Refused> {
        let mut logs = Vec::new();
        let mut evidence = Vec::new();
        for mut planned in self.runs {
            let observed = observe(&mut planned.request, deadline, out, stop);
            if let Some(exit) = observed.exit {
                logs.push(RowLog {
                    id: planned.id.clone(),
                    profile: planned.profile.clone(),
                    exit,
                    log_path: if observed.complete {
                        observed.path.clone()
                    } else {
                        PathBuf::new()
                    },
                });
            }
            evidence.push((planned.label(), observed, now_ms()));
        }
        let mut proof = proof::evaluate(&self.proof, &logs);
        let mut rows = Vec::new();
        for (row, (label, observed, ended_ms)) in proof.rows.iter_mut().zip(evidence) {
            if let Some(issue) = observed.issue {
                row.failures.insert(
                    0,
                    Failure {
                        code: FailureCode::CheckFailed,
                        expect_id: None,
                        pattern_index: None,
                        text: issue,
                    },
                );
            }
            let verdict = match row.failures.first() {
                None => RowVerdict::Pass,
                Some(failure) => RowVerdict::Fail {
                    code: failure.code,
                    text: failure.text.clone(),
                },
            };
            for failure in &row.failures {
                out.stdout(format!("{label}: {}\n", failure.text));
            }
            let mut summary = SummaryRow::new(
                label,
                &verdict,
                observed.path.display().to_string(),
                observed
                    .sha256
                    .unwrap_or_else(|| format!("{:x}", Sha256::digest([]))),
                ended_ms,
            );
            if verdict == RowVerdict::Pass {
                summary.text = "the proof expectations passed".into();
            }
            rows.push(summary);
        }
        let mut summary = Summary::new(&self.identity, rows, vec![], vec![], now_ms());
        summary.proof_level = Some(ProofLevel::BotProven);
        let (path, digest) = write_summary(state, &summary)
            .map_err(|e| Refused(format!("save fixture summary: {e}")))?;
        let passed = proof.rows.iter().all(|row| row.failures.is_empty());
        out.stdout(format!(
            "fixture {} {} (bot-proven)\nsummary: {}\n",
            self.identity.campaign,
            if passed { "PASS" } else { "FAIL" },
            path.display(),
        ));
        Ok(InvokeResult {
            exit_code: i32::from(!passed),
            result: Some(json!({
                "run_id": summary.run_id,
                "name": summary.campaign,
                "proof_level": summary.proof_level,
                "verdict": summary.verdict,
                "rows": proof.rows,
                "summary": path,
                "summary_sha256": digest,
            })),
        })
    }
}

impl UnrealRow {
    fn request(&self, cwd: &Path, state: &Path, work: PathBuf) -> Result<Request, Refused> {
        match self {
            Self::Game { exe } => {
                let mut req = Request::project_run(Kind::Game, cwd, state, work);
                req.exe = Some(run::canonical_inside(cwd, exe, "executable")?);
                Ok(req)
            }
            Self::EditorCmd {
                engine,
                project,
                commandlet,
            } => {
                if !engine.is_absolute() {
                    return Err(Refused("engine must be an absolute path".into()));
                }
                if commandlet.is_empty()
                    || !commandlet
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))
                {
                    return Err(Refused(
                        "commandlet must be letters, digits, underscores and dots".into(),
                    ));
                }
                let mut req = Request::project_run(Kind::EditorCmd, cwd, state, work);
                req.engine = Some(
                    engine
                        .canonicalize()
                        .map_err(|e| Refused(format!("engine directory: {e}")))?,
                );
                req.project = Some(crate::package::check_project(cwd, project)?);
                req.commandlet = Some(commandlet.clone());
                Ok(req)
            }
        }
    }
}

fn check_env(env: &BTreeMap<String, String>, cwd: &Path) -> Result<(), Refused> {
    Env::clean(env, cwd, cwd).map_err(Refused)?;
    for name in env.keys() {
        if matches!(
            name.as_str(),
            "BASHOPTS"
                | "CDPATH"
                | "ENV"
                | "GCONV_PATH"
                | "GLOBIGNORE"
                | "GLIBC_TUNABLES"
                | "IFS"
                | "PS4"
                | "SHELLOPTS"
                | "TEMP"
                | "TMP"
                | "ZDOTDIR"
        ) || [
            "BASH_", "COMPLUS_", "CORECLR_", "DOTNET_", "MONO_", "PERL", "PYTHON", "XDG_",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
        {
            return Err(Refused(format!(
                "environment variable {name:?} is not allowed"
            )));
        }
    }
    Ok(())
}

#[derive(Default)]
struct Observed {
    exit: Option<Ended>,
    path: PathBuf,
    sha256: Option<String>,
    complete: bool,
    issue: Option<String>,
}

fn observe(req: &mut Request, deadline: Instant, out: &Output, stop: &AtomicBool) -> Observed {
    let now = Instant::now();
    let until = deadline.min(now + req.timeout);
    req.timeout = until.saturating_duration_since(now);
    let exit = if stop.load(Ordering::Relaxed) {
        Some(Ended::Aborted)
    } else if req.timeout.is_zero() {
        Some(Ended::Capped(CapKind::Wall))
    } else {
        None
    };
    if exit.is_some() {
        return Observed {
            exit,
            ..Observed::default()
        };
    }
    req.project_run.as_mut().expect("project request").deadline = Some(until);
    req.dry_run = false;
    let outcome = if req.kind == Kind::Game {
        run::run(req, stop).map(gate::GatedResult::from)
    } else {
        gate::run_gated(req, &GateOpts::until(until), out, stop)
    };
    let result = match outcome {
        Ok(result) => result,
        Err(Refused(issue)) => {
            return Observed {
                issue: Some(issue),
                ..Observed::default()
            }
        }
    };
    let run = result.run;
    let exit = if run.timed_out {
        Some(Ended::Capped(CapKind::Wall))
    } else if run.stopped
        || (run.exit_code.is_none() && run.signal.is_none() && stop.load(Ordering::Relaxed))
    {
        Some(Ended::Aborted)
    } else {
        run.exit_code
            .map(Ended::Exited)
            .or_else(|| run.signal.map(Ended::Signaled))
    };
    Observed {
        exit,
        path: if run.log_sha256.is_some() {
            run.log.into()
        } else {
            PathBuf::new()
        },
        sha256: run.log_sha256,
        complete: run.log_complete,
        issue: result
            .error
            .filter(|_| matches!(exit, None | Some(Ended::Exited(0)))),
    }
}

pub fn invoke(call: &InvokeParams, state: &Path, out: &Output, stop: &AtomicBool) -> InvokeResult {
    let deadline = Instant::now() + Duration::from_secs(MAX_WALL_SECS);
    let result = match call.argv.as_slice() {
        [flag] if flag == "--help" || flag == "-h" => {
            out.stdout(USAGE);
            return InvokeResult {
                exit_code: 0,
                result: Some(json!({ "usage": USAGE })),
            };
        }
        [verb, path] if verb == "run" => Path::new(&call.cwd)
            .canonicalize()
            .map_err(|e| Refused(format!("project directory: {e}")))
            .and_then(|cwd| Plan::load(&cwd, state, path))
            .and_then(|plan| {
                if call.dry_run {
                    Ok(plan.preview(out))
                } else {
                    plan.execute(state, deadline, out, stop)
                }
            }),
        _ => Err(Refused(USAGE.into())),
    };
    result.unwrap_or_else(|Refused(error)| {
        out.stderr(format!("{VERB}: {error}\n"));
        InvokeResult {
            exit_code: 2,
            result: Some(json!({ "ok": false, "error": error })),
        }
    })
}
