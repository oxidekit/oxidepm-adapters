use std::ffi::OsStr;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use serde::Serialize;

use crate::advertisement::{monitored, valid_ref};
use crate::git::{as_text, is_oid, Repository};

use super::Failure;

const HEADER_LIMIT: u64 = 256 * 1024;
const HEAD_LIMIT: usize = 64;

#[derive(Serialize)]
pub(super) struct Head {
    pub oid: String,
    pub name: String,
}

pub(super) struct Header {
    pub prerequisites: Vec<String>,
    pub heads: Vec<Head>,
}

impl Header {
    pub fn read(repository: &Repository<'_>, path: &Path) -> Result<Self, Failure> {
        let prerequisites = prerequisites(path)?;
        let heads = repository.run("bundle", [OsStr::new("list-heads"), path.as_os_str()], &[])?;
        let heads: Vec<_> = as_text(&heads)?
            .lines()
            .map(|line| {
                let Some((oid, name)) = line.split_once(' ') else {
                    return Err(Failure::from("invalid bundle ref line"));
                };
                if !is_oid(oid) || !valid_ref(name) || !monitored(name) {
                    return Err(Failure::from(
                        "bundle advertises an unmonitored or invalid ref",
                    ));
                }
                Ok(Head {
                    oid: oid.into(),
                    name: name.into(),
                })
            })
            .collect::<Result<_, _>>()?;
        if heads.is_empty() || heads.len() > HEAD_LIMIT {
            return Err("bundle must advertise between 1 and 64 branches or tags".into());
        }
        let mut names = std::collections::BTreeSet::new();
        if heads.iter().any(|head| !names.insert(&head.name)) {
            return Err("bundle advertises a branch or tag more than once".into());
        }
        Ok(Self {
            prerequisites,
            heads,
        })
    }
}

fn prerequisites(path: &Path) -> Result<Vec<String>, Failure> {
    let mut input = BufReader::new(File::open(path)?).take(HEADER_LIMIT);
    let mut line = Vec::new();
    input.read_until(b'\n', &mut line)?;
    match line.as_slice() {
        b"# v2 git bundle\n" | b"# v3 git bundle\n" => (),
        _ => return Err("unrecognized Git bundle signature".into()),
    }
    let mut prerequisites = Vec::new();
    loop {
        line.clear();
        input.read_until(b'\n', &mut line)?;
        let body = line
            .strip_suffix(b"\n")
            .ok_or("bundle header is truncated or exceeds 256 KiB")?;
        if body.is_empty() {
            return Ok(prerequisites);
        }
        if let Some(prerequisite) = body.strip_prefix(b"-") {
            let oid = prerequisite
                .split(|b| *b == b' ')
                .next()
                .ok_or("invalid bundle prerequisite")?;
            let oid = as_text(oid)?;
            if !is_oid(oid) {
                return Err("invalid bundle prerequisite".into());
            }
            prerequisites.push(oid.to_owned());
        } else if body.starts_with(b"@")
            && !matches!(body, b"@object-format=sha1" | b"@object-format=sha256")
        {
            return Err("bundle requests an unsupported capability".into());
        }
    }
}
