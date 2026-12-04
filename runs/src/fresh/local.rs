use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::{self, BufRead, BufReader};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use oxidepm_adapter_runs_kit::safe_rm::remove_tree;
use serde_json::json;

use super::{
    git::Git,
    scan,
    spec::{Spec, Step},
};
use crate::caps::{CapKind, Caps, Ended, MAX_WALL_SECS};
use crate::exec::{self, Env};
use crate::files::{open_private, private_dir, write_new_private};
use crate::line_judge::{judge_row, FailureCode, RowInput, RowVerdict};
use crate::record::{new_run_id, now_ms, scope_hash, Identity, State, Store};
use crate::skeleton::lock_campaign;
use crate::spec::work_dir;
use crate::summary::{clean_text, write_summary, Summary, SummaryRow, SummaryVerdict};
use crate::verbs::{log_sha256, Reply};
use crate::STOPPING;

const VERB: &str = "runs-fresh";
const STALE: Duration = Duration::from_secs(3600);

pub(super) fn run(
    state: &Path,
    cwd: &Path,
    spec: Spec,
    program: &Path,
    keep: bool,
) -> io::Result<Reply> {
    let state = state.canonicalize()?;
    let store = Store::open(&state)?;
    let base = store.dir().join("fresh");
    private_dir(&base)?;
    sweep(&base)?;
    let _campaign = lock_campaign(&store, &spec.name)?
        .ok_or_else(|| io::Error::other("this fresh-clone name has an active run"))?;
    private_dir(&store.dir().join("logs"))?;

    let run_id = new_run_id();
    let dir = base.join(&run_id);
    let mut scope = vec![
        spec.source.to_string_lossy().into_owned(),
        spec.commit.as_deref().unwrap_or("HEAD").into(),
        spec.spec_sha256.clone(),
    ];
    if let Some(patterns) = &spec.scan {
        scope.extend(patterns.iter().map(|pattern| pattern.as_str().to_owned()));
    }
    let mut result = Local {
        state: &state,
        dir,
        identity: Identity {
            run_id,
            verb: VERB.into(),
            campaign: spec.name.clone(),
            scope_hash: scope_hash(VERB, &spec.name, &cwd.canonicalize()?, &scope),
            source_id: None,
            tree_hash: None,
            caps: Caps::new(Some(MAX_WALL_SECS), None).map_err(io::Error::other)?,
        },
        started: Instant::now(),
        rows: Vec::new(),
        hits: Vec::new(),
        dirty: Vec::new(),
    };
    DirBuilder::new().mode(0o700).create(&result.dir)?;
    // Once the run directory exists, every return path attempts its cleanup.
    let checked = (|| {
        if keep {
            write_new_private(&result.dir.join("keep"), b"keep\n")?;
        }
        let active = active_file(&result.dir, true)?;
        active.lock()?;
        result.check(&store, &spec, program)
    })();
    let cleanup = if keep {
        Ok(())
    } else {
        remove_tree(&result.dir, &base).map(|_| ())
    };
    if let Err(error) = checked {
        if keep {
            return Err(io::Error::new(
                error.kind(),
                format!("{error}\nkept clone work at {}", result.dir.display()),
            ));
        }
        if let Err(cleanup) = cleanup {
            return Err(io::Error::other(format!(
                "{error}. Could not remove the run directory: {cleanup}"
            )));
        }
        return Err(error);
    }
    if let Err(error) = cleanup {
        result.check_row(
            "cleanup",
            Some(FailureCode::CleanupFailed),
            &format!("could not remove the run directory: {error}"),
        )?;
    }
    result.publish(&store, keep)
}

struct Local<'a> {
    state: &'a Path,
    dir: PathBuf,
    identity: Identity,
    started: Instant,
    rows: Vec<SummaryRow>,
    hits: Vec<String>,
    dirty: Vec<String>,
}

