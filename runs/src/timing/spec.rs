//! Scope and limits for a timing pair.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::thread;

use serde::Deserialize;

use super::Arm;
use crate::exec::{self, Env};
use crate::line_judge::PassRule;
use crate::skeleton::valid_campaign;
use crate::spec::{decode_spec, validate_argv, work_dir, Spec as CampaignSpec, MAX_BYTES};
use crate::verbs::usage;

/// A validated comparison of two commands under one working directory.
#[derive(Debug)]
pub struct Spec {
    pub(super) name: String,
    pub(super) rounds: u32,
    pub(super) max_load: f64,
    pub(super) noise_pct: f64,
    pub(super) settle_secs: u64,
    pub(super) timeout_secs: u64,
    pub(super) require_host_metrics: bool,
    pub(super) baseline: CommandSpec,
    pub(super) candidate: CommandSpec,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSpec {
    name: String,
    #[serde(default = "default_rounds")]
    rounds: u32,
    max_load: Option<f64>,
    #[serde(default = "default_noise_pct")]
    noise_pct: f64,
    #[serde(default)]
    settle_secs: u64,
    timeout_secs: u64,
    #[serde(default)]
    require_host_metrics: bool,
    baseline: RawCommand,
    candidate: RawCommand,
}

fn default_rounds() -> u32 {
    3
}

fn default_noise_pct() -> f64 {
    5.0
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCommand {
    argv: Vec<String>,
    dir: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    ok_line: Option<String>,
}

/// A command validated against the pair's working directory.
#[derive(Debug)]
pub struct CommandSpec {
    pub(super) argv: Vec<OsString>,
    pub(super) dir: PathBuf,
    pub(super) env: BTreeMap<String, String>,
    pub(super) ok_line: Option<PassRule>,
}

impl CommandSpec {
    /// The resolved executable path followed by its arguments.
    pub fn argv(&self) -> &[OsString] {
        &self.argv
    }

    /// The directory in which to start the command.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The declared additions to the clean command environment.
    pub fn env(&self) -> &BTreeMap<String, String> {
        &self.env
    }

    /// The optional success marker to check with the Runs log judge.
    pub fn ok_line(&self) -> Option<&PassRule> {
        self.ok_line.as_ref()
    }
}

impl Spec {
    /// Read a spec file inside the working directory, using the campaign spec size limit.
    pub fn load(path: &str, cwd: &Path) -> io::Result<Self> {
        let cwd = cwd.canonicalize()?;
        let mut bytes = Vec::new();
        CampaignSpec::open(path, &cwd)?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)?;
        Self::parse(&bytes, &cwd)
    }

    /// Decode a TOML spec and resolve both commands within its working directory.
    pub fn parse(bytes: &[u8], cwd: &Path) -> io::Result<Self> {
        if !cwd.is_absolute() || !cwd.is_dir() {
            return Err(usage("the working directory is not an absolute directory"));
        }
        let cwd = cwd.canonicalize()?;
        let raw: RawSpec = decode_spec(bytes)?;
        if !valid_campaign(&raw.name) {
            return Err(usage("invalid timing name"));
        }
        check_rounds(raw.rounds)?;
        let max_load = raw
            .max_load
            .unwrap_or_else(|| 0.5 * thread::available_parallelism().map_or(1, |n| n.get()) as f64);
        if !max_load.is_finite() || max_load < 0.0 {
            return Err(usage("max_load must be a finite nonnegative number"));
        }
        if !raw.noise_pct.is_finite() || raw.noise_pct < 0.0 {
            return Err(usage("noise_pct must be a finite nonnegative number"));
        }
        if raw.settle_secs > 60 {
            return Err(usage("settle_secs must be 0 to 60 seconds"));
        }
        if !(1..=1500).contains(&raw.timeout_secs) {
            return Err(usage("timeout_secs must be 1 to 1500 seconds"));
        }
        Ok(Self {
            baseline: raw.baseline.resolve(&cwd, Arm::Baseline)?,
            candidate: raw.candidate.resolve(&cwd, Arm::Candidate)?,
            name: raw.name,
            rounds: raw.rounds,
            max_load,
            noise_pct: raw.noise_pct,
            settle_secs: raw.settle_secs,
            timeout_secs: raw.timeout_secs,
            require_host_metrics: raw.require_host_metrics,
        })
    }

    /// Override the requested round count, within the same limits as the TOML spec.
    pub fn with_rounds(mut self, rounds: u32) -> io::Result<Self> {
        check_rounds(rounds)?;
        self.rounds = rounds;
        Ok(self)
    }
}

fn check_rounds(rounds: u32) -> io::Result<()> {
    if (1..=20).contains(&rounds) {
        Ok(())
    } else {
        Err(usage("rounds must be a whole number from 1 to 20"))
    }
}

impl RawCommand {
    fn resolve(self, cwd: &Path, arm: Arm) -> io::Result<CommandSpec> {
        let invalid = |message: &str| usage(&format!("{arm}: {message}"));
        validate_argv(&self.argv).map_err(invalid)?;
        let dir = work_dir(self.dir.as_deref(), cwd).map_err(|e| invalid(&e))?;
        Env::clean(&self.env, cwd, cwd).map_err(|e| invalid(&e))?;
        let program = exec::resolve(&self.argv[0], cwd).map_err(|e| invalid(&e))?;
        let argv = std::iter::once(program.into_os_string())
            .chain(self.argv[1..].iter().map(OsString::from))
            .collect();
        let ok_line = self
            .ok_line
            .as_deref()
            .map(PassRule::new)
            .transpose()
            .map_err(|e| invalid(&format!("ok_line: {e}")))?;
        Ok(CommandSpec {
            argv,
            dir,
            env: self.env,
            ok_line,
        })
    }
}
