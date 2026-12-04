use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use oxidepm_adapter_runs::caps::Ended;
use oxidepm_adapter_runs_matrix::{
    Architecture, Backend, Budget, Capabilities, Container, CreateRequest, Execution, Network,
    Plan, Report, RunOptions,
};
use tempfile::TempDir;

pub const SPEC: &str = include_str!("../fixtures/matrix.toml");
pub const FIRST_ID: &str = "0000000000000000000000000000000000000000000000000000000000000001";
pub const UNRELATED_ID: &str = "ffffffffffffffff";

pub struct Project {
    temp: TempDir,
    pub plan: Plan,
    pub stop: AtomicBool,
}

impl Project {
    pub fn new(spec: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join("old.txt"),
            include_bytes!("../fixtures/old.txt"),
        )
        .unwrap();
        fs::write(
            temp.path().join("new.txt"),
            include_bytes!("../fixtures/new.txt"),
        )
        .unwrap();
        fs::write(temp.path().join("matrix.toml"), spec).unwrap();
        let plan = Plan::load(temp.path(), Path::new("matrix.toml")).unwrap();
        Self {
            temp,
            plan,
            stop: AtomicBool::new(false),
        }
    }

    pub fn path(&self) -> &Path {
        self.temp.path()
    }

    pub fn run(&self, backend: Option<&dyn Backend>) -> io::Result<Report> {
        self.run_with_timeout(backend, Duration::from_secs(45))
    }

    pub fn run_with_timeout(
        &self,
        backend: Option<&dyn Backend>,
        wall_timeout: Duration,
    ) -> io::Result<Report> {
        self.plan.run(
            backend,
            RunOptions {
                run_id: "fixture-run",
                evidence_root: self.path(),
                stop: &self.stop,
                wall_timeout,
            },
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Event {
    pub cell: String,
    pub action: &'static str,
    pub id: String,
}

#[derive(Clone, Copy)]
pub enum Fault {
    MissingPass,
    NonzeroExit,
    Hold,
    Flood,
    ReturnId(&'static str),
    Start,
    Remove,
}

type Label = (String, String);

#[derive(Debug)]
pub struct State {
    pub events: Vec<Event>,
    pub active: BTreeMap<String, Label>,
    pub peak: usize,
    next_id: u64,
}

impl State {
    fn event(&mut self, cell: &str, action: &'static str, id: &str) {
        self.events.push(Event {
            cell: cell.into(),
            action,
            id: id.into(),
        });
    }
}

#[derive(Default)]
pub struct Barrier {
    arrived: Mutex<usize>,
    changed: Condvar,
}

impl Barrier {
    pub fn wait_until(&self, count: usize) -> io::Result<()> {
        let (_guard, timeout) = self
            .changed
            .wait_timeout_while(
                self.arrived.lock().unwrap(),
                Duration::from_secs(10),
                |arrived| *arrived < count,
            )
            .unwrap();
        if timeout.timed_out() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "fixture barrier timed out",
            ));
        }
        Ok(())
    }

    fn arrive(&self) {
        *self.arrived.lock().unwrap() += 1;
        self.changed.notify_all();
    }
}

pub struct Fixture {
    pub state: Mutex<State>,
    pub capabilities: Capabilities,
    pub unavailable: bool,
    pub update: bool,
    pub faults: BTreeMap<&'static str, Fault>,
    pub barrier: Barrier,
    pub rendezvous: usize,
}

impl Default for Fixture {
    fn default() -> Self {
        Self {
            state: Mutex::new(State {
                events: Vec::new(),
                active: BTreeMap::from([(
                    UNRELATED_ID.into(),
                    ("another-run".into(), "unrelated".into()),
                )]),
                peak: 0,
                next_id: 0,
            }),
            capabilities: Capabilities {
                x86_64: Some(Execution::Native),
                aarch64: Some(Execution::Emulated),
            },
            unavailable: false,
            update: true,
            faults: BTreeMap::new(),
            barrier: Barrier::default(),
            rendezvous: 0,
        }
    }
}