impl Local<'_> {
    fn check(&mut self, store: &Store, spec: &Spec, program: &Path) -> io::Result<()> {
        let repo = self.dir.join("repo");
        let home = self.dir.join("home");
        let tmp = self.dir.join("tmp");
        private_dir(&home)?;
        private_dir(&tmp)?;
        let git = Git {
            program,
            home: &home,
            tmp: &tmp,
            started: self.started,
        };

        let source = git
            .head(&spec.source, spec.commit.as_deref().unwrap_or("HEAD"))
            .and_then(|commit| git.tree(&spec.source, &commit).map(|tree| (commit, tree)));
        let (commit, tree) = match source {
            Ok(source) => source,
            Err(error) => {
                return self.check_row("clone", Some(FailureCode::CloneFailed), &error.to_string())
            }
        };
        self.identity.source_id = Some(commit.clone());
        self.identity.tree_hash = Some(tree.clone());
        store.append(&self.identity, State::Preflight, serde_json::Value::Null)?;
        store.append(&self.identity, State::Running, serde_json::Value::Null)?;

        if let Err(error) = git.clone_repo(&spec.source, &repo, &commit) {
            return self.check_row("clone", Some(FailureCode::CloneFailed), &error.to_string());
        }
        if !matches_tree(&git, &repo, &commit, &tree) {
            return self.check_row(
                "clone",
                Some(FailureCode::TreeMismatch),
                "the clone does not match the source commit and tree",
            );
        }
        self.check_row(
            "clone",
            None,
            "the clone matches the source commit and tree",
        )?;

        for step in &spec.steps {
            if !self.step(step, &repo, &home, &tmp)? {
                return Ok(());
            }
        }
        if !self.status(&repo, &git, &commit, &tree)? {
            return Ok(());
        }

        if let Some(patterns) = &spec.scan {
            let scanned = git
                .tracked(&repo)
                .and_then(|tracked| scan::scan(&repo, tracked, patterns, self.started));
            match scanned {
                Ok(hits) => {
                    self.hits = hits;
                    let code = (!self.hits.is_empty()).then_some(FailureCode::ScanHits);
                    let mut findings = self.hits.join("\n");
                    if !findings.is_empty() {
                        findings.push('\n');
                    }
                    self.check_row_with_log(
                        "scan",
                        code,
                        &format!("{} hits", self.hits.len()),
                        &findings,
                    )?;
                }
                Err(error) => {
                    self.check_row("scan", Some(FailureCode::CheckFailed), &error.to_string())?
                }
            }
        } else {
            self.check_row("scan", None, "scan list omitted")?;
        }
        Ok(())
    }

    fn step(&mut self, step: &Step, repo: &Path, home: &Path, tmp: &Path) -> io::Result<bool> {
        let step_name = &step.judge.id;
        let path = self.log_path(&format!("step-{step_name}"));
        let log = open_private(&path, OpenOptions::new().write(true).create_new(true))?;
        let started = || -> io::Result<Ended> {
            if STOPPING.load(Ordering::Relaxed) {
                return Ok(Ended::Aborted);
            }
            let left = MAX_WALL_SECS.saturating_sub(self.started.elapsed().as_secs());
            if left == 0 {
                return Ok(Ended::Capped(CapKind::Wall));
            }
            let dir = work_dir(step.dir.as_deref(), repo).map_err(io::Error::other)?;
            let program = exec::resolve(&step.argv[0], &dir).map_err(io::Error::other)?;
            let argv: Vec<OsString> = std::iter::once(program.into_os_string())
                .chain(step.argv[1..].iter().map(OsString::from))
                .collect();
            let env = Env::clean(&step.env, home, tmp).map_err(io::Error::other)?;
            let caps =
                Caps::new(Some(step.timeout_secs.min(left)), None).map_err(io::Error::other)?;
            Ok(exec::run_row(&argv, &dir, &env, &caps, &log, |_| Ok(()))?.ended)
        };
        let verdict = match started() {
            Ok(exit) => judge_row(
                &step.judge,
                &RowInput {
                    exit,
                    log_path: path.clone(),
                },
            ),
            Err(error) => RowVerdict::Fail {
                code: FailureCode::CheckFailed,
                text: clean_text(&format!("could not start the smoke step: {error}")),
            },
        };
        self.add_row(step_name, &verdict, &path)?;
        Ok(verdict == RowVerdict::Pass)
    }

    fn status(&mut self, repo: &Path, git: &Git<'_>, commit: &str, tree: &str) -> io::Result<bool> {
        let check = git
            .status(repo)
            .and_then(dirty_paths)
            .map(|paths| (paths, matches_tree(git, repo, commit, tree)));
        match check {
            Err(error) => {
                self.check_row("status", Some(FailureCode::CheckFailed), &error.to_string())?
            }
            Ok((_, false)) => self.check_row(
                "status",
                Some(FailureCode::TreeMismatch),
                "the smoke steps changed the commit or tree",
            )?,
            Ok((paths, true)) if !paths.is_empty() => {
                self.check_row(
                    "status",
                    Some(FailureCode::DirtyAfterSmoke),
                    &format!("dirty after smoke: {}", paths.join(", ")),
                )?;
                self.dirty = paths;
            }
            Ok(_) => {
                self.check_row(
                    "status",
                    None,
                    "the clone is clean and still matches the source tree",
                )?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn check_row(&mut self, id: &str, code: Option<FailureCode>, text: &str) -> io::Result<()> {
        let log = format!("{}\n", clean_text(text));
        self.check_row_with_log(id, code, text, &log)
    }

    fn check_row_with_log(
        &mut self,
        id: &str,
        code: Option<FailureCode>,
        text: &str,
        log: &str,
    ) -> io::Result<()> {
        let path = self.log_path(id);
        let text = clean_text(text);
        write_new_private(&path, log.as_bytes())?;
        let verdict = match code {
            Some(code) => RowVerdict::Fail {
                code,
                text: text.clone(),
            },
            None => RowVerdict::Pass,
        };
        self.add_row(id, &verdict, &path)?;
        if code.is_none() {
            if let Some(row) = self.rows.last_mut() {
                row.text = text;
            }
        }
        Ok(())
    }

    fn add_row(&mut self, id: &str, verdict: &RowVerdict, path: &Path) -> io::Result<()> {
        let relative = path.strip_prefix(self.state).map_err(io::Error::other)?;
        self.rows.push(SummaryRow::new(
            id.into(),
            verdict,
            relative.to_string_lossy().into_owned(),
            log_sha256(path)?,
            now_ms(),
        ));
        Ok(())
    }

    fn log_path(&self, id: &str) -> PathBuf {
        self.state
            .join(format!("runs/logs/{}-{id}.log", self.identity.run_id))
    }

    fn publish(self, store: &Store, keep: bool) -> io::Result<Reply> {
        let summary = Summary::new(&self.identity, self.rows, vec![], vec![], now_ms());
        let pass = summary.verdict == SummaryVerdict::Pass;
        let (file, sha256) = write_summary(store.dir(), &summary)?;
        let file = file.strip_prefix(self.state).map_err(io::Error::other)?;
        let run_dir = self
            .dir
            .strip_prefix(self.state)
            .map_err(io::Error::other)?;
        let mut text = format!(
            "fresh clone {} {}\n",
            self.identity.run_id,
            if pass { "PASS" } else { "FAIL" }
        );
        for row in &summary.rows {
            text.push_str(&format!("{}: {}\n", row.id, row.text));
        }
        for hit in &self.hits {
            text.push_str(hit);
            text.push('\n');
        }
        if keep {
            text.push_str(&format!(
                "kept clone work at {}\n",
                clean_text(&self.dir.to_string_lossy())
            ));
        }
        text.push_str(&format!(
            "{{\"kind\":\"gate\",\"ref\":{},\"checksum\":{}}}\n",
            json!(file),
            json!(sha256)
        ));
        store.append(
            &self.identity,
            if pass { State::Passed } else { State::Failed },
            json!({"summary": file, "summary_sha256": sha256, "run_dir": run_dir, "kept": keep}),
        )?;
        Ok(Reply {
            text,
            exit_code: i32::from(!pass),
            data: json!({
                "run_id": self.identity.run_id,
                "verdict": summary.verdict,
                "summary": file,
                "summary_sha256": sha256,
                "run_dir": run_dir,
                "kept": keep,
                "kept_path": keep.then(|| self.dir.to_string_lossy()),
                "hits": self.hits,
                "dirty_paths": self.dirty,
            }),
        })
    }
}

fn matches_tree(git: &Git<'_>, repo: &Path, commit: &str, tree: &str) -> bool {
    git.head(repo, "HEAD").is_ok_and(|head| head == commit)
        && git.tree(repo, commit).is_ok_and(|actual| actual == tree)
}

fn dirty_paths(output: File) -> io::Result<Vec<String>> {
    let mut paths = Vec::new();
    let mut fields = BufReader::new(output).split(0);
    while paths.len() < 20 {
        let Some(entry) = fields.next().transpose()? else {
            break;
        };
        if entry.len() < 4
            || entry[2] != b' '
            || !entry[..2].iter().all(|byte| b" MTADRCU?!".contains(byte))
        {
            return Err(io::Error::other("git returned an invalid status entry"));
        }
        let path = OsStr::from_bytes(&entry[3..]);
        paths.push(clean_text(&path.to_string_lossy()));
        if entry[..2].iter().any(|byte| matches!(byte, b'R' | b'C')) {
            fields.next().transpose()?;
        }
    }
    Ok(paths)
}

fn active_file(dir: &Path, create: bool) -> io::Result<File> {
    open_private(
        &dir.join("active.lock"),
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .truncate(false),
    )
}

fn sweep(base: &Path) -> io::Result<()> {
    let now = SystemTime::now();
    for entry in fs::read_dir(base)? {
        let entry = entry?;
        if !is_run_name(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !meta.is_dir()
            || !meta
                .modified()
                .ok()
                .and_then(|at| now.duration_since(at).ok())
                .is_some_and(|age| age > STALE)
            || fs::symlink_metadata(path.join("keep")).is_ok()
        {
            continue;
        }
        let _lock = match active_file(&path, false) {
            Ok(lock) => match lock.try_lock() {
                Ok(()) => Some(lock),
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Error(error)) => return Err(error),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        match remove_tree(&path, base) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn is_run_name(name: &OsStr) -> bool {
    let Some((stamp, suffix)) = name.to_str().and_then(|name| name.split_once('-')) else {
        return false;
    };
    stamp.len() == 12
        && suffix.len() == 8
        && stamp.strip_prefix('r').is_some_and(|digits| {
            digits
                .bytes()
                .chain(suffix.bytes())
                .all(|byte| byte.is_ascii_hexdigit())
        })
}
