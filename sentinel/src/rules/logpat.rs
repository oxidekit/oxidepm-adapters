//! Evaluate bounded live log batches. Only evidence records carry snippets.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;

use oxidepm_adapter_proto::messages::{EventApp, EventParams, LogBatchData, LogLine};
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::Value;

use crate::canary::{Found, Registry};
use crate::config::{BreakerConfig, Config};
use crate::delta::{Engine, Key, Policy, Reading, Sample, Severity, Subject, Timed};
use crate::shapes::SECRET_SHAPES;
use crate::store::LogEvidence;

const MAX_LINE_BYTES: usize = 1024;
const MAX_RULES: usize = 32;
const MAX_APPS: usize = 32;
const MAX_HITS: usize = 32;
pub const MAX_HOLD_SECS: u64 = 86_400;
const BATCH_LINES: usize = 16;
const CANARY_EVIDENCE_LIMIT: usize = 32;
const CANARY_WINDOW_MS: u64 = 60_000;

const AUTHENTICATION: &str = r"(?i)\bwaiting for authentication\b";
const LOGIN: &str = r"(?i)\b(?:please log in|log in at|open (?:this|the following) url)\b";
const QUOTA: &str = r"(?i)\b(?:quota|429|rate[ -]limit(?:ed)?)\b";
const PROMPT: &str =
    r"(?i)\b(?:waiting for input|prompt (?:stuck|timed out)|press enter to continue)\b";
pub(crate) const KEYRING_PROMPTS: [&str; 4] = [
    "unlock the keyring",
    "Failed to unlock",
    "locked keyring",
    "Cannot autolaunch D-Bus",
];

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    #[default]
    Flag,
    Notify,
    Hold,
    #[serde(skip)]
    Breaker,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleConfig {
    name: String,
    literal: Option<String>,
    regex: Option<String>,
    apps: BTreeSet<String>,
    window_secs: u64,
    count: usize,
    #[serde(default)]
    debounce_secs: u64,
    action: Action,
    #[serde(default = "default_hold_secs")]
    hold_secs: u64,
    #[serde(skip)]
    secret_shape: bool,
}

fn default_hold_secs() -> u64 {
    300
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum PackRule {
    Authentication,
    LoginLoop,
    Quota,
    StuckPrompt,
    KeyringPrompt,
    SecretShape,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PackConfig {
    enabled: bool,
    apps: BTreeSet<String>,
    action: Action,
    hold_secs: u64,
}

impl Default for PackConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            apps: BTreeSet::new(),
            action: Action::Flag,
            hold_secs: default_hold_secs(),
        }
    }
}

impl PackRule {
    fn rule(self, config: &PackConfig) -> RuleConfig {
        let (name, regex, count) = match self {
            Self::Authentication => ("authentication", AUTHENTICATION.into(), 1),
            Self::LoginLoop => ("login-loop", LOGIN.into(), 3),
            Self::Quota => ("quota", QUOTA.into(), 1),
            Self::StuckPrompt => ("stuck-prompt", PROMPT.into(), 1),
            Self::KeyringPrompt => ("keyring-prompt", KEYRING_PROMPTS.join("|"), 1),
            Self::SecretShape => (
                "secret-shape",
                SECRET_SHAPES
                    .iter()
                    .map(|shape| shape.pattern)
                    .collect::<Vec<_>>()
                    .join("|"),
                1,
            ),
        };
        RuleConfig {
            name: name.into(),
            literal: None,
            regex: Some(regex),
            apps: config.apps.clone(),
            window_secs: 60,
            count,
            debounce_secs: 300,
            action: config.action,
            hold_secs: config.hold_secs,
            secret_shape: self == Self::SecretShape,
        }
    }
}

impl BreakerConfig {
    fn rule(&self) -> RuleConfig {
        RuleConfig {
            name: "login-breaker".into(),
            literal: None,
            regex: Some(format!("{AUTHENTICATION}|{LOGIN}")),
            apps: self.apps.clone(),
            window_secs: self.window_minutes.saturating_mul(60),
            count: self.count,
            debounce_secs: self.hold_secs,
            action: Action::Breaker,
            hold_secs: self.hold_secs,
            secret_shape: false,
        }
    }
}

