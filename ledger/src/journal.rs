//! Shared encoding, verification and append recovery for ledger journals.

use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::files::{invalid, open_private, remove_if_present, sync_dir, write_atomic};
use crate::row::MAX_ROW_BYTES;

const MAX_LINE_BYTES: usize = 2 * MAX_ROW_BYTES + 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Record<T> {
    pub entry: T,
    pub sha256: String,
}

impl<T: Serialize> Record<T> {
    pub(crate) fn new(entry: T) -> io::Result<Self> {
        let sha256 = hash(&serde_json::to_vec(&entry)?);
        Ok(Self { entry, sha256 })
    }

    pub(crate) fn line(&self) -> io::Result<Vec<u8>> {
        let mut line = serde_json::to_vec(self)?;
        line.push(b'\n');
        Ok(line)
    }
}

impl<T: DeserializeOwned + Serialize> Record<T> {
    fn decode(line: &[u8]) -> io::Result<Self> {
        let record: Self = serde_json::from_slice(line)?;
        if record.line()? != line || record.sha256 != hash(&serde_json::to_vec(&record.entry)?) {
            return Err(invalid("record checksum or encoding mismatch"));
        }
        Ok(record)
    }
}

pub(crate) struct Journal<'a> {
    pub dir: &'a Path,
    pub file: &'static str,
    pub pending: &'static str,
    pub label: &'static str,
}

impl Journal<'_> {
    pub fn replay<T: DeserializeOwned + Serialize>(
        &self,
        recover: bool,
        mut apply: impl FnMut(Record<T>, &[u8]) -> io::Result<()>,
    ) -> io::Result<Vec<u8>> {
        let mut suffix = Vec::new();
        if let Some(file) = open_private(&self.dir.join(self.file), OpenOptions::new().read(true))?
        {
            let mut reader = BufReader::new(file);
            let mut line = Vec::new();
            for number in 1.. {
                line.clear();
                if reader
                    .by_ref()
                    .take((MAX_LINE_BYTES + 1) as u64)
                    .read_until(b'\n', &mut line)?
                    == 0
                {
                    break;
                }
                if line.len() > MAX_LINE_BYTES {
                    return Err(self.bad_line(number, "record too large"));
                }
                if !line.ends_with(b"\n") {
                    let pending = self
                        .read_pending(&line, recover)?
                        .ok_or_else(|| self.bad_line(number, "incomplete record"))?;
                    suffix.extend_from_slice(&pending[line.len()..]);
                    line = pending;
                }
                let record = Record::decode(&line).map_err(|error| self.bad_line(number, error))?;
                apply(record, &line).map_err(|error| self.bad_line(number, error))?;
            }
        }
        Ok(suffix)
    }

    pub fn stage_and_append(&self, line: &[u8]) -> io::Result<()> {
        write_atomic(self.dir, self.pending, line)?;
        self.append(line)
    }

    pub fn clear_stage(&self) -> io::Result<()> {
        remove_if_present(&self.dir.join(self.pending))
    }

    pub fn append(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut file = open_private(
            &self.dir.join(self.file),
            OpenOptions::new().append(true).create(true),
        )?
        .ok_or_else(|| invalid("ledger directory was removed"))?;
        file.write_all(bytes)?;
        file.sync_data()?;
        sync_dir(self.dir)
    }

    pub fn bad_line(
        &self,
        number: impl std::fmt::Display,
        detail: impl std::fmt::Display,
    ) -> io::Error {
        invalid(format!("{} line {number}: {detail}", self.label))
    }

    fn read_pending(&self, prefix: &[u8], recover: bool) -> io::Result<Option<Vec<u8>>> {
        if !recover {
            return Ok(None);
        }
        let Some(file) = open_private(&self.dir.join(self.pending), OpenOptions::new().read(true))?
        else {
            return Ok(None);
        };
        let mut pending = Vec::new();
        file.take((MAX_LINE_BYTES + 1) as u64)
            .read_to_end(&mut pending)?;
        Ok((pending.len() <= MAX_LINE_BYTES
            && pending.ends_with(b"\n")
            && pending.starts_with(prefix))
        .then_some(pending))
    }
}

pub(crate) fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
