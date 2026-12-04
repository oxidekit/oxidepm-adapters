use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use oxidepm_adapter_runs::caps::{CapKind, Caps, Ended, MAX_WALL_SECS};
use oxidepm_adapter_runs::line_judge::{self, FailureCode, Row, RowInput, RowVerdict};
use oxidepm_adapter_runs::record::{now_ms, scope_hash, Identity};
use oxidepm_adapter_runs::skeleton::valid_campaign;
use oxidepm_adapter_runs::summary::{write_summary, Summary, SummaryRow, SummaryRowVerdict};
use sha2::{Digest, Sha256};

use crate::backend::{
    ArtifactMount, Backend, Budget, Capabilities, Container, CreateRequest, Owner,
};
use crate::plan::{Cell, Command, Plan};
use crate::report::{
    CellResult, CellVerdict, Cleanup, Report, StepOutcome, StepResult, SummaryEvidence,
};

const SETUP_TIMEOUT: Duration = Duration::from_secs(15);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_LOG_BYTES: usize = 1024 * 1024;

pub struct RunOptions<'a> {
    /// A unique ID among runs that share the backend. It is also the evidence directory name.
    pub run_id: &'a str,
    /// A caller-controlled directory where the run can create new private evidence.
    pub evidence_root: &'a Path,
    pub stop: &'a AtomicBool,
    /// Overall work deadline, up to 3500 seconds. Cleanup has its own deadline.
    pub wall_timeout: Duration,
}

impl Plan {
    pub fn run(
        &self,
        backend: Option<&dyn Backend>,
        options: RunOptions<'_>,
    ) -> io::Result<Report> {
        if !valid_campaign(options.run_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid run id",
            ));
        }
        if options.wall_timeout.is_zero()
            || options.wall_timeout > Duration::from_secs(MAX_WALL_SECS)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "wall_timeout must be positive and at most 3500 seconds",
            ));
        }
        self.check_artifacts()?;
        let dir = Evidence::create(options.evidence_root, options.run_id)?;
        let budget = Budget {
            deadline: Instant::now() + options.wall_timeout,
            stop: Some(options.stop),
        };
        let cells = match backend {
            Some(backend) => match probe(backend, &budget) {
                Ok(capabilities) => {
                    let mounts: Vec<_> = self
                        .mounts
                        .iter()
                        .map(|mount| ArtifactMount {
                            source: &mount.source,
                            target: mount.target,
                            read_only: true,
                        })
                        .collect();
                    let run = Run {
                        plan: self,
                        backend,
                        capabilities,
                        claimed: Mutex::new(Vec::new()),
                        budget,
                        id: options.run_id,
                        dir: &dir,
                        mounts: &mounts,
                    };
                    run.cells()?
                }
                Err(error) => self.unavailable(&bounded(&error)),
            },
            None => self.unavailable("no backend was supplied"),
        };
        let identity = Identity {
            run_id: options.run_id.into(),
            verb: "matrix.smoke".into(),
            campaign: self.name.clone(),
            scope_hash: scope_hash(
                "matrix.smoke",
                &self.name,
                &self.root,
                std::slice::from_ref(&self.spec_hash),
            ),
            source_id: None,
            tree_hash: None,
            caps: Caps {
                wall_secs: options.wall_timeout.as_secs()
                    + u64::from(options.wall_timeout.subsec_nanos() > 0),
                money: None,
            },
        };
        dir.finish(self, &identity, cells)
    }

    fn unavailable(&self, reason: &str) -> Vec<CellResult> {
        self.cells
            .iter()
            .map(|cell| cell_result(self, cell, Some(reason.into())))
            .collect()
    }
}

fn probe(backend: &dyn Backend, run: &Budget<'_>) -> io::Result<Capabilities> {
    let budget = within(run, SETUP_TIMEOUT);
    budget.check()?;
    let capabilities = backend.capabilities(&budget)?;
    budget.check()?;
    Ok(capabilities)
}

fn within<'a>(run: &Budget<'a>, timeout: Duration) -> Budget<'a> {
    Budget {
        deadline: run.deadline.min(Instant::now() + timeout),
        stop: run.stop,
    }
}

fn cell_result(plan: &Plan, cell: &Cell, reason: Option<String>) -> CellResult {
    CellResult {
        id: cell.id.clone(),
        architecture: cell.arch,
        execution: None,
        container_id: None,
        verdict: CellVerdict::NotRun,
        reason,
        steps: plan
            .commands
            .iter()
            .map(|command| StepResult {
                step: command.step,
                outcome: None,
            })
            .collect(),
        cleanup: Cleanup::NotCreated,
    }
}

struct Run<'a> {
    plan: &'a Plan,
    backend: &'a dyn Backend,
    capabilities: Capabilities,
    claimed: Mutex<Vec<String>>,
    budget: Budget<'a>,
    id: &'a str,
    dir: &'a Evidence,
    mounts: &'a [ArtifactMount<'a>],
}

