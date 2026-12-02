//! Person-supplied verdicts about stored suggestions.

use std::collections::BTreeSet;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::explain::{is_explanation_id, ExplanationStore, GENESIS, MAX_JOURNAL_BYTES};
use crate::fsutil::{read_capped, write_private, Lock};
use crate::model::{hex, Error};

const JOURNAL: &str = "feedback.jsonl";
const LOCK: &str = "feedback.lock";

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Verdict {
    Wrong,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Line {
    prev: String,
    explanation_id: String,
    at: u64,
    verdict: Verdict,
}

impl ExplanationStore {
    /// Verify the feedback chain and return the explanation ids marked wrong.
    pub fn marked_wrong(&self) -> Result<BTreeSet<String>, Error> {
        let _lock = Lock::exclusive(&self.state().join(LOCK))?;
        let (_, ids, _) = load(self.state())?;
        Ok(ids)
    }

    /// Add a verdict once, under the same lock used to read the journal.
    pub fn mark_wrong(&self, id: &str, at: u64) -> Result<bool, Error> {
        if !self
            .list()?
            .iter()
            .any(|record| record.explanation_id == id)
        {
            return Err(Error::Invalid("unknown explanation id".into()));
        }
        let _lock = Lock::exclusive(&self.state().join(LOCK))?;
        let (mut text, ids, prev) = load(self.state())?;
        if ids.contains(id) {
            return Ok(false);
        }
        let line = serde_json::to_string(&Line {
            prev,
            explanation_id: id.into(),
            at,
            verdict: Verdict::Wrong,
        })
        .expect("feedback record serializes");
        text.push_str(&line);
        text.push('\n');
        if text.len() as u64 > MAX_JOURNAL_BYTES {
            return Err(Error::Invalid("feedback journal is full".into()));
        }
        write_private(&self.state().join(JOURNAL), text.as_bytes())?;
        Ok(true)
    }
}

fn load(state: &Path) -> Result<(String, BTreeSet<String>, String), Error> {
    let invalid = || Error::Invalid("feedback journal is not valid".into());
    let bytes = read_capped(&state.join(JOURNAL), MAX_JOURNAL_BYTES)?.unwrap_or_default();
    let text = String::from_utf8(bytes).map_err(|_| invalid())?;
    if !text.is_empty() && !text.ends_with('\n') {
        return Err(invalid());
    }
    let mut prev = GENESIS.to_owned();
    let mut ids = BTreeSet::new();
    for raw in text.lines() {
        let line: Line = serde_json::from_str(raw).map_err(|_| invalid())?;
        if line.prev != prev {
            return Err(Error::Invalid("feedback journal chain is broken".into()));
        }
        if !is_explanation_id(&line.explanation_id) || !ids.insert(line.explanation_id) {
            return Err(invalid());
        }
        prev = hex(&Sha256::digest(raw.as_bytes()));
    }
    Ok((text, ids, prev))
}
