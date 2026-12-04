use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::Deserialize;

use crate::exec::{self, Env};
use crate::line_judge::bounded_pattern;
use crate::skeleton::valid_campaign;
use crate::spec::{decode_spec, validate_argv, work_dir, MAX_BYTES, MAX_ROW_SECS};
use crate::verbs::usage;

#[derive(Debug)]
pub struct Spec {
    pub(super) name: String,
    pub(super) source: Option<String>,
    pub(super) tree: Option<String>,
    pub(super) runs: Vec<PlannedRow>,
    pub(super) expects: Vec<Expect>,
}

#[derive(Debug)]
pub(super) struct PlannedRow {
    pub id: String,
    pub profile: Option<String>,
    pub argv: Vec<OsString>,
    pub dir: PathBuf,
    pub timeout_secs: u64,
    pub env: BTreeMap<String, String>,
    pub expects: Vec<usize>,
}

impl PlannedRow {
    pub fn label(&self) -> String {
        match &self.profile {
            Some(profile) => format!("{}@{profile}", self.id),
            None => self.id.clone(),
        }
    }
}

#[derive(Debug)]
pub(super) struct Expect {
    pub id: String,
    pub rule: Rule,
    pub matcher: Matcher,
}

#[derive(Debug)]
pub(super) enum Matcher {
    Regex(Regex),
    Literal(String),
}

impl Matcher {
    pub fn matches(&self, line: &str) -> bool {
        match self {
            Self::Regex(regex) => regex.is_match(line),
            Self::Literal(text) => line.contains(text),
        }
    }
}

#[derive(Debug)]
pub(super) enum Rule {
    Must,
    MustNot,
    Order { after: usize },
    Count { min: usize, max: usize },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSpec {
    name: String,
    source: Option<String>,
    tree: Option<String>,
    rows: Vec<RawRow>,
    #[serde(default)]
    expect: Vec<RawExpect>,
    #[serde(default)]
    profile: Vec<Profile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRow {
    id: String,
    argv: Vec<String>,
    dir: Option<String>,
    timeout_secs: u64,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    profile: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    name: String,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    extra_argv: Vec<String>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Must,
    MustNot,
    Order,
    Count,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawExpect {
    id: String,
    kind: Kind,
    pattern: Option<String>,
    text: Option<String>,
    count: Option<usize>,
    min: Option<usize>,
    max: Option<usize>,
    after: Option<String>,
    rows: Option<Vec<String>>,
    profile: Option<String>,
}

struct Scope {
    rows: Option<Vec<String>>,
    profile: Option<String>,
}

impl Scope {
    fn applies(&self, row: &PlannedRow) -> bool {
        self.rows.as_ref().is_none_or(|ids| ids.contains(&row.id))
            && self
                .profile
                .as_ref()
                .is_none_or(|profile| row.profile.as_ref() == Some(profile))
    }
}

impl Spec {
    pub fn load(path: &str, cwd: &Path) -> io::Result<Self> {
        Self::load_bytes(path, cwd).map(|(spec, _)| spec)
    }

    pub(super) fn load_bytes(path: &str, cwd: &Path) -> io::Result<(Self, Vec<u8>)> {
        let cwd = cwd.canonicalize()?;
        let file = crate::spec::Spec::open(path, &cwd)?;
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        Ok((Self::parse(&bytes, &cwd)?, bytes))
    }

    pub fn parse(bytes: &[u8], cwd: &Path) -> io::Result<Self> {
        let raw: RawSpec = decode_spec(bytes)?;
        let cwd = cwd.canonicalize()?;
        if !valid_campaign(&raw.name) {
            return Err(usage("invalid proof name"));
        }
        for label in [&raw.source, &raw.tree].into_iter().flatten() {
            if label.is_empty()
                || label.len() > 128
                || !label.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/' | b':')
                })
            {
                return Err(usage("source and tree must be short plain labels"));
            }
        }
        if raw.rows.is_empty()
            || raw.rows.len() > 200
            || raw.expect.len() > 200
            || raw.profile.len() > 200
        {
            return Err(usage(
                "declare 1 to 200 rows and at most 200 expects and profiles",
            ));
        }

        let mut profiles = BTreeMap::new();
        for profile in raw.profile {
            validate_id(&profile.name, "profile id")?;
            Env::clean(&profile.env, &cwd, &cwd).map_err(|error| usage(&error))?;
            if profiles.insert(profile.name.clone(), profile).is_some() {
                return Err(usage("duplicate profile id"));
            }
        }

        let mut row_ids = BTreeSet::new();
        let mut runs = Vec::new();
        for row in raw.rows {
            validate_id(&row.id, "row id")?;
            if !row_ids.insert(row.id.clone()) {
                return Err(usage(&format!("duplicate row id {}", row.id)));
            }
            row.plan(&cwd, &profiles, &mut runs)?;
        }

        let mut expects = Vec::new();
        let mut indexes = BTreeMap::new();
        for raw_expect in raw.expect {
            validate_id(&raw_expect.id, "expect id")?;
            if indexes.contains_key(&raw_expect.id) {
                return Err(raw_expect.invalid("duplicate expect id"));
            }
            let index = expects.len();
            let (expect, scope) = raw_expect.compile(&indexes, &row_ids, &profiles)?;
            let mut used = false;
            for row in runs.iter_mut().filter(|row| scope.applies(row)) {
                if matches!(expect.rule, Rule::Order { after } if !row.expects.contains(&after)) {
                    return Err(usage(&format!(
                        "expect {} needs its earlier expect on every matching row and profile",
                        expect.id
                    )));
                }
                row.expects.push(index);
                used = true;
            }
            if !used {
                return Err(usage(&format!(
                    "expect {} applies to no row runs",
                    expect.id
                )));
            }
            indexes.insert(expect.id.clone(), index);
            expects.push(expect);
        }

        if runs.iter().map(|run| run.expects.len()).sum::<usize>() > 800 {
            return Err(usage(
                "the spec can run at most 800 expectation checks including profiles",
            ));
        }
        Ok(Self {
            name: raw.name,
            source: raw.source,
            tree: raw.tree,
            runs,
            expects,
        })
    }
}

impl RawRow {
    fn plan(
        &self,
        cwd: &Path,
        profiles: &BTreeMap<String, Profile>,
        runs: &mut Vec<PlannedRow>,
    ) -> io::Result<()> {
        let invalid = |error: &str| usage(&format!("row {}: {error}", self.id));
        if !(1..=MAX_ROW_SECS).contains(&self.timeout_secs) {
            return Err(invalid("timeout_secs must be 1 to 3300 seconds"));
        }
        validate_argv(&self.argv).map_err(invalid)?;
        let dir = work_dir(self.dir.as_deref(), cwd).map_err(|error| invalid(&error))?;
        let program = exec::resolve(&self.argv[0], &dir).map_err(|error| invalid(&error))?;
        let mut seen = BTreeSet::new();
        let selected: Vec<Option<&Profile>> = if self.profile.is_empty() {
            vec![None]
        } else {
            self.profile
                .iter()
                .map(|name| {
                    if !seen.insert(name) {
                        return Err(invalid("duplicate profile selection"));
                    }
                    profiles
                        .get(name)
                        .map(Some)
                        .ok_or_else(|| invalid("unknown profile"))
                })
                .collect::<io::Result<_>>()?
        };
        if runs.len() + selected.len() > 200 {
            return Err(invalid(
                "the spec can run at most 200 rows including profiles",
            ));
        }
        for profile in selected {
            let mut argv = self.argv.clone();
            let mut env = self.env.clone();
            if let Some(profile) = profile {
                argv.extend(profile.extra_argv.iter().cloned());
                env.extend(profile.env.clone());
            }
            validate_argv(&argv).map_err(invalid)?;
            Env::clean(&env, cwd, cwd).map_err(|error| invalid(&error))?;
            runs.push(PlannedRow {
                id: self.id.clone(),
                profile: profile.map(|profile| profile.name.clone()),
                argv: std::iter::once(program.as_os_str().to_os_string())
                    .chain(argv[1..].iter().map(OsString::from))
                    .collect(),
                dir: dir.clone(),
                timeout_secs: self.timeout_secs,
                env,
                expects: Vec::new(),
            });
        }
        Ok(())
    }
}

impl RawExpect {
    fn invalid(&self, error: &str) -> io::Error {
        usage(&format!("expect {}: {error}", self.id))
    }

