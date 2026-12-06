//! Resolve a selected envfile key without exposing its value in diagnostics.

use std::fmt;

use oxidepm_core::{envfile, error::Error as CoreError};
use zeroize::{Zeroize, Zeroizing};

use crate::policy::{envfile_key, Backend};
use crate::state::ReadError;
use crate::{Policy, Target};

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