impl Fixture {
    fn record(&self, container: &Container<'_>, action: &'static str) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        let owner = container.owner();
        state.event(owner.cell_id, action, container.id());
        if !state
            .active
            .get(container.id())
            .is_some_and(|(run, cell)| run == owner.run_id && cell == owner.cell_id)
        {
            return Err(io::Error::other("container owner does not match"));
        }
        match (action, self.faults.get(owner.cell_id)) {
            ("start-container", Some(Fault::Start)) => {
                Err(io::Error::other("fixture start refused"))
            }
            ("remove", Some(Fault::Remove)) => Err(io::Error::other("fixture cleanup refused")),
            ("remove", _) => {
                state.active.remove(container.id());
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

impl Backend for Fixture {
    fn capabilities(&self, budget: &Budget<'_>) -> io::Result<Capabilities> {
        budget.check()?;
        self.state.lock().unwrap().event("", "probe", "");
        if self.unavailable {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "fixture backend missing",
            ));
        }
        Ok(self.capabilities)
    }

    fn create(&self, request: &CreateRequest<'_>, budget: &Budget<'_>) -> io::Result<String> {
        budget.check()?;
        let owner = request.owner;
        assert_eq!(owner.run_id, "fixture-run");
        assert_eq!(request.network, Network::None);
        let (arch, image) = match owner.cell_id {
            "linux-arm" => (Architecture::Aarch64, "local/smoke:fixture"),
            _ => (Architecture::X86_64, "local/smoke@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
        };
        assert_eq!(request.architecture, arch);
        assert_eq!(request.image, image);
        assert_eq!(request.mounts.len(), 1 + usize::from(self.update));
        for (mount, (target, bytes)) in request.mounts.iter().zip([
            ("/artifact", include_bytes!("../fixtures/old.txt")),
            ("/artifact-new", include_bytes!("../fixtures/new.txt")),
        ]) {
            assert!(mount.read_only);
            assert!(mount.source.is_absolute());
            assert_eq!(mount.target, target);
            assert_eq!(fs::read(mount.source).unwrap(), bytes);
        }
        let mut state = self.state.lock().unwrap();
        if let Some(Fault::ReturnId(id)) = self.faults.get(owner.cell_id) {
            state.event(owner.cell_id, "create", id);
            return Ok((*id).into());
        }
        state.next_id += 1;
        let id = format!("{:064x}", state.next_id);
        state.event(owner.cell_id, "create", &id);
        state
            .active
            .insert(id.clone(), (owner.run_id.into(), owner.cell_id.into()));
        state.peak = state.peak.max(state.active.len() - 1);
        Ok(id)
    }

    fn start(&self, container: &Container<'_>, budget: &Budget<'_>) -> io::Result<()> {
        budget.check()?;
        self.record(container, "start-container")
    }

    fn exec(
        &self,
        container: &Container<'_>,
        argv: &[String],
        log: &mut dyn Write,
        budget: &Budget<'_>,
    ) -> io::Result<Ended> {
        budget.check()?;
        assert_eq!(argv[0], "fixture");
        let (action, line, extra) = match argv[1].as_str() {
            "install" => ("install", "installed", Some("/artifact")),
            "start" => ("start", "started", None),
            "health" => ("health", "healthy", None),
            "update" => ("update", "updated", Some("/artifact-new")),
            "uninstall" => ("uninstall", "uninstalled", None),
            other => panic!("unexpected command {other}"),
        };
        assert!(argv[2..].iter().map(String::as_str).eq(extra));
        self.record(container, action)?;
        if action == "install" {
            self.barrier.arrive();
            self.barrier.wait_until(self.rendezvous)?;
            match self.faults.get(container.owner().cell_id) {
                Some(Fault::MissingPass) => {
                    writeln!(log, "still starting")?;
                    return Ok(Ended::Exited(0));
                }
                Some(Fault::NonzeroExit) => {
                    writeln!(log, "{line}")?;
                    return Ok(Ended::Exited(17));
                }
                Some(Fault::Hold) => loop {
                    budget.check()?;
                    std::thread::sleep(Duration::from_millis(5).min(budget.remaining()));
                },
                Some(Fault::Flood) => {
                    writeln!(log, "{line}")?;
                    let data = [b'x'; 16 * 1024];
                    for _ in 0..128 {
                        // Keep sending output even if the sink declines extra bytes.
                        let _ = log.write_all(&data);
                    }
                    return Ok(Ended::Exited(0));
                }
                _ => {}
            }
        }
        writeln!(log, "{line}")?;
        Ok(Ended::Exited(0))
    }

    fn stop_and_remove(&self, container: &Container<'_>, budget: &Budget<'_>) -> io::Result<()> {
        budget.check()?;
        self.record(container, "remove")
    }
}

pub fn add_third_cell(spec: &str) -> String {
    spec.replace("[steps.install]", "[[cells]]\nid = 'linux-extra'\nimage = 'local/smoke@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'\narch = 'x86_64'\n\n[steps.install]")
}
