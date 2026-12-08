//! Ask for an explanation of one bundle, within the rules: opt-in, budgeted, validated.
//!
//! The model's text becomes an `Answer` or nothing. This crate has no way to act on a host, so
//! no answer can become an action.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::answer::{Answer, Reject};
use crate::budget::{estimate_tokens, worst_case_input_tokens, Budget, Cost, Denied, Price};
use crate::config::{Config, Kind};
use crate::fsutil::{ensure_dir, read_capped, write_private, Lock};
use crate::model::{hex, is_hashed_id, Bundle, Error};
use crate::prompt;
use crate::provider::{Provider, ProviderError};
use crate::store::BundleStore;

/// What every stored explanation says about itself.
pub const LABEL: &str = "model suggestion, unverified";

pub fn is_explanation_id(text: &str) -> bool {
    is_hashed_id(text, "e-")
}

const JOURNAL: &str = "explanations.jsonl";
const JOURNAL_LOCK: &str = "explanations.lock";
const STATS: &str = "stats.json";
const STATS_LOCK: &str = "stats.lock";
pub(crate) const MAX_JOURNAL_BYTES: u64 = 8 * 1024 * 1024;
const MAX_STATS_BYTES: u64 = 64 * 1024;
pub(crate) const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tokens {
    pub input: Option<u64>,
    pub output: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Explanation {
    /// `e-` and 16 hex digits of a digest of the bundle id and the answer.
    pub explanation_id: String,
    pub bundle_id: String,
    pub created: u64,
    pub answer: Answer,
    pub label: String,
    pub tokens: Tokens,
}

impl Explanation {
    fn new(bundle_id: &str, created: u64, answer: Answer, tokens: Tokens) -> Self {
        let mut out = Self {
            explanation_id: String::new(),
            bundle_id: bundle_id.to_owned(),
            created,
            answer,
            label: LABEL.to_owned(),
            tokens,
        };
        out.explanation_id = out.digest_id();
        out
    }

    fn digest_id(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(self.bundle_id.as_bytes());
        hash.update([0]);
        hash.update(serde_json::to_vec(&self.answer).expect("an answer serializes"));
        format!("e-{}", hex(&hash.finalize()[..8]))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Line {
    /// SHA-256 of the previous line, without its newline.
    prev: String,
    explanation: Explanation,
}

/// Append-only journal of explanations, chained by the hash of the line before.
pub struct ExplanationStore {
    state: PathBuf,
}

impl ExplanationStore {
    pub fn open(state: &Path) -> Result<Self, Error> {
        ensure_dir(state)?;
        Ok(Self {
            state: state.to_path_buf(),
        })
    }

    pub fn state(&self) -> &Path {
        &self.state
    }

    fn path(&self) -> PathBuf {
        self.state.join(JOURNAL)
    }

    fn lines(&self) -> Result<Vec<(String, Explanation)>, Error> {
        let Some(bytes) = read_capped(&self.path(), MAX_JOURNAL_BYTES)? else {
            return Ok(Vec::new());
        };
        let text = String::from_utf8(bytes).map_err(|_| bad("journal is not text"))?;
        if !text.is_empty() && !text.ends_with('\n') {
            return Err(bad("journal ends in a partial line"));
        }
        let mut prev = GENESIS.to_owned();
        let mut out = Vec::new();
        for raw in text.lines() {
            let line: Line =
                serde_json::from_str(raw).map_err(|_| bad("journal line is not valid"))?;
            if line.prev != prev {
                return Err(bad("journal chain is broken"));
            }
            let e = &line.explanation;
            if e.explanation_id != e.digest_id() || e.label != LABEL {
                return Err(bad("journal record does not match its id"));
            }
            prev = hex(&Sha256::digest(raw.as_bytes()));
            out.push((prev.clone(), line.explanation));
        }
        Ok(out)
    }

    /// Check the whole chain and every record. Returns the number of records.
    pub fn verify(&self) -> Result<usize, Error> {
        let _lock = Lock::exclusive(&self.state.join(JOURNAL_LOCK))?;
        Ok(self.lines()?.len())
    }

    /// All records, oldest first, after the chain has been verified.
    pub fn list(&self) -> Result<Vec<Explanation>, Error> {
        let _lock = Lock::exclusive(&self.state.join(JOURNAL_LOCK))?;
        Ok(self.lines()?.into_iter().map(|(_, e)| e).collect())
    }

    pub fn find(&self, bundle_id: &str) -> Result<Option<Explanation>, Error> {
        Ok(self.list()?.into_iter().find(|e| e.bundle_id == bundle_id))
    }

    /// Append a record and flush it to disk. A bundle that already has an explanation keeps it.
    fn append(&self, explanation: Explanation) -> Result<Result<Explanation, Explanation>, Error> {
        let _lock = Lock::exclusive(&self.state.join(JOURNAL_LOCK))?;
        let lines = self.lines()?;
        if let Some((_, have)) = lines
            .iter()
            .find(|(_, e)| e.bundle_id == explanation.bundle_id)
        {
            return Ok(Err(have.clone()));
        }
        let prev = lines
            .last()
            .map(|(hash, _)| hash.clone())
            .unwrap_or_else(|| GENESIS.to_owned());
        let mut line = serde_json::to_string(&Line {
            prev,
            explanation: explanation.clone(),
        })
        .expect("a record serializes");
        line.push('\n');
        let existing = read_capped(&self.path(), MAX_JOURNAL_BYTES)?.map_or(0, |b| b.len());
        if (existing + line.len()) as u64 > MAX_JOURNAL_BYTES {
            return Err(bad("journal is full"));
        }
        let created = !self.path().exists();
        let mut file: File = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(OFlags::NOFOLLOW.bits() as i32)
            .open(self.path())?;
        file.write_all(line.as_bytes())?;
        file.sync_all()?;
        if created {
            File::open(&self.state)?.sync_all()?;
        }
        Ok(Ok(explanation))
    }
}

fn bad(why: &str) -> Error {
    Error::Invalid(why.to_owned())
}

/// Counters in `<state>/stats.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Stats {
    /// Calls made to the provider.
    pub calls: u64,
    pub accepted: u64,
    /// Second attempts after unusable text.
    pub retries: u64,
    pub rejected: BTreeMap<String, u64>,
    pub provider_errors: BTreeMap<String, u64>,
    pub skipped: BTreeMap<String, u64>,
    pub background_errors: BTreeMap<String, u64>,
}

impl Stats {
    pub fn load(state: &Path) -> Stats {
        read_capped(&state.join(STATS), MAX_STATS_BYTES)
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn record_background_error(state: &Path, reason: &str) {
        Self::update(state, |stats| {
            *stats
                .background_errors
                .entry(reason.to_owned())
                .or_default() += 1;
        });
    }

    fn update(state: &Path, change: impl FnOnce(&mut Stats)) {
        let Ok(_lock) = Lock::exclusive(&state.join(STATS_LOCK)) else {
            return;
        };
        let mut stats = Stats::load(state);
        change(&mut stats);
        let bytes = serde_json::to_vec(&stats).expect("stats serialize");
        let _ = write_private(&state.join(STATS), &bytes);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipReason {
    Disabled,
    EmptyBundle,
    /// The explanation id is in `Outcome::Skipped`'s second field.
    AlreadyExplained,
    Denied(Denied),
}

impl SkipReason {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::EmptyBundle => "empty_bundle",
            Self::AlreadyExplained => "already_explained",
            Self::Denied(d) => d.label(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The call failed; it is counted and not retried.
    Provider(ProviderError),
    /// A local file could not be read or written.
    Local(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Provider(err) => err.fmt(f),
            Self::Local(why) => f.write_str(why),
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// No call was made. For `AlreadyExplained` the id of the stored explanation is given.
    Skipped(SkipReason, Option<String>),
    Stored(Explanation),
    Rejected(Reject),
    Failed(Failure),
}

/// One key for the set of items in a bundle, so the cooldown holds for the same items even when
/// their numbers change.
fn item_key(bundle: &Bundle) -> String {
    let mut ids: Vec<&str> = bundle.items.iter().map(|i| i.id.as_str()).collect();
    ids.sort_unstable();
    let mut hash = Sha256::new();
    for id in ids {
        hash.update(id.as_bytes());
        hash.update([0]);
    }
    format!("items-{}", hex(&hash.finalize()[..8]))
}

fn local(err: Error) -> Outcome {
    // Error text names files at most by their short role; never the model text.
    Outcome::Failed(Failure::Local(err.to_string()))
}

/// Ask the provider about a stored bundle and keep the answer if it passes every check.
///
/// Zero calls are made when the provider is off, the bundle has no items, the bundle already
/// has an explanation, the provider is not ready (a remote provider without a key), or the
/// budget says no. Unusable text is retried exactly once.
pub async fn explain(
    config: &Config,
    provider: &dyn Provider,
    bundles: &BundleStore,
    store: &ExplanationStore,
    now: u64,
    bundle_id: &str,
) -> Outcome {
    let state = store.state();
    let skip = |reason: SkipReason, id: Option<String>| {
        Stats::update(state, |s| {
            *s.skipped.entry(reason.label().to_owned()).or_default() += 1
        });
        Outcome::Skipped(reason, id)
    };
    if !config.provider.enabled {
        return skip(SkipReason::Disabled, None);
    }
    let bundle = match bundles.read(bundle_id) {
        Ok(bundle) => bundle,
        Err(err) => return local(err),
    };
    if bundle.items.is_empty() {
        return skip(SkipReason::EmptyBundle, None);
    }
    match store.find(bundle_id) {
        Ok(Some(have)) => return skip(SkipReason::AlreadyExplained, Some(have.explanation_id)),
        Ok(None) => {}
        Err(err) => return local(err),
    }
    if let Err(err) = provider.ready() {
        // Nothing was reserved and nothing was sent.
        Stats::update(state, |s| {
            *s.provider_errors.entry(err.label().to_owned()).or_default() += 1
        });
        return Outcome::Failed(Failure::Provider(err));
    }
    let budget = match Budget::open(state, config.budget.clone()) {
        Ok(budget) => budget,
        Err(err) => return local(err),
    };
    let request = prompt::request(&bundle, config.provider.max_output_tokens, config.timeout());
    let estimate = estimate_tokens(request.user.len(), request.max_output_tokens);
    let cost = match config.provider.kind {
        Kind::ChatCompletions => None,
        Kind::AnthropicMessages => {
            let price = Price {
                in_per_mtok: config.provider.price_in_micro_usd_per_mtok,
                out_per_mtok: config.provider.price_out_micro_usd_per_mtok,
            };
            Some(Cost {
                price,
                worst_micro_usd: price.cost(
                    worst_case_input_tokens(request.system.len() + request.user.len()),
                    u64::from(request.max_output_tokens),
                ),
            })
        }
    };
    let key = item_key(&bundle);

    let mut rejection = None;
    for attempt in 0..2 {
        let reservation = match (attempt, cost) {
            (0, None) => budget.reserve(now, &key, estimate),
            (_, None) => budget.reserve_retry(now, &key, estimate),
            (0, Some(cost)) => budget.reserve_paid(now, &key, estimate, cost),
            (_, Some(cost)) => budget.reserve_paid_retry(now, &key, estimate, cost),
        };
        let reservation = match reservation {
            Ok(r) => r,
            Err(denied) if attempt == 0 => return skip(SkipReason::Denied(denied), None),
            Err(denied) => {
                // The retry was not paid for: keep the first rejection as the result.
                Stats::update(state, |s| {
                    *s.skipped.entry(denied.label().to_owned()).or_default() += 1
                });
                break;
            }
        };
        Stats::update(state, |s| {
            s.calls += 1;
            if attempt == 1 {
                s.retries += 1;
            }
        });
        let reply = match provider.complete(&request).await {
            Ok(reply) => reply,
            Err(err) => {
                Stats::update(state, |s| {
                    *s.provider_errors.entry(err.label().to_owned()).or_default() += 1
                });
                return Outcome::Failed(Failure::Provider(err));
            }
        };
        budget.settle(reservation, reply.tokens_in, reply.tokens_out);
        match Answer::parse(&reply.content, &bundle) {
            Ok(answer) => {
                let explanation = Explanation::new(
                    bundle_id,
                    now,
                    answer,
                    Tokens {
                        input: reply.tokens_in,
                        output: reply.tokens_out,
                    },
                );
                return match store.append(explanation) {
                    Ok(Ok(stored)) => {
                        Stats::update(state, |s| s.accepted += 1);
                        Outcome::Stored(stored)
                    }
                    Ok(Err(have)) => skip(SkipReason::AlreadyExplained, Some(have.explanation_id)),
                    Err(err) => local(err),
                };
            }
            Err(reject) => rejection = Some(reject),
        }
    }
    let reject = rejection.expect("a loop that ends without a result ended on a rejection");
    Stats::update(state, |s| {
        *s.rejected.entry(reject.code().to_owned()).or_default() += 1
    });
    Outcome::Rejected(reject)
}
