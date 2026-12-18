//! Resolve a selected envfile key without exposing its value in diagnostics.

use std::fmt;

use oxidepm_core::{envfile, error::Error as CoreError};
use zeroize::{Zeroize, Zeroizing};

use crate::policy::{envfile_key, Backend, Entry};
use crate::state::ReadError;
use crate::{Policy, State, Target, MAX_FILE_BYTES};

/// A value reserved for private delivery. It has no formatting or serialization implementation.
pub struct Secret(Zeroizing<Vec<u8>>);

impl Secret {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The value, for the stdin pipe of an approved command and for redacting its output.
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.0
    }

    #[cfg(test)]
    pub(crate) fn from_bytes(bytes: Vec<u8>) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// Consume the secret into a UTF-8 string for a provider reply, zeroing the backing buffer
    /// if conversion fails.
    pub(crate) fn into_utf8_string(mut self) -> Option<String> {
        let bytes = std::mem::take(&mut *self.0);
        match String::from_utf8(bytes) {
            Ok(value) => Some(value),
            Err(error) => {
                let mut raw = error.into_bytes();
                raw.zeroize();
                None
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendError {
    PolicyDenied,
    BackendUnavailable,
    OutsideState,
    FileMissing,
    FileRefused,
    FileTooLarge,
    InvalidText,
    InvalidEnvfile,
    MissingKey,
    DuplicateKey,
    InvalidValue,
    UnsupportedFormat,
}

impl BackendError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::PolicyDenied => "policy_denied",
            Self::BackendUnavailable => "backend_unavailable",
            Self::OutsideState => "outside_state",
            Self::FileMissing => "file_missing",
            Self::FileRefused => "file_refused",
            Self::FileTooLarge => "file_too_large",
            Self::InvalidText => "invalid_text",
            Self::InvalidEnvfile => "invalid_envfile",
            Self::MissingKey => "missing_key",
            Self::DuplicateKey => "duplicate_key",
            Self::InvalidValue => "invalid_value",
            Self::UnsupportedFormat => "unsupported_format",
        }
    }
}

impl fmt::Display for BackendError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::PolicyDenied => "The reference, purpose, or target is outside policy.",
            Self::BackendUnavailable => "The selected backend is unavailable.",
            Self::OutsideState => {
                "The source must be a file directly in the adapter state directory."
            }
            Self::FileMissing => "The private source file is missing.",
            Self::FileRefused => {
                "The source must be a readable owner-owned regular file with mode 0600."
            }
            Self::FileTooLarge => "The source exceeds 64 KiB.",
            Self::InvalidText => "The source must be UTF-8.",
            Self::InvalidEnvfile => "The source contains invalid envfile syntax.",
            Self::MissingKey => "The selected key is missing.",
            Self::DuplicateKey => "The selected key occurs more than once.",
            Self::InvalidValue => "The selected value is empty, too short, or contains NUL.",
            Self::UnsupportedFormat => {
                "The selected key must appear on a simple unquoted KEY=value line."
            }
        })
    }
}

impl std::error::Error for BackendError {}

impl Policy<'_> {
    /// Resolve a reference permitted by this exact policy snapshot.
    pub fn read_envfile(
        &self,
        reference: &str,
        purpose: &str,
        target: Target<'_>,
    ) -> Result<Secret, BackendError> {
        let rule = self
            .matching(reference, purpose, target)
            .ok_or(BackendError::PolicyDenied)?;
        let (path, key) = match rule.backend {
            Backend::Envfile => envfile_key(&rule.key).ok_or(BackendError::BackendUnavailable)?,
            Backend::Pass => return Err(BackendError::BackendUnavailable),
        };
        let name = self
            .state
            .local_entry(path)
            .ok_or(BackendError::OutsideState)?;
        let bytes = self.state.read_private(name).map_err(|error| match error {
            ReadError::Missing => BackendError::FileMissing,
            ReadError::File => BackendError::FileRefused,
            ReadError::TooLarge => BackendError::FileTooLarge,
        })?;
        let text = std::str::from_utf8(&bytes).map_err(|_| BackendError::InvalidText)?;
        read_value(text, key, rule.min_length)
    }
}

fn read_value(text: &str, key: &str, minimum: usize) -> Result<Secret, BackendError> {
    let mut pairs = Zeroizing::new(envfile::parse(text).map_err(|error| {
        if let CoreError::ConfigError(mut message) = error {
            message.zeroize();
        }
        BackendError::InvalidEnvfile
    })?);
    let mut matches = pairs.iter_mut().filter(|(name, _)| name == key);
    let (_, value) = matches.next().ok_or(BackendError::MissingKey)?;
    if matches.next().is_some() {
        return Err(BackendError::DuplicateKey);
    }
    if value.is_empty() || value.len() < minimum || value.as_bytes().contains(&0) {
        return Err(BackendError::InvalidValue);
    }
    Ok(Secret(Zeroizing::new(std::mem::take(value).into_bytes())))
}

/// Verified envfile target ready for single-line replacement during rotation.
pub(crate) struct RotationPlan {
    pub file_name: String,
    pub key: String,
    pub old_value: Zeroizing<Vec<u8>>,
    raw: Zeroizing<Vec<u8>>,
    line_start: usize,
    line_end: usize,
    line_ending: String,
}

