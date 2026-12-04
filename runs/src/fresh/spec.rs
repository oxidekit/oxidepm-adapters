use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use regex::Regex;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::exec::Env;
use crate::line_judge::{bounded_pattern, PassRule, Row};
use crate::skeleton::valid_campaign;
use crate::spec::{decode_spec, validate_argv, Spec as CampaignSpec, MAX_BYTES, MAX_ROW_SECS};
use crate::verbs::usage;

pub(super) struct Spec {
    pub name: String,
    pub spec_sha256: String,
    pub source: PathBuf,
    pub commit: Option<String>,
    pub steps: Vec<Step>,
    pub scan: Option<Vec<Regex>>,
}

pub(super) struct Step {
    pub argv: Vec<String>,
    pub dir: Option<String>,
    pub timeout_secs: u64,
    pub env: BTreeMap<String, String>,
    pub judge: Row,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSpec {
    name: String,
    source: String,
    commit: Option<String>,
    steps: Vec<RawStep>,
    scan_list: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStep {
    id: String,
    argv: Vec<String>,
    dir: Option<String>,
    timeout_secs: u64,
    pass_line: String,
    #[serde(default)]
    forbid: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

impl Spec {
    pub(super) fn load(path: &str, cwd: &Path, commit: Option<String>) -> io::Result<Self> {
        let cwd = cwd.canonicalize()?;
        let bytes = read_input(path, &cwd)?;
        let raw: RawSpec = decode_spec(&bytes)?;
        if !valid_campaign(&raw.name) {
            return Err(usage("invalid fresh-clone name"));
        }
        let source = local_source(&raw.source, &cwd)?;
        let commit = commit.or(raw.commit);
        if commit.as_ref().is_some_and(|commit| {
            !(4..=64).contains(&commit.len())
                || !commit.bytes().all(|byte| byte.is_ascii_hexdigit())
        }) {
            return Err(usage("commit must be a hexadecimal Git object ID"));
        }
        if raw.steps.is_empty() || raw.steps.len() > 200 {
            return Err(usage("declare 1 to 200 smoke steps"));
        }
        let mut names = BTreeSet::new();
        let mut steps = Vec::new();
        for raw in raw.steps {
            if raw.id.len() > 32
                || !valid_campaign(&raw.id)
                || matches!(raw.id.as_str(), "clone" | "status" | "scan" | "cleanup")
                || !names.insert(raw.id.clone())
            {
                return Err(usage("step ids must be unique, plain names"));
            }
            steps.push(raw.compile(&cwd)?);
        }
        let scan = raw
            .scan_list
            .map(|path| read_patterns(&path, &cwd))
            .transpose()?;
        Ok(Self {
            name: raw.name,
            spec_sha256: format!("{:x}", Sha256::digest(bytes)),
            source,
            commit,
            steps,
            scan,
        })
    }
}

impl RawStep {
    fn compile(self, cwd: &Path) -> io::Result<Step> {
        let invalid = |message: &str| usage(&format!("step {}: {message}", self.id));
        validate_argv(&self.argv).map_err(invalid)?;
        if !(1..=MAX_ROW_SECS).contains(&self.timeout_secs) {
            return Err(invalid("timeout_secs must be 1 to 3300 seconds"));
        }
        if self.dir.as_ref().is_some_and(|dir| {
            dir.is_empty()
                || dir.contains('\0')
                || Path::new(dir)
                    .components()
                    .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
        }) {
            return Err(invalid("dir must be relative to the clone"));
        }
        Env::clean(&self.env, cwd, cwd).map_err(|error| invalid(&error))?;
        if self.pass_line.is_empty() {
            return Err(invalid("pass_line must be nonempty"));
        }
        let pass = PassRule::new(&self.pass_line).map_err(|_| invalid("invalid pass_line"))?;
        let forbid = self
            .forbid
            .iter()
            .map(|pattern| PassRule::new(pattern).map_err(|_| invalid("invalid forbid pattern")))
            .collect::<io::Result<_>>()?;
        let judge = Row {
            pass: Some(pass),
            forbid,
            ..Row::new(self.id)
        };
        Ok(Step {
            argv: self.argv,
            dir: self.dir,
            timeout_secs: self.timeout_secs,
            env: self.env,
            judge,
        })
    }
}

fn read_input(path: &str, cwd: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    CampaignSpec::open(path, cwd)?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(usage("input files can have at most 64 KiB"));
    }
    Ok(bytes)
}

fn read_patterns(path: &str, cwd: &Path) -> io::Result<Vec<Regex>> {
    let bytes = read_input(path, cwd)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| usage("scan_list must be UTF-8"))?;
    let mut patterns = Vec::new();
    for pattern in text.lines() {
        if pattern.trim().is_empty() || pattern.trim_start().starts_with('#') {
            continue;
        }
        if patterns.len() == 200 {
            return Err(usage("scan_list can contain at most 200 patterns"));
        }
        let pattern = bounded_pattern(pattern)
            .map_err(|_| usage(&format!("invalid scan pattern {}", patterns.len() + 1)))?;
        patterns.push(pattern);
    }
    Ok(patterns)
}

fn local_source(source: &str, cwd: &Path) -> io::Result<PathBuf> {
    let lower = source.to_ascii_lowercase();
    let first = source.split('/').next().unwrap_or_default();
    if source.contains("://")
        || (first.contains(':') && !first.starts_with('.'))
        || ["http:", "https:", "ssh:", "git@"]
            .iter()
            .any(|prefix| lower.starts_with(*prefix))
    {
        return Err(usage("source must be a local repository directory; clone remote repositories outside Runs first"));
    }
    if source.is_empty() || source.contains('\0') {
        return Err(usage("source must be a local repository directory"));
    }
    let path = cwd
        .join(source)
        .canonicalize()
        .map_err(|_| usage("source must be a local repository directory containing .git"))?;
    if !path.is_dir()
        || !path
            .join(".git")
            .metadata()
            .is_ok_and(|entry| entry.is_dir() || entry.is_file())
    {
        return Err(usage(
            "source must be a local repository directory containing .git",
        ));
    }
    Ok(path)
}
