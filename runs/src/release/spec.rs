use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use chrono::NaiveDate;
use regex::{Regex, RegexSet, RegexSetBuilder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{paths::Location, CheckId};
use crate::line_judge::bounded_pattern;
use crate::skeleton::valid_campaign;
use crate::spec::MAX_BYTES;
use crate::verbs::usage;

const MAX_SUMMARIES: usize = 32;
const MAX_PATTERNS: usize = 500;
const MIB: u64 = 1024 * 1024;

pub(super) struct Spec {
    pub name: String,
    pub digest: String,
    pub repo: Location,
    pub branch: Option<String>,
    pub version: Version,
    pub changelog: Option<Changelog>,
    pub tests: Vec<Location>,
    pub fresh: Location,
    pub scan: Scan,
    pub artifacts: Option<Artifacts>,
    pub known_red: BTreeMap<CheckId, KnownRed>,
}

pub(super) struct Version {
    pub file: Location,
    pub pattern: Regex,
}

pub(super) struct Changelog {
    pub file: Location,
    pub template: String,
}

pub(super) struct Scan {
    pub patterns: Result<RegexSet, PatternError>,
    pub since_tag: Option<String>,
}

#[derive(Clone, Copy)]
pub(super) enum PatternError {
    Missing,
    Invalid,
}

impl PatternError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Missing => "no_patterns",
            Self::Invalid => "invalid_patterns",
        }
    }
}

pub(super) struct Artifacts {
    pub dir: Location,
    pub max_bytes: u64,
}

