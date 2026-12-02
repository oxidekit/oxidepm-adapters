use super::{normalize_path, present, token, InputError, ProofClass};
use serde::Deserialize;

pub(super) const MAX_RULES_BYTES: usize = 16 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JudgeRules {
    pub suite: String,
    #[serde(default)]
    pub results_file_required: bool,
    #[serde(default)]
    pub results_newer_than_start: bool,
    #[serde(default)]
    pub max_failed: u64,
    #[serde(default)]
    pub max_errors: u64,
    #[serde(default, deserialize_with = "present")]
    pub min_total: Option<u64>,
    #[serde(default = "default_no_drop")]
    pub no_drop_below_last_pass: bool,
    #[serde(default)]
    pub allow_drop_percent: u8,
    #[serde(default)]
    pub no_survivors: bool,
    #[serde(default)]
    pub required_manifest_entries: Vec<String>,
    pub max_proof_class: ProofClass,
}

fn default_no_drop() -> bool {
    true
}

impl JudgeRules {
    pub fn parse(bytes: &[u8]) -> Result<Self, InputError> {
        if bytes.len() > MAX_RULES_BYTES {
            return Err(InputError::TooLarge);
        }
        let text = std::str::from_utf8(bytes).map_err(|_| InputError::Invalid)?;
        let mut rules: Self = toml::from_str(text).map_err(|_| InputError::Invalid)?;
        token(&rules.suite, "suite", 64).map_err(|_| InputError::Invalid)?;
        if rules.allow_drop_percent > 100 {
            return Err(InputError::Invalid);
        }
        for path in &mut rules.required_manifest_entries {
            *path = normalize_path(path).map_err(|_| InputError::Invalid)?;
        }
        Ok(rules)
    }
}
