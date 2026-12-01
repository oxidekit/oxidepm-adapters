//! Append transitions for local app runners.

use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::FileExt;

use rustix::fs::{fsync, renameat, OFlags};

use super::{open_private, private_directory, AlertRecord};
use crate::delta::{Item, Subject};
use crate::store::Record;

const SEGMENT_BYTES: u64 = 64 * 1024;

pub fn directory(state: &File) -> io::Result<File> {
    private_directory(state, "inbox")
}

pub fn append(dir: &File, record: &Record) -> io::Result<()> {
    let name = filename(&record.alert.item);
    let line = AlertRecord::new(record).line()?;
    let flags = OFlags::RDWR | OFlags::APPEND | OFlags::CREATE;
    let mut file = open_private(dir, &name, flags)?;
    let bytes = finish_segment(&file)?;
    if bytes + line.len() as u64 > SEGMENT_BYTES {
        renameat(dir, &name, dir, format!("{name}.1"))?;
        fsync(dir)?;
        file = open_private(dir, &name, flags | OFlags::EXCL)?;
    }
    file.write_all(&line)?;
    file.sync_data()?;
    fsync(dir)?;
    Ok(())
}

fn finish_segment(file: &File) -> io::Result<u64> {
    let len = file.metadata()?.len();
    if len > SEGMENT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "inbox segment exceeds its size limit",
        ));
    }
    if len == 0 {
        return Ok(0);
    }
    let mut last = [0];
    file.read_exact_at(&mut last, len - 1)?;
    if last[0] == b'\n' {
        return Ok(len);
    }
    // An interrupted append must not make the next complete transition unreadable.
    let mut bytes = vec![0; len as usize];
    file.read_exact_at(&mut bytes, 0)?;
    let complete = bytes
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |index| index + 1);
    file.set_len(complete as u64)?;
    file.sync_data()?;
    Ok(complete as u64)
}

fn filename(item: &Item) -> String {
    let Subject::App(id) = item.key.subject else {
        return "_host.jsonl".into();
    };
    let name = &item.sample.label;
    let reserved = name == "_host"
        || name
            .strip_prefix("id-")
            .is_some_and(|id| id.parse::<u32>().is_ok());
    if !reserved
        && (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        format!("{name}.jsonl")
    } else {
        format!("id-{id}.jsonl")
    }
}
