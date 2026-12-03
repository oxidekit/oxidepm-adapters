//! Local adapter recommendations with fixed evidence requirements.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::model::{token_ok, MAX_EVIDENCE_IDS, MAX_TOKEN};

mod evidence;
pub use evidence::{Advice, Evidence, MAX_INPUT_BYTES};

pub const BUNDLED_ADAPTERS: &[&str] = &[
    "check",
    "deploy",
    "exporter-prometheus",
    "git-start",
    "init",
    "notifier",
    "runtime-go",
    "runtime-node",
    "runtime-python",
    "runtime-rust",
    "ui-tui",
    "ui-web",
    "watch",
];

const DOC_ROUTES: &[&str] = &["adapters/notifier", "adapters/exporter-prometheus"];
const DOC_BASE: &str = "https://oxidepm.com/docs/";
const MAX_RULES: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Pattern {
    ManualRestart,
    CrashLoopRepeat,
    UnhealthyRepeat,
    DiskFloorRepeat,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RuleFields {
    id: String,
    pattern: Pattern,
    threshold: u32,
    window_days: u32,
    adapter: String,
    why: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    docs: Option<String>,
}

/// A rule from a validated knowledge base.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub struct Rule(RuleFields);

#[derive(Debug, Serialize)]
pub struct KnowledgeBase {
    rules: Vec<Rule>,
}

impl KnowledgeBase {
    pub fn compiled() -> Result<Self, &'static str> {
        Self::parse(include_str!("../kb/advice.toml"))
    }

    pub fn parse(text: &str) -> Result<Self, &'static str> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Input {
            rules: Vec<RuleFields>,
        }

        let Input { rules } =
            toml::from_str(text).map_err(|_| "advice rules are not valid TOML")?;
        if !(1..=MAX_RULES).contains(&rules.len()) {
            return Err("the knowledge base has an invalid number of advice rules");
        }

        let mut ids = BTreeSet::new();
        for rule in &rules {
            if !token_ok(&rule.id, MAX_TOKEN, false)
                || !ids.insert(&rule.id)
                || !(1..=1000).contains(&rule.threshold)
                || !(1..=90).contains(&rule.window_days)
                || !BUNDLED_ADAPTERS.contains(&rule.adapter.as_str())
                || !(1..=120).contains(&rule.why.chars().count())
                || rule.why.trim().is_empty()
                || rule
                    .why
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
                || rule
                    .docs
                    .as_deref()
                    .is_some_and(|route| !DOC_ROUTES.contains(&route))
            {
                return Err("the knowledge base contains an invalid or duplicate advice rule");
            }
        }
        Ok(Self {
            rules: rules.into_iter().map(Rule).collect(),
        })
    }

    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }
}

/// A short token that can be shown as an evidence reference.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct EvidenceId(String);

impl EvidenceId {
    pub fn parse(text: &str) -> Option<Self> {
        token_ok(text, MAX_TOKEN, false).then(|| Self(text.to_owned()))
    }
}

/// A recommendation tied to a validated rule and supporting evidence.
///
/// ```compile_fail
/// use oxidepm_adapter_explainer::advisor::Suggestion;
/// fn remove_support(suggestion: &mut Suggestion<'_>) {
///     suggestion.count = 0;
/// }
/// ```
#[derive(Debug, Serialize)]
pub struct Suggestion<'a> {
    #[serde(skip)]
    pattern: Pattern,
    advice_id: &'a str,
    adapter: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    app: Option<String>,
    count: u32,
    threshold: u32,
    window_days: u32,
    why: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    docs: Option<String>,
    evidence_total: usize,
    evidence_ids: Vec<EvidenceId>,
}

impl<'a> Suggestion<'a> {
    pub fn try_new(rule: &'a Rule, count: u32, mut evidence: Vec<EvidenceId>) -> Option<Self> {
        let rule = &rule.0;
        if count < rule.threshold || evidence.is_empty() {
            return None;
        }
        evidence.sort_unstable();
        evidence.dedup();
        let evidence_total = evidence.len();
        evidence.truncate(MAX_EVIDENCE_IDS);
        Some(Self {
            pattern: rule.pattern,
            advice_id: &rule.id,
            adapter: &rule.adapter,
            app: None,
            count,
            threshold: rule.threshold,
            window_days: rule.window_days,
            why: &rule.why,
            docs: rule.docs.as_ref().map(|path| format!("{DOC_BASE}{path}")),
            evidence_total,
            evidence_ids: evidence,
        })
    }
}
impl Pattern {
    fn label(self) -> &'static str {
        match self {
            Self::ManualRestart => "allowed human restart requests",
            Self::CrashLoopRepeat => "new Sentinel crash-loop items",
            Self::UnhealthyRepeat => "new Sentinel unhealthy items",
            Self::DiskFloorRepeat => "new Sentinel disk floor items",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::ManualRestart => "manual_restart",
            Self::CrashLoopRepeat => "crash_loop_repeat",
            Self::UnhealthyRepeat => "unhealthy_repeat",
            Self::DiskFloorRepeat => "disk_floor_repeat",
        }
    }
}

impl KnowledgeBase {
    pub fn render(&self) -> String {
        use std::fmt::Write as _;

        let mut text = String::new();
        for Rule(rule) in &self.rules {
            writeln!(
                text,
                "{}: {} requires {} in {} days, suggests {}",
                rule.id,
                rule.pattern.name(),
                rule.threshold,
                rule.window_days,
                rule.adapter
            )
            .expect("write to string");
        }
        text
    }
}