enum Pattern {
    Literal(String),
    Regex(Regex),
}

impl Pattern {
    fn compile(rule: &RuleConfig) -> io::Result<Self> {
        match (&rule.literal, &rule.regex) {
            (Some(text), None) if (1..=512).contains(&text.len()) => {
                Ok(Self::Literal(text.clone()))
            }
            (None, Some(text)) if (1..=512).contains(&text.len()) => RegexBuilder::new(text)
                .nest_limit(32)
                .size_limit(128 * 1024)
                .dfa_size_limit(64 * 1024)
                .build()
                .map(Self::Regex)
                .map_err(io::Error::other),
            _ => Err(io::Error::other(
                "set one literal or regex of 1 to 512 bytes",
            )),
        }
    }

    fn matches(&self, line: &str) -> bool {
        match self {
            Self::Literal(text) => line.contains(text),
            Self::Regex(regex) => regex.is_match(line),
        }
    }
}

struct Rule {
    kind: String,
    pattern: Pattern,
    apps: BTreeSet<String>,
    window_ms: u64,
    cooldown_ms: u64,
    count: usize,
    action: Action,
    hold_secs: u64,
    secret_shape: bool,
    progress: BTreeMap<String, Progress>,
}

#[derive(Default)]
struct Progress {
    app: u32,
    hits: VecDeque<LogEvidence>,
    next_report_at: u64,
    last_seq: u64,
}

impl Rule {
    fn new(config: &RuleConfig) -> io::Result<Self> {
        if !(1..=48).contains(&config.name.len())
            || !config.name.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
            })
        {
            return Err(io::Error::other(
                "log rule names must contain 1 to 48 lowercase ASCII letters, digits, hyphens or underscores",
            ));
        }
        if !(1..=MAX_APPS).contains(&config.apps.len())
            || config.apps.iter().any(|app| app.trim().is_empty())
        {
            return Err(io::Error::other(format!(
                "log rule {} needs 1 to {MAX_APPS} app names",
                config.name
            )));
        }
        if !(1..=MAX_HITS).contains(&config.count)
            || !(1..=86_400).contains(&config.window_secs)
            || config.debounce_secs > 86_400
            || !(1..=MAX_HOLD_SECS).contains(&config.hold_secs)
        {
            return Err(io::Error::other(format!(
                "log rule {} has a count or duration outside the supported range",
                config.name
            )));
        }

        Ok(Self {
            kind: if config.action == Action::Breaker {
                "login_breaker".into()
            } else {
                format!("log_pattern:{}", config.name)
            },
            pattern: Pattern::compile(config)
                .map_err(|error| io::Error::other(format!("log rule {}: {error}", config.name)))?,
            apps: config.apps.clone(),
            window_ms: config.window_secs * 1000,
            cooldown_ms: config.window_secs.max(config.debounce_secs) * 1000,
            count: config.count,
            action: config.action,
            hold_secs: config.hold_secs,
            secret_shape: config.secret_shape,
            progress: BTreeMap::new(),
        })
    }

    fn prune(&mut self, now: u64) {
        let start = now.saturating_sub(self.window_ms);
        self.progress.retain(|_, progress| {
            progress.hits.retain(|line| line.captured_ms >= start);
            !progress.hits.is_empty() || progress.next_report_at > now
        });
    }

    fn observe(
        &mut self,
        app: u32,
        label: &str,
        line: &LogLine,
        now: u64,
        redact: bool,
    ) -> Option<LogMatch> {
        let captured_ms = oxidepm_time::Timestamp::try_from(line.ts)
            .ok()
            .and_then(|ts| u64::try_from(ts.unix_millis()).ok())?;
        if captured_ms > now
            || now - captured_ms > self.window_ms
            || !self.pattern.matches(&line.line)
        {
            return None;
        }
        let progress = self.progress.entry(label.into()).or_default();
        if progress.app != app {
            *progress = Progress {
                app,
                ..Progress::default()
            };
        }
        if line.seq <= progress.last_seq || captured_ms < progress.next_report_at {
            return None;
        }
        progress.last_seq = line.seq;
        let evidence = if redact {
            LogEvidence::redacted(app, line.seq, captured_ms)
        } else {
            LogEvidence::new(app, line, captured_ms)
        };
        progress.hits.push_back(evidence);
        if progress.hits.len() < self.count {
            return None;
        }
        progress.next_report_at = now.saturating_add(self.cooldown_ms);
        Some(LogMatch {
            key: Key {
                kind: self.kind.clone(),
                subject: Subject::App(app),
            },
            label: label.into(),
            expires_at: now.saturating_add(self.window_ms),
            evidence: progress.hits.drain(..).collect(),
            action: self.action,
            hold_secs: self.hold_secs,
        })
    }
}