impl RotationPlan {
    /// Build the new file bytes with only the target key line replaced.
    pub(crate) fn replace(&self, new_value: &[u8]) -> Result<Zeroizing<Vec<u8>>, BackendError> {
        let mut out = Zeroizing::new(Vec::with_capacity(
            self.raw.len() + new_value.len() + self.key.len() + 4,
        ));
        out.extend_from_slice(&self.raw[..self.line_start]);
        out.extend_from_slice(self.key.as_bytes());
        out.push(b'=');
        out.extend_from_slice(new_value);
        out.extend_from_slice(self.line_ending.as_bytes());
        out.extend_from_slice(&self.raw[self.line_end..]);
        if out.len() > MAX_FILE_BYTES {
            return Err(BackendError::FileTooLarge);
        }
        Ok(out)
    }
}

/// Verify that the policy entry points to a readable state-local envfile containing its key,
/// without exposing or retaining the value.
pub(crate) fn inspect_for_rotate(state: &State, entry: &Entry) -> Result<(), BackendError> {
    let (_, key, bytes) = read_entry_bytes(state, entry)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| BackendError::InvalidText)?;
    let pairs = Zeroizing::new(parse_envfile_silent(text)?);
    let count = pairs.iter().filter(|(name, _)| name == key).count();
    match count {
        0 => Err(BackendError::MissingKey),
        1 => Ok(()),
        _ => Err(BackendError::DuplicateKey),
    }
}

/// Parse the envfile for rotation and require the key to occur exactly once on a simple
/// unquoted `KEY=value` line.
pub(crate) fn plan_rotate(state: &State, entry: &Entry) -> Result<RotationPlan, BackendError> {
    let (file_name, key, raw) = read_entry_bytes(state, entry)?;
    let text = std::str::from_utf8(&raw).map_err(|_| BackendError::InvalidText)?;
    let mut pairs = Zeroizing::new(parse_envfile_silent(text)?);
    let mut matches = pairs.iter_mut().filter(|(name, _)| name == key);
    let (_, parsed_val) = matches.next().ok_or(BackendError::MissingKey)?;
    if matches.next().is_some() {
        return Err(BackendError::DuplicateKey);
    }
    let old_value = Zeroizing::new(std::mem::take(parsed_val).into_bytes());
    drop(pairs);

    if old_value.contains(&b'\n') || old_value.contains(&b'\r') {
        return Err(BackendError::UnsupportedFormat);
    }

    let mut found: Option<(usize, usize, String)> = None;
    let mut offset = 0usize;
    for slice in text.split_inclusive('\n') {
        let start = offset;
        let end = offset + slice.len();
        offset = end;

        let (body, ending) = if let Some(stripped) = slice.strip_suffix("\r\n") {
            (stripped, "\r\n")
        } else if let Some(stripped) = slice.strip_suffix('\n') {
            (stripped, "\n")
        } else {
            (slice, "")
        };

        let trimmed = body.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let without_export = strip_export_prefix(trimmed);
        let Some((lhs, _)) = without_export.split_once('=') else {
            return Err(BackendError::InvalidEnvfile);
        };
        if lhs.trim() != key {
            continue;
        }
        if found.is_some() {
            return Err(BackendError::DuplicateKey);
        }

        // Require a simple unquoted KEY=value line with no prefix, quotes, or inline comment.
        let Some((raw_key, raw_rest)) = body.split_once('=') else {
            return Err(BackendError::UnsupportedFormat);
        };
        let starts_quoted =
            raw_rest.trim_start().starts_with('"') || raw_rest.trim_start().starts_with('\'');
        if raw_key != key
            || starts_quoted
            || raw_rest.trim() != raw_rest
            || has_inline_comment(raw_rest)
            || raw_rest.as_bytes() != old_value.as_slice()
        {
            return Err(BackendError::UnsupportedFormat);
        }
        found = Some((start, end, ending.to_owned()));
    }

    let (line_start, line_end, line_ending) = found.ok_or(BackendError::MissingKey)?;
    Ok(RotationPlan {
        file_name,
        key: key.to_owned(),
        old_value,
        raw,
        line_start,
        line_end,
        line_ending,
    })
}

fn read_entry_bytes<'a>(
    state: &State,
    entry: &'a Entry,
) -> Result<(String, &'a str, Zeroizing<Vec<u8>>), BackendError> {
    let (path, key) = match entry.backend {
        Backend::Envfile => envfile_key(&entry.key).ok_or(BackendError::BackendUnavailable)?,
        Backend::Pass => return Err(BackendError::BackendUnavailable),
    };
    let name = state.local_entry(path).ok_or(BackendError::OutsideState)?;
    let bytes = state.read_private(name).map_err(|error| match error {
        ReadError::Missing => BackendError::FileMissing,
        ReadError::File => BackendError::FileRefused,
        ReadError::TooLarge => BackendError::FileTooLarge,
    })?;
    Ok((name.to_owned(), key, bytes))
}

fn parse_envfile_silent(text: &str) -> Result<Vec<(String, String)>, BackendError> {
    envfile::parse(text).map_err(|error| {
        if let CoreError::ConfigError(mut message) = error {
            message.zeroize();
        }
        BackendError::InvalidEnvfile
    })
}

fn strip_export_prefix(line: &str) -> &str {
    match line.strip_prefix("export") {
        Some(rest) if rest.starts_with(char::is_whitespace) => rest.trim_start(),
        _ => line,
    }
}

fn has_inline_comment(rest: &str) -> bool {
    let bytes = rest.as_bytes();
    bytes
        .windows(2)
        .any(|pair| matches!(pair, [b' ' | b'\t', b'#']))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_exact_multiline_bytes_without_selecting_other_keys() {
        let value = read_value(
            "OTHER=sample-unused\nTOKEN=\"sample\\nvalue\"\n",
            "TOKEN",
            6,
        )
        .unwrap();
        assert_eq!(value.0.as_slice(), b"sample\nvalue");
    }
}
