use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use oxidepm_adapter_runs::caps::Ended;
use serde::Serialize;

use crate::{Architecture, Network};

/// Positive execution evidence supplied by the backend for a particular architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Execution {
    Native,
    Emulated,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Capabilities {
    pub x86_64: Option<Execution>,
    pub aarch64: Option<Execution>,
}

impl Capabilities {
    pub(crate) fn execution(self, arch: Architecture) -> Option<Execution> {
        match arch {
            Architecture::X86_64 => self.x86_64,
            Architecture::Aarch64 => self.aarch64,
        }
    }
}

/// The deadline and cancellation state for one backend call.
pub struct Budget<'a> {
    pub(crate) deadline: Instant,
    pub(crate) stop: Option<&'a AtomicBool>,
}

impl Budget<'_> {
    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    pub fn check(&self) -> io::Result<()> {
        if self.stop.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "matrix stop requested",
            ));
        }
        if self.remaining().is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "matrix deadline reached",
            ));
        }
        Ok(())
    }
}

/// The identity a backend attaches to a newly created container and checks on later calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Owner<'a> {
    pub run_id: &'a str,
    pub cell_id: &'a str,
}

#[derive(Debug)]
pub struct ArtifactMount<'a> {
    pub source: &'a Path,
    pub target: &'static str,
    pub read_only: bool,
}

#[derive(Debug)]
pub struct CreateRequest<'a> {
    pub owner: Owner<'a>,
    pub image: &'a str,
    pub architecture: Architecture,
    pub network: Network,
    pub mounts: &'a [ArtifactMount<'a>],
}

/// A container ID accepted from a successful create, with the expected owner.
#[derive(Debug)]
pub struct Container<'a> {
    pub(crate) id: String,
    pub(crate) owner: Owner<'a>,
}

impl Container<'_> {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn owner(&self) -> Owner<'_> {
        self.owner
    }
}

/// An offline backend. Calls are synchronous and may overlap for different cells.
///
/// Implementations must honor the budget on blocking work and return after their operation
/// has settled. Create uses only local images, the supplied read-only mounts and no network.
/// It returns the ID of a newly owned container or rolls back a partial create itself.
/// Verify ownership before using an ID. Cleanup has a separate budget and ignores run stop.
pub trait Backend: Sync {
    /// Return only verified execution capabilities. An error makes the backend unavailable.
    fn capabilities(&self, budget: &Budget<'_>) -> io::Result<Capabilities>;
    fn create(&self, request: &CreateRequest<'_>, budget: &Budget<'_>) -> io::Result<String>;
    fn start(&self, container: &Container<'_>, budget: &Budget<'_>) -> io::Result<()>;
    fn exec(
        &self,
        container: &Container<'_>,
        argv: &[String],
        log: &mut dyn Write,
        budget: &Budget<'_>,
    ) -> io::Result<Ended>;
    fn stop_and_remove(&self, container: &Container<'_>, budget: &Budget<'_>) -> io::Result<()>;
}