pub struct LogRules(Vec<Rule>);

impl LogRules {
    pub fn new(config: &Config) -> io::Result<Self> {
        if config.log_rules.len() > MAX_RULES {
            return Err(io::Error::other(format!(
                "at most {MAX_RULES} custom log rules are supported"
            )));
        }
        let pack = config
            .log_pack
            .iter()
            .filter(|(_, value)| value.enabled)
            .map(|(name, value)| name.rule(value))
            .collect::<Vec<_>>();
        let mut names = BTreeSet::new();
        let mut rules = Vec::new();
        if let Some(breaker) = &config.login_breaker {
            rules.push(Rule::new(&breaker.rule())?);
        }
        for rule in config.log_rules.iter().chain(&pack) {
            if !names.insert(&rule.name) {
                return Err(io::Error::other(format!(
                    "duplicate log rule {}",
                    rule.name
                )));
            }
            rules.push(Rule::new(rule)?);
        }
        Ok(Self(rules))
    }

    pub fn batch(&mut self, event: EventParams, now: u64) -> Vec<LogMatch> {
        let Some(batch) = LogBatch::parse(event) else {
            return Vec::new();
        };
        self.match_batch(&batch, now, |_| false)
    }

    pub fn match_batch(
        &mut self,
        batch: &LogBatch,
        now: u64,
        redact_line: impl Fn(u64) -> bool,
    ) -> Vec<LogMatch> {
        let app = &batch.app;
        if !self.0.iter().any(|rule| rule.apps.contains(&app.name)) {
            return Vec::new();
        }
        let secret_shape = self
            .0
            .iter()
            .find(|rule| rule.secret_shape && rule.apps.contains(&app.name));
        let lines: Vec<_> = batch
            .lines
            .iter()
            .map(|line| {
                let redact = redact_line(line.seq)
                    || secret_shape.is_some_and(|rule| rule.pattern.matches(&line.line));
                (line, redact)
            })
            .collect();
        let mut matches = Vec::new();
        for rule in &mut self.0 {
            rule.prune(now);
            if rule.apps.contains(&app.name) {
                matches.extend(lines.iter().filter_map(|(line, redact)| {
                    rule.observe(app.id, &app.name, line, now, *redact)
                }));
            }
        }
        matches
    }
}

/// A batch from the daemon's opt-in log subscription, with the shared line limits applied.
pub struct LogBatch {
    app: EventApp,
    lines: Vec<LogLine>,
}

impl LogBatch {
    pub fn parse(event: EventParams) -> Option<Self> {
        let app = event
            .app
            .filter(|_| event.family == "log" && event.kind == "lines")?;
        if event.data.get("lines")?.as_array()?.len() > BATCH_LINES {
            return None;
        }
        let mut batch: LogBatchData = serde_json::from_value(Value::Object(event.data)).ok()?;
        batch
            .lines
            .retain(|line| line.untrusted && line.line.len() <= MAX_LINE_BYTES);
        Some(Self {
            app,
            lines: batch.lines,
        })
    }

    pub fn app_id(&self) -> u32 {
        self.app.id
    }