#[derive(Clone, Serialize)]
pub(super) struct KnownRed {
    pub reason: String,
    pub expires: NaiveDate,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSpec {
    name: String,
    repo: String,
    expected_branch: Option<String>,
    version: RawVersion,
    changelog: Option<RawChangelog>,
    tests: RawTests,
    fresh: RawFresh,
    scan: RawScan,
    artifacts: Option<RawArtifacts>,
    #[serde(default)]
    known_red: Vec<RawKnownRed>,
    known_red_file: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawVersion {
    file: String,
    pattern: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawChangelog {
    file: String,
    must_contain: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTests {
    summaries: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFresh {
    summary: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawScan {
    patterns_file: String,
    since_tag: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawArtifacts {
    dir: String,
    max_artifact_mb: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawKnownRed {
    id: CheckId,
    reason: String,
    expires: Expiry,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Expiry {
    Text(String),
    Toml(toml::value::Datetime),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KnownRedFile {
    known_red: Vec<RawKnownRed>,
}

impl Spec {
    pub fn load(path: &str, cwd: &Path, state: &Path) -> io::Result<Self> {
        let cwd = cwd
            .canonicalize()
            .map_err(|_| usage("invalid working directory"))?;
        let source = Location::new(&cwd, path, "spec path")?;
        source.validate(false)?;
        let bytes = source
            .read(MAX_BYTES)
            .map_err(|_| usage("could not read release spec within 64 KiB"))?;
        let raw: RawSpec = decode(&bytes, "invalid release spec")?;
        if !valid_campaign(&raw.name) {
            return Err(usage("invalid release preflight name"));
        }
        let repo = Location::new(&cwd, &raw.repo, "repository")?;
        if repo.directory().is_err() {
            return Err(usage(
                "repository must be a local Git worktree inside the working directory",
            ));
        }
        let repo_path = repo.path();
        let dot_git = fs::symlink_metadata(repo_path.join(".git"));
        if !dot_git.is_ok_and(|meta| meta.is_dir() || meta.is_file()) {
            return Err(usage(
                "repository must be a local Git worktree inside the working directory",
            ));
        }
        validate_ref(raw.expected_branch.as_deref())?;
        validate_ref(raw.scan.since_tag.as_deref())?;

        let version_file = tracked_file(&repo_path, &raw.version.file, "version file")?;
        let pattern =
            bounded_pattern(&raw.version.pattern).map_err(|_| usage("invalid version pattern"))?;
        if pattern.captures_len() != 2 {
            return Err(usage("version pattern must have exactly one capture group"));
        }
        let changelog = raw
            .changelog
            .map(|raw| {
                if !printable(&raw.must_contain, 256) || !raw.must_contain.contains("{version}") {
                    return Err(usage(
                        "changelog must_contain requires a bounded line template with {version}",
                    ));
                }
                Ok(Changelog {
                    file: tracked_file(&repo_path, &raw.file, "changelog file")?,
                    template: raw.must_contain,
                })
            })
            .transpose()?;

        if raw.tests.summaries.len() > MAX_SUMMARIES {
            return Err(usage("declare at most 32 test summaries"));
        }
        let state = state.canonicalize().unwrap_or_else(|_| state.to_path_buf());
        let tests = raw
            .tests
            .summaries
            .iter()
            .map(|path| evidence(&cwd, &state, path))
            .collect::<io::Result<_>>()?;
        let fresh = evidence(&cwd, &state, &raw.fresh.summary)?;
        let patterns = Location::new(&cwd, &raw.scan.patterns_file, "scan pattern file")?;
        patterns.validate(false)?;
        let scan = Scan {
            patterns: read_patterns(&patterns),
            since_tag: raw.scan.since_tag,
        };

        let artifacts = raw
            .artifacts
            .map(|raw| {
                let max = raw.max_artifact_mb.unwrap_or(500);
                if !(1..=4096).contains(&max) {
                    return Err(usage("max_artifact_mb must be between 1 and 4096"));
                }
                let dir = Location::new(&cwd, &raw.dir, "artifact directory")?;
                dir.validate(true)?;
                Ok(Artifacts {
                    dir,
                    max_bytes: max * MIB,
                })
            })
            .transpose()?;

        let mut known_red = raw.known_red;
        let mut digest = Sha256::new();
        digest.update(&bytes);
        if let Some(path) = raw.known_red_file {
            let input = Location::new(&cwd, &path, "known-red file")?;
            input.validate(false)?;
            let bytes = input
                .read(MAX_BYTES)
                .map_err(|_| usage("could not read known-red file within 64 KiB"))?;
            let extra: KnownRedFile = decode(&bytes, "invalid known-red file")?;
            known_red.extend(extra.known_red);
            digest.update([0]);
            digest.update(bytes);
        }
        Ok(Self {
            name: raw.name,
            digest: format!("{:x}", digest.finalize()),
            repo,
            branch: raw.expected_branch,
            version: Version {
                file: version_file,
                pattern,
            },
            changelog,
            tests,
            fresh,
            scan,
            artifacts,
            known_red: compile_known_red(known_red)?,
        })
    }
}

fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8], error: &str) -> io::Result<T> {
    let text = std::str::from_utf8(bytes).map_err(|_| usage(error))?;
    toml::from_str(text).map_err(|_| usage(error))
}

fn tracked_file(repo: &Path, path: &str, label: &'static str) -> io::Result<Location> {
    let file = Location::new(repo, path, label)?;
    file.validate(false)?;
    Ok(file)
}

fn evidence(cwd: &Path, state: &Path, source: &str) -> io::Result<Location> {
    let path = Path::new(source);
    let summaries = state.join("runs/summaries");
    if path.is_absolute() && path.starts_with(&summaries) {
        let file = Location::new(state, source, "summary file")?;
        file.validate(false)?;
        return Ok(file);
    }
    let file = Location::new(cwd, source, "summary file")?;
    if file.validate(false)? || path.is_absolute() || !file.relative.starts_with("runs/summaries") {
        return Ok(file);
    }
    let file = Location::new(state, source, "summary file")?;
    file.validate(false)?;
    Ok(file)
}

fn read_patterns(path: &Location) -> Result<RegexSet, PatternError> {
    let bytes = path.read(MAX_BYTES).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            PatternError::Missing
        } else {
            PatternError::Invalid
        }
    })?;
    let text = std::str::from_utf8(&bytes).map_err(|_| PatternError::Invalid)?;
    let patterns: Vec<_> = text
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
        .collect();
    if patterns.is_empty() {
        return Err(PatternError::Missing);
    }
    if patterns.len() > MAX_PATTERNS || patterns.iter().any(|line| line.chars().nth(256).is_some())
    {
        return Err(PatternError::Invalid);
    }
    RegexSetBuilder::new(patterns)
        .size_limit(4 * 1024 * 1024)
        .dfa_size_limit(4 * 1024 * 1024)
        .build()
        .map_err(|_| PatternError::Invalid)
}

fn printable(text: &str, limit: usize) -> bool {
    !text.trim().is_empty()
        && text.chars().nth(limit).is_none()
        && !text
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
}

fn validate_ref(name: Option<&str>) -> io::Result<()> {
    let Some(name) = name else { return Ok(()) };
    let valid = !name.is_empty()
        && name.len() <= 200
        && !name.starts_with(['-', '.'])
        && !name.starts_with("refs/")
        && !name.ends_with('.')
        && !name.contains("..")
        && name
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_./+".contains(&byte));
    if !valid {
        return Err(usage("branch and tag names must be plain Git ref names"));
    }
    Ok(())
}

fn compile_known_red(entries: Vec<RawKnownRed>) -> io::Result<BTreeMap<CheckId, KnownRed>> {
    let mut known = BTreeMap::new();
    for entry in entries {
        let text = match entry.expires {
            Expiry::Text(text) => text,
            Expiry::Toml(date) => date.to_string(),
        };
        let invalid_date = || usage("known-red expiry must be a calendar date in YYYY-MM-DD form");
        let expires = NaiveDate::parse_from_str(&text, "%Y-%m-%d").map_err(|_| invalid_date())?;
        if text.len() != 10
            || expires.format("%Y-%m-%d").to_string() != text
            || !printable(&entry.reason, 160)
        {
            return Err(usage(
                "known-red entries require a bounded reason and a valid YYYY-MM-DD expiry",
            ));
        }
        if known
            .insert(
                entry.id,
                KnownRed {
                    reason: entry.reason,
                    expires,
                },
            )
            .is_some()
        {
            return Err(usage("known-red check IDs must be unique"));
        }
    }
    Ok(known)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release::checks::Check;

    #[allow(dead_code)]
    mod cases {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../oxidepm/crates/oxidepm-core/tests/fixtures/timestamp_cases.rs"
        ));
    }

    fn day(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    fn ymd(date: NaiveDate) -> (i32, u32, u32) {
        use chrono::Datelike;
        (date.year(), date.month(), date.day())
    }

    #[test]
    fn known_red_expires_pins_strict_ymd_and_serialization() {
        for &(text, _, pattern) in cases::DATE_CASES.iter().chain(cases::DATE_FAR_CASES) {
            let expected = pattern.filter(|&(y, m, d)| {
                (0..=9999).contains(&y)
                    && text.len() == 10
                    && format!("{y:04}-{m:02}-{d:02}") == text
            });
            let got = compile_known_red(vec![RawKnownRed {
                id: CheckId::Branch,
                reason: "fixture".into(),
                expires: Expiry::Text(text.into()),
            }])
            .ok()
            .and_then(|map| map.get(&CheckId::Branch).map(|entry| ymd(entry.expires)));
            assert_eq!(got, expected, "compile_known_red case {text:?}");
        }

        let known = KnownRed {
            reason: "known flake".into(),
            expires: day(2026, 12, 10),
        };
        let value = serde_json::to_value(&known).unwrap();
        assert_eq!(value["expires"], "2026-12-10");

        let mut check = Check::fail(CheckId::Branch, "branch_mismatch", "wrong branch");
        check.annotate(&known, day(2026, 12, 9));
        assert_eq!(
            check.note(),
            "wrong branch (known red: known flake, expires 2026-12-10)"
        );
    }
}
