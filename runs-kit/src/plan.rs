//! A stable binding between an approval and the action it covers.

use std::io;

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// A verb's descriptive binding and the data that determines what it will do.
#[derive(Clone, Debug, Serialize)]
pub struct Plan {
    pub kind: String,
    pub subject: String,
    pub fields: Value,
}

impl Plan {
    pub fn new(
        kind: impl Into<String>,
        subject: impl AsRef<str>,
        fields: Value,
    ) -> io::Result<Self> {
        let kind = kind.into();
        check_kind(&kind)?;
        Ok(Self {
            kind,
            subject: clean_text(subject.as_ref(), 256),
            fields,
        })
    }

    /// Hash compact JSON with sorted object keys and arrays in their original order.
    pub fn digest(&self) -> String {
        let kind = Value::String(self.kind.clone());
        let subject = Value::String(self.clean_subject());
        let mut hash = Sha256::new();
        write_object(
            [
                ("fields", &self.fields),
                ("kind", &kind),
                ("subject", &subject),
            ],
            &mut hash,
        );
        format!("{:x}", hash.finalize())
    }

    pub(crate) fn clean_subject(&self) -> String {
        clean_text(&self.subject, 256)
    }
}

pub(crate) fn check_kind(kind: &str) -> io::Result<()> {
    let bytes = kind.as_bytes();
    if kind == "runs.docs-publish"
        || ((3..=32).contains(&bytes.len())
            && bytes[0].is_ascii_lowercase()
            && bytes[1..]
                .iter()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'.'))
    {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid approval kind",
        ))
    }
}

pub(crate) fn clean_text(text: &str, limit: usize) -> String {
    text.chars()
        .filter(|&ch| {
            !ch.is_control()
                && !matches!(
                    ch,
                    '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                )
        })
        .take(limit)
        .collect()
}

fn write_object<'a>(entries: impl IntoIterator<Item = (&'a str, &'a Value)>, hash: &mut Sha256) {
    let mut entries: Vec<_> = entries.into_iter().collect();
    entries.sort_unstable_by_key(|(key, _)| *key);
    hash.update(b"{");
    for (index, (key, value)) in entries.into_iter().enumerate() {
        if index != 0 {
            hash.update(b",");
        }
        serde_json::to_writer(&mut *hash, key).expect("a string serializes to JSON");
        hash.update(b":");
        write_canonical(value, hash);
    }
    hash.update(b"}");
}

fn write_canonical(value: &Value, hash: &mut Sha256) {
    match value {
        Value::Object(object) => write_object(
            object.iter().map(|(key, value)| (key.as_str(), value)),
            hash,
        ),
        Value::Array(array) => {
            hash.update(b"[");
            for (index, element) in array.iter().enumerate() {
                if index != 0 {
                    hash.update(b",");
                }
                write_canonical(element, hash);
            }
            hash.update(b"]");
        }
        scalar => serde_json::to_writer(hash, scalar).expect("a JSON value serializes to JSON"),
    }
}