    pub fn find_canaries(&self, registry: &Registry) -> CanaryMatches<'_> {
        let mut evidence = BTreeMap::new();
        let mut groups: BTreeMap<Option<String>, Vec<u64>> = BTreeMap::new();
        for line in &self.lines {
            let Some(captured_ms) = oxidepm_time::Timestamp::try_from(line.ts)
                .ok()
                .and_then(|ts| u64::try_from(ts.unix_millis()).ok())
            else {
                continue;
            };
            let found: BTreeSet<_> = registry.find(&line.line).into_iter().collect();
            if found.is_empty() || evidence.contains_key(&line.seq) {
                continue;
            }
            evidence.insert(
                line.seq,
                LogEvidence::redacted(self.app.id, line.seq, captured_ms),
            );
            for hit in found {
                let name = match hit {
                    Found::Known(name) => Some(name.to_owned()),
                    Found::Unknown => None,
                };
                groups.entry(name).or_default().push(line.seq);
            }
        }
        CanaryMatches {
            app: &self.app,
            evidence,
            groups,
        }
    }
}

pub struct CanaryMatches<'a> {
    app: &'a EventApp,
    evidence: BTreeMap<u64, LogEvidence>,
    groups: BTreeMap<Option<String>, Vec<u64>>,
}

impl CanaryMatches<'_> {
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    pub fn contains_line(&self, seq: u64) -> bool {
        self.evidence.contains_key(&seq)
    }

    pub fn evidence(&self) -> impl Iterator<Item = &LogEvidence> {
        self.evidence.values()
    }

    pub(crate) fn observe(
        &self,
        engine: &mut Engine,
        counts: &mut BTreeMap<String, u64>,
        registry: &Registry,
        now: u64,
        policy: Policy,
    ) {
        // A reissued name starts with a fresh count. Keep counts for current registrations.
        counts.retain(|hash, _| registry.entries().iter().any(|entry| &entry.sha256 == hash));
        for (name, lines) in &self.groups {
            let key = Key {
                kind: name
                    .as_ref()
                    .map_or_else(|| "canary_unknown".into(), |name| format!("canary:{name}")),
                subject: Subject::App(self.app.id),
            };
            let prior = engine.active_item(&key, now).map(|item| &item.sample);
            let mut evidence_ids =
                prior.map_or_else(Vec::new, |sample| sample.evidence_ids.clone());
            let count = prior.and_then(|sample| sample.value.numeric()).unwrap_or(0);
            let mut added = 0;
            for seq in lines {
                let evidence = &self.evidence[seq].id;
                if !evidence_ids.contains(evidence) {
                    evidence_ids.push(evidence.clone());
                    added += 1;
                }
            }
            if added == 0 {
                continue;
            }
            if let Some(entry) = name
                .as_ref()
                .and_then(|name| registry.entries().iter().find(|entry| entry.name == *name))
            {
                let count = counts.entry(entry.sha256.clone()).or_default();
                *count = count.saturating_add(added);
            }
            evidence_ids.drain(..evidence_ids.len().saturating_sub(CANARY_EVIDENCE_LIMIT));
            engine.observe_timed(
                key,
                Sample {
                    label: super::clean(&self.app.name),
                    severity: if name.is_some() {
                        Severity::Critical
                    } else {
                        Severity::Warning
                    },
                    value: Reading::Value(count.saturating_add(added)),
                    evidence_ids,
                    detail: None,
                },
                now,
                policy,
                Timed {
                    expires_at: now.saturating_add(CANARY_WINDOW_MS),
                    notify: true,
                },
            );
        }
    }
}

pub struct LogMatch {
    pub key: Key,
    label: String,
    pub expires_at: u64,
    pub evidence: Vec<LogEvidence>,
    pub action: Action,
    pub hold_secs: u64,
}

impl LogMatch {
    pub fn app_id(&self) -> u32 {
        let Subject::App(id) = self.key.subject else {
            unreachable!("log matches identify an app");
        };
        id
    }

    pub fn observe(&self, engine: &mut Engine, now: u64, policy: Policy, detail: Option<String>) {
        let sample = Sample {
            label: super::clean(&self.label),
            severity: if self.action == Action::Breaker {
                Severity::Critical
            } else {
                Severity::Warning
            },
            value: Reading::Value(self.evidence.len() as u64),
            evidence_ids: self.evidence.iter().map(|line| line.id.clone()).collect(),
            detail,
        };
        engine.observe_timed(
            self.key.clone(),
            sample,
            now,
            policy,
            Timed {
                expires_at: self.expires_at,
                notify: self.action == Action::Notify,
            },
        );
    }
}
