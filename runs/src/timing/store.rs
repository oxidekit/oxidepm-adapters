//! The last completed comparison for each name.

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::Path;

use super::PairResult;
use crate::files::{check_private_dir, invalid, open_private, replace_private};

const MAX_RESULT_BYTES: u64 = 512 * 1024;

pub(super) fn save(state: &Path, result: &PairResult) -> io::Result<()> {
    let path = state.join("timing").join(&result.name).join("last.json");
    replace_private(&path, |file| {
        serde_json::to_writer_pretty(&mut *file, result)?;
        file.write_all(b"\n")
    })
}

pub(super) fn show(state: &Path, name: &str) -> io::Result<PairResult> {
    let parent = state.join("timing");
    let dir = parent.join(name);
    check_private_dir(&parent)?;
    check_private_dir(&dir)?;
    let file = open_private(&dir.join("last.json"), OpenOptions::new().read(true))?;
    if file.metadata()?.len() > MAX_RESULT_BYTES {
        return Err(invalid("timing result is too large"));
    }
    Ok(serde_json::from_reader(file.take(MAX_RESULT_BYTES))?)
}