    fn compile(
        self,
        indexes: &BTreeMap<String, usize>,
        rows: &BTreeSet<String>,
        profiles: &BTreeMap<String, Profile>,
    ) -> io::Result<(Expect, Scope)> {
        let matcher = match (&self.pattern, &self.text) {
            (Some(pattern), None) if !pattern.is_empty() => Matcher::Regex(
                bounded_pattern(pattern)
                    .map_err(|_| self.invalid("invalid or oversized pattern"))?,
            ),
            (None, Some(text)) if !text.is_empty() && text.chars().count() <= 256 => {
                Matcher::Literal(text.clone())
            }
            _ => return Err(self.invalid("declare one of pattern or text, up to 256 characters")),
        };
        if self
            .rows
            .as_ref()
            .is_some_and(|ids| ids.is_empty() || ids.iter().any(|id| !rows.contains(id)))
        {
            return Err(self.invalid("rows must list declared row ids"));
        }
        if self
            .profile
            .as_ref()
            .is_some_and(|name| !profiles.contains_key(name))
        {
            return Err(self.invalid("unknown profile"));
        }
        if self.kind != Kind::Order && self.after.is_some() {
            return Err(self.invalid("after requires an order expect"));
        }
        if self.kind != Kind::Count
            && (self.count.is_some() || self.min.is_some() || self.max.is_some())
        {
            return Err(self.invalid("count, min and max require a count expect"));
        }
        let rule = match self.kind {
            Kind::Must => Rule::Must,
            Kind::MustNot => Rule::MustNot,
            Kind::Order => Rule::Order {
                after: *self
                    .after
                    .as_ref()
                    .and_then(|id| indexes.get(id))
                    .ok_or_else(|| self.invalid("after must name an earlier expect"))?,
            },
            Kind::Count => {
                let (min, max) = match (self.count, self.min, self.max) {
                    (Some(count), None, None) => (count, count),
                    (None, min, max) if min.is_some() || max.is_some() => {
                        (min.unwrap_or(0), max.unwrap_or(usize::MAX))
                    }
                    _ => return Err(self.invalid("declare count or at least one of min and max")),
                };
                if min > max {
                    return Err(self.invalid("min must be at most max"));
                }
                Rule::Count { min, max }
            }
        };
        Ok((
            Expect {
                id: self.id,
                rule,
                matcher,
            },
            Scope {
                rows: self.rows,
                profile: self.profile,
            },
        ))
    }
}

fn validate_id(id: &str, kind: &str) -> io::Result<()> {
    if id.len() <= 32 && valid_campaign(id) {
        Ok(())
    } else {
        Err(usage(&format!("invalid {kind}")))
    }
}