impl Run<'_> {
    fn cells(&self) -> io::Result<Vec<CellResult>> {
        let next = AtomicUsize::new(0);
        thread::scope(|scope| {
            let workers: Vec<_> = (0..self.plan.parallel.min(self.plan.cells.len()))
                .map(|_| {
                    scope.spawn(|| {
                        let mut completed = Vec::new();
                        loop {
                            let index = next.fetch_add(1, Ordering::Relaxed);
                            let Some(cell) = self.plan.cells.get(index) else {
                                break;
                            };
                            completed.push((index, self.cell(cell)?));
                        }
                        Ok::<_, io::Error>(completed)
                    })
                })
                .collect();
            let results: Vec<_> = workers
                .into_iter()
                .map(|worker| {
                    worker
                        .join()
                        .map_err(|_| io::Error::other("matrix worker panicked"))?
                })
                .collect();
            let mut completed = Vec::with_capacity(self.plan.cells.len());
            for result in results {
                completed.extend(result?);
            }
            completed.sort_unstable_by_key(|(index, _)| *index);
            Ok(completed.into_iter().map(|(_, cell)| cell).collect())
        })
    }

    fn cell(&self, cell: &Cell) -> io::Result<CellResult> {
        let mut result = cell_result(self.plan, cell, None);
        if let Err(error) = self.budget.check() {
            result.reason = Some(bounded(&error));
            return Ok(result);
        }
        let Some(execution) = self.capabilities.execution(cell.arch) else {
            result.reason = Some("the backend did not verify this architecture".into());
            return Ok(result);
        };
        result.execution = Some(execution);
        result.verdict = CellVerdict::Fail;
        let create_budget = within(&self.budget, SETUP_TIMEOUT);
        let container = match self.create(cell, &create_budget) {
            Ok(container) => container,
            Err(error) => {
                result.reason = Some(format!("create: {}", bounded(&error)));
                return Ok(result);
            }
        };
        result.container_id = Some(container.id().into());
        let mut owned = Owned {
            backend: self.backend,
            container,
            remove_pending: true,
        };
        let started = create_budget
            .check()
            .and_then(|()| self.start(&owned.container));
        match started {
            Ok(()) => {
                if self.steps(&owned.container, &mut result.steps)? {
                    result.verdict = CellVerdict::Pass;
                }
            }
            Err(error) => result.reason = Some(format!("start container: {}", bounded(&error))),
        }
        result.cleanup = match owned.remove() {
            Ok(()) => Cleanup::Removed,
            Err(error) => {
                result.verdict = CellVerdict::Fail;
                Cleanup::Failed {
                    reason: bounded(&error),
                }
            }
        };
        Ok(result)
    }

    fn create<'a>(&'a self, cell: &'a Cell, budget: &Budget<'_>) -> io::Result<Container<'a>> {
        budget.check()?;
        let owner = Owner {
            run_id: self.id,
            cell_id: &cell.id,
        };
        let request = CreateRequest {
            owner,
            image: &cell.image,
            architecture: cell.arch,
            network: cell.network,
            mounts: self.mounts,
        };
        let id = self.backend.create(&request, budget)?;
        if !((12..=64).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        {
            return Err(io::Error::other(
                "the backend returned an invalid container id",
            ));
        }
        let mut claimed = self.claimed.lock().unwrap();
        if claimed
            .iter()
            .any(|seen| seen.starts_with(&id) || id.starts_with(seen.as_str()))
        {
            return Err(io::Error::other(
                "the backend returned an already claimed container id",
            ));
        }
        claimed.push(id.clone());
        Ok(Container { id, owner })
    }

    fn start(&self, container: &Container<'_>) -> io::Result<()> {
        let budget = within(&self.budget, SETUP_TIMEOUT);
        budget.check()?;
        self.backend.start(container, &budget)?;
        budget.check()
    }

    fn steps(&self, container: &Container<'_>, results: &mut [StepResult]) -> io::Result<bool> {
        for (command, result) in self.plan.commands.iter().zip(results) {
            let outcome = self.step(container, command)?;
            let passed = outcome.evidence.verdict == SummaryRowVerdict::Pass;
            result.outcome = Some(outcome);
            if !passed {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn step(&self, container: &Container<'_>, command: &Command) -> io::Result<StepOutcome> {
        let budget = within(&self.budget, Duration::from_secs(command.timeout_secs));
        let mut log = Log::default();
        let output = budget.check().and_then(|()| {
            let output = self
                .backend
                .exec(container, &command.argv, &mut log, &budget);
            budget.check()?;
            output
        });
        let exit = match &output {
            Ok(exit) => *exit,
            Err(error) if error.kind() == io::ErrorKind::TimedOut => Ended::Capped(CapKind::Wall),
            Err(_) => Ended::Aborted,
        };
        let row_id = format!("{}.{}", container.owner.cell_id, command.step.as_str());
        let file = format!("{row_id}.log");
        let log_path = self.dir.write(&file, &log.bytes)?;
        let mut row = Row::new(&row_id);
        row.pass = Some(command.pass.clone());
        let verdict = if log.overflow {
            RowVerdict::Fail {
                code: FailureCode::Capped,
                text: "the step log exceeded 1 MiB".into(),
            }
        } else {
            let verdict = line_judge::judge_row(&row, &RowInput { exit, log_path });
            match (verdict, output) {
                (RowVerdict::Fail { code, .. }, Err(error)) => RowVerdict::Fail {
                    code,
                    text: bounded(&error),
                },
                (verdict, _) => verdict,
            }
        };
        let evidence = summary_row(row_id, container.owner.cell_id, &verdict, file, &log.bytes);
        Ok(StepOutcome {
            exit: exit.into(),
            evidence,
        })
    }
}

struct Owned<'a> {
    backend: &'a dyn Backend,
    container: Container<'a>,
    remove_pending: bool,
}

impl Owned<'_> {
    fn remove(&mut self) -> io::Result<()> {
        if std::mem::take(&mut self.remove_pending) {
            let budget = Budget {
                deadline: Instant::now() + CLEANUP_TIMEOUT,
                stop: None,
            };
            self.backend.stop_and_remove(&self.container, &budget)?;
            budget.check()?;
        }
        Ok(())
    }
}

