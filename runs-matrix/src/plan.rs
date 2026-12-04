use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use oxidepm_adapter_runs::line_judge::PassRule;
use oxidepm_adapter_runs::skeleton::valid_campaign;
use rustix::fs::{self as fd, Mode, OFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const MAX_SPEC_BYTES: usize = 64 * 1024;
const MAX_CELLS: usize = 32;
const MAX_STEP_SECS: u64 = 1500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Architecture {
    X86_64,
    Aarch64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Install,
    Start,
    Health,
    Update,
    Uninstall,
}

impl Step {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Start => "start",
            Self::Health => "health",
            Self::Update => "update",
            Self::Uninstall => "uninstall",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Network {
    None,
}

#[derive(Debug)]
pub(crate) struct Mount {
    pub source: PathBuf,
    pub target: &'static str,
}

#[derive(Debug, Serialize)]
pub(crate) struct Cell {
    pub id: String,
    pub image: String,
    pub arch: Architecture,
    pub network: Network,
}

#[derive(Debug)]
pub(crate) struct Command {
    pub step: Step,
    pub argv: Vec<String>,
    pub pass: PassRule,
    pub timeout_secs: u64,
}

/// A validated matrix. Loading and rendering a plan only read the local project.
#[derive(Debug)]
pub struct Plan {
    pub(crate) root: PathBuf,
    pub(crate) spec_hash: String,
    pub(crate) name: String,
    pub(crate) parallel: usize,
    pub(crate) cells: Vec<Cell>,
    pub(crate) mounts: Vec<Mount>,
    pub(crate) commands: Vec<Command>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    name: String,
    artifact: PathBuf,
    artifact_new: Option<PathBuf>,
    #[serde(default = "default_parallel")]
    parallel: usize,
    timeout_secs: u64,
    cells: Vec<CellSpec>,
    steps: Steps,
}

fn default_parallel() -> usize {
    2
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CellSpec {
    id: String,
    image: String,
    arch: Architecture,
    pinned: Option<bool>,
    #[serde(default)]
    network: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Steps {
    install: CommandSpec,
    start: CommandSpec,
    health: CommandSpec,
    update: Option<CommandSpec>,
    uninstall: CommandSpec,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandSpec {
    argv: Vec<String>,
    pass_line: String,
    timeout_secs: Option<u64>,
}

impl Plan {
    pub fn load(project: &Path, spec: &Path) -> io::Result<Self> {
        let root = project.canonicalize()?;
        let (_, file) = resolve(&root, spec, "spec", OFlags::RDONLY | OFlags::NONBLOCK)?;
        if !file.metadata()?.is_file() {
            return Err(invalid("the spec must be a regular file"));
        }
        let mut bytes = Vec::new();
        file.take((MAX_SPEC_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_SPEC_BYTES {
            return Err(invalid("the spec can have at most 64 KiB"));
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| invalid("the spec must be UTF-8"))?;
        let spec: Spec = toml::from_str(text)
            .map_err(|error| invalid(format!("invalid spec: {}", error.message())))?;
        let spec_hash = format!("{:x}", Sha256::digest(&bytes));
        Self::validate(root, spec_hash, spec)
    }

    fn validate(root: PathBuf, spec_hash: String, spec: Spec) -> io::Result<Self> {
        if !valid_campaign(&spec.name) {
            return Err(invalid("invalid matrix name"));
        }
        if !(1..=4).contains(&spec.parallel) {
            return Err(invalid("parallel must be 1 to 4"));
        }
        if !(1..=MAX_CELLS).contains(&spec.cells.len()) {
            return Err(invalid(format!(
                "the matrix must have 1 to {MAX_CELLS} cells"
            )));
        }
        validate_timeout(spec.timeout_secs)?;
        if spec.artifact_new.is_some() != spec.steps.update.is_some() {
            return Err(invalid(
                "artifact_new and the update step must be supplied together",
            ));
        }
        let mut mounts = vec![Mount {
            source: artifact(&root, &spec.artifact, "artifact")?,
            target: "/artifact",
        }];
        if let Some(path) = spec.artifact_new {
            mounts.push(Mount {
                source: artifact(&root, &path, "artifact_new")?,
                target: "/artifact-new",
            });
        }
        let mut ids = BTreeSet::new();
        let mut cells = Vec::with_capacity(spec.cells.len());
        for raw in spec.cells {
            if !valid_campaign(&raw.id) || !ids.insert(raw.id.clone()) {
                return Err(invalid(format!(
                    "invalid or duplicate cell id {:?}",
                    raw.id
                )));
            }
            if !valid_image(&raw.image, raw.pinned.unwrap_or(true)) {
                return Err(invalid(format!(
                    "invalid image reference for cell {}",
                    raw.id
                )));
            }
            if raw.network {
                return Err(invalid(format!("network must be off for cell {}", raw.id)));
            }
            cells.push(Cell {
                id: raw.id,
                image: raw.image,
                arch: raw.arch,
                network: Network::None,
            });
        }
        let steps = spec.steps;
        let commands = [
            (Step::Install, Some(steps.install)),
            (Step::Start, Some(steps.start)),
            (Step::Health, Some(steps.health)),
            (Step::Update, steps.update),
            (Step::Uninstall, Some(steps.uninstall)),
        ]
        .into_iter()
        .filter_map(|(step, raw)| Some(validate_command(step, raw?, spec.timeout_secs)))
        .collect::<io::Result<_>>()?;
        Ok(Self {
            root,
            spec_hash,
            name: spec.name,
            parallel: spec.parallel,
            cells,
            mounts,
            commands,
        })
    }

    pub(crate) fn check_artifacts(&self) -> io::Result<()> {
        for mount in &self.mounts {
            if artifact(&self.root, &mount.source, "artifact")? != mount.source {
                return Err(invalid("an artifact path changed after validation"));
            }
        }
        Ok(())
    }

    /// The fixed cell and command order, with canonical host paths and offline settings.
    pub fn dry_run(&self) -> Value {
        let mounts: Vec<_> = self
            .mounts
            .iter()
            .map(|mount| {
                json!({
                    "source": mount.source.to_string_lossy(),
                    "target": mount.target,
                    "read_only": true,
                })
            })
            .collect();
        let steps: Vec<_> = self
            .commands
            .iter()
            .map(|command| {
                json!({
                    "step": command.step,
                    "argv": command.argv,
                    "pass_line": command.pass.source(),
                    "timeout_secs": command.timeout_secs,
                })
            })
            .collect();
        json!({"name": self.name, "parallel": self.parallel, "cells": self.cells, "mounts": mounts, "steps": steps})
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn validate_timeout(secs: u64) -> io::Result<()> {
    if !(1..=MAX_STEP_SECS).contains(&secs) {
        return Err(invalid(format!(
            "timeout_secs must be 1 to {MAX_STEP_SECS}"
        )));
    }
    Ok(())
}

fn validate_command(step: Step, raw: CommandSpec, default_secs: u64) -> io::Result<Command> {
    let timeout_secs = raw.timeout_secs.unwrap_or(default_secs);
    validate_timeout(timeout_secs)?;
    if raw.argv.is_empty()
        || raw.argv.len() > 64
        || raw.argv[0].trim().is_empty()
        || raw
            .argv
            .iter()
            .any(|value| value.len() > 4096 || value.contains('\0'))
    {
        return Err(invalid(format!(
            "{} needs bounded argv and a program name",
            step.as_str()
        )));
    }
    if raw.pass_line.trim().is_empty() {
        return Err(invalid(format!("{} needs a pass line", step.as_str())));
    }
    let pass = PassRule::new(&raw.pass_line)
        .map_err(|error| invalid(format!("{} pass line: {error}", step.as_str())))?;
    Ok(Command {
        step,
        argv: raw.argv,
        pass,
        timeout_secs,
    })
}

fn artifact(root: &Path, path: &Path, name: &str) -> io::Result<PathBuf> {
    let (path, file) = resolve(root, path, name, OFlags::PATH)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(invalid(format!("{name} must be a file or directory")));
    }
    Ok(path)
}

fn resolve(root: &Path, path: &Path, name: &str, flags: OFlags) -> io::Result<(PathBuf, File)> {
    if path.as_os_str().is_empty() || path.components().any(|part| part == Component::ParentDir) {
        return Err(invalid(format!("{name} must name a path without '..'")));
    }
    let error = |error| invalid(format!("{name} path: {error}"));
    let resolved = root.join(path).canonicalize().map_err(error)?;
    let relative = resolved
        .strip_prefix(root)
        .ok()
        .filter(|path| path.file_name().is_some())
        .ok_or_else(|| invalid(format!("{name} must be below the project directory")))?;
    // Walk the canonical path by descriptor so replacement symlinks cannot redirect the open.
    let directory_flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir = fd::open(root, directory_flags, Mode::empty())
        .map_err(io::Error::from)
        .map_err(error)?;
    let mut parts = relative.iter();
    let leaf = parts
        .next_back()
        .expect("a canonical path with a file name");
    for part in parts {
        dir = fd::openat(&dir, part, directory_flags, Mode::empty())
            .map_err(io::Error::from)
            .map_err(error)?;
    }
    let file = fd::openat(
        &dir,
        leaf,
        flags | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io::Error::from)
    .map_err(error)?;
    Ok((resolved, File::from(file)))
}

fn valid_image(image: &str, pinned: bool) -> bool {
    if image.len() > 512 {
        return false;
    }
    if pinned {
        let Some((name, digest)) = image.split_once("@sha256:") else {
            return false;
        };
        digest.len() == 64
            && digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && valid_reference(name, false)
    } else {
        image.starts_with("local/") && valid_reference(image, true)
    }
}

fn valid_reference(reference: &str, require_tag: bool) -> bool {
    let last_slash = reference.rfind('/').map_or(0, |index| index + 1);
    let (name, tag) = match reference[last_slash..].find(':') {
        Some(index) => (
            &reference[..last_slash + index],
            Some(&reference[last_slash + index + 1..]),
        ),
        None => (reference, None),
    };
    if !tag.map_or(!require_tag, |tag| {
        tag.len() <= 128
            && tag.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            && tag
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    }) {
        return false;
    }
    let mut parts = name.split('/').peekable();
    let first = parts.next().unwrap_or_default();
    let first_valid = match first.split_once(':') {
        Some((host, port)) => {
            parts.peek().is_some()
                && host.split('.').all(valid_name_part)
                && port.parse::<u16>().is_ok_and(|port| port > 0)
                && port.bytes().all(|b| b.is_ascii_digit())
        }
        None => valid_name_part(first),
    };
    first_valid && parts.all(valid_name_part)
}

fn valid_name_part(part: &str) -> bool {
    let alphanumeric = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    part.starts_with(alphanumeric)
        && part.ends_with(alphanumeric)
        && part
            .bytes()
            .all(|b| alphanumeric(char::from(b)) || b"_.-".contains(&b))
}