impl Drop for Owned<'_> {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

#[derive(Default)]
struct Log {
    bytes: Vec<u8>,
    overflow: bool,
}

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let room = MAX_LOG_BYTES - self.bytes.len();
        if bytes.len() > room {
            self.overflow = true;
            if room == 0 {
                return Err(io::Error::other("the step log exceeded 1 MiB"));
            }
        }
        let len = bytes.len().min(room);
        self.bytes.extend_from_slice(&bytes[..len]);
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn bounded(error: &io::Error) -> String {
    error
        .to_string()
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(ch, '\u{2028}' | '\u{2029}'))
        .take(160)
        .collect()
}

fn summary_row(
    id: String,
    cell_id: &str,
    verdict: &RowVerdict,
    log: String,
    bytes: &[u8],
) -> SummaryRow {
    let mut row = SummaryRow::new(
        id,
        verdict,
        log,
        format!("{:x}", Sha256::digest(bytes)),
        now_ms(),
    );
    row.area = Some(cell_id.into());
    row
}

struct Evidence(PathBuf);

impl Evidence {
    fn create(root: &Path, id: &str) -> io::Result<Self> {
        let root = root.canonicalize()?;
        let dir = root.join(id);
        DirBuilder::new().mode(0o700).create(&dir)?;
        File::open(root)?.sync_all()?;
        Ok(Self(dir))
    }

    fn write(&self, name: &str, bytes: &[u8]) -> io::Result<PathBuf> {
        let path = self.0.join(name);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        Ok(path)
    }

    fn finish(
        &self,
        plan: &Plan,
        identity: &Identity,
        cells: Vec<CellResult>,
    ) -> io::Result<Report> {
        let mut rows = Vec::new();
        let mut covered = Vec::new();
        for cell in &cells {
            rows.extend(
                cell.steps
                    .iter()
                    .filter_map(|step| step.outcome.as_ref())
                    .map(|outcome| outcome.evidence.clone()),
            );
            match cell.verdict {
                CellVerdict::Pass => covered.push(cell.id.clone()),
                CellVerdict::Fail => {
                    if let Some(reason) = &cell.reason {
                        rows.push(self.failure(&cell.id, "setup", reason)?);
                    }
                    if let Cleanup::Failed { reason } = &cell.cleanup {
                        rows.push(self.failure(&cell.id, "cleanup", reason)?);
                    }
                }
                CellVerdict::NotRun => {}
            }
        }
        let declared = plan.cells.iter().map(|cell| cell.id.clone()).collect();
        let summary = Summary::new(identity, rows, declared, covered, now_ms());
        let (file, sha256) = write_summary(&self.0, &summary)?;
        let relative = file.strip_prefix(&self.0).map_err(io::Error::other)?;
        let report = Report {
            run_id: identity.run_id.clone(),
            name: identity.campaign.clone(),
            verdict: summary.verdict,
            cells,
            summary: SummaryEvidence {
                file: relative.to_string_lossy().into_owned(),
                sha256,
            },
            evidence_dir: self.0.clone(),
        };
        self.write(
            "grid.json",
            &serde_json::to_vec_pretty(&report).map_err(io::Error::other)?,
        )?;
        File::open(&self.0)?.sync_all()?;
        Ok(report)
    }

    fn failure(&self, cell_id: &str, phase: &str, reason: &str) -> io::Result<SummaryRow> {
        let id = format!("{cell_id}.{phase}");
        let log = format!("{id}.log");
        self.write(&log, reason.as_bytes())?;
        let verdict = RowVerdict::Fail {
            code: FailureCode::Aborted,
            text: reason.into(),
        };
        Ok(summary_row(id, cell_id, &verdict, log, reason.as_bytes()))
    }
}
