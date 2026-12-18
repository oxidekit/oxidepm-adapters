use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use oxidepm_time::{SignedDuration, Timestamp};
use oxidepm_adapter_kit::{
    scrub::{clean_line, digest_hex},
    state::StateDir,
};
use rustix::fs::{openat, renameat_with, Dir, FileType, Mode, OFlags, RenameFlags, CWD};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::rule::{self, Config, Entry, Rule, Rules};
use crate::{shape, Fault, INVALID_NOTE, MAX_RULES, STATE};

const MAX_BYTES: u64 = 4096;
const MAX_FILES: usize = 32;
const INVALID: Fault = (
    "invalid_proposal",
    "Expected a regular proposal file of up to 4096 bytes and a name of up to 40 lowercase letters, digits or dashes.",
);
pub(crate) const EXISTS: Fault = (
    "existing_entry",
    "The draft already exists or the draft limit was reached.",
);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    program: String,
    args: Vec<String>,
    runas: String,
    reason: String,
    ttl_hours: u32,
}

fn valid_name(name: &str) -> bool {
    (1..=40).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

pub(crate) fn id(name: &str) -> Option<String> {
    valid_name(name).then(|| {
        format!(
            "PROPOSAL_{}",
            digest_hex(name.as_bytes())[..23].to_ascii_uppercase()
        )
    })
}

fn open_dir(path: &Path) -> Result<File, Fault> {
    StateDir::open(path).map_err(|_| STATE)?;
    openat(
        CWD,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|_| STATE)
}

fn read(dir: &File, name: &str) -> io::Result<Vec<u8>> {
    let fd = openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let file = File::from(fd);
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    Ok(bytes)
}

pub(crate) fn list(path: &Path) -> Result<Value, Fault> {
    match path.symlink_metadata() {
        Err(error) if crate::is_missing(&error) => return Ok(json!({"proposals": []})),
        Err(_) => return Err(STATE),
        Ok(_) => {}
    }
    let folder = open_dir(path)?;
    let entries = Dir::read_from(&folder).map_err(|_| STATE)?;
    let mut proposals = Vec::new();
    let mut examined = 0;
    for entry in entries {
        let entry = entry.map_err(|_| STATE)?;
        if !matches!(entry.file_type(), FileType::RegularFile | FileType::Unknown) {
            continue;
        }
        let Ok(filename) = entry.file_name().to_str() else {
            continue;
        };
        let Some(name) = filename
            .strip_suffix(".json")
            .filter(|name| valid_name(name))
        else {
            continue;
        };
        let Ok(bytes) = read(&folder, filename) else {
            continue;
        };
        examined += 1;
        if let Ok(proposal) = serde_json::from_slice::<Proposal>(&bytes) {
            proposals.push((name.to_owned(), json!({
            "name": name,
            "program": clean_line(&proposal.program, 1024),
            "args": proposal.args.iter().take(16).map(|arg| clean_line(arg, 200)).collect::<Vec<_>>(),
            "runas": clean_line(&proposal.runas, 32),
            "reason": clean_line(&proposal.reason, 200),
            "ttl_hours": proposal.ttl_hours
            })));
        }
        if examined == MAX_FILES {
            break;
        }
    }
    proposals.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(
        json!({ "proposals": proposals.into_iter().map(|(_, proposal)| proposal).collect::<Vec<_>>() }),
    )
}

pub(crate) fn adopt(
    state: &StateDir,
    path: &Path,
    rules: &mut Rules,
    name: &str,
    tag: &str,
    now: Timestamp,
) -> Result<(Value, String), Fault> {
    let name = name.strip_suffix(".json").unwrap_or(name);
    let id = id(name).ok_or(INVALID)?;
    let folder = open_dir(path)?;
    let filename = format!("{name}.json");
    let bytes = read(&folder, &filename).map_err(|_| INVALID)?;
    let proposal: Proposal = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
    if !(1..=30 * 24).contains(&proposal.ttl_hours) {
        return Err((
            "invalid_expiry",
            "Use a proposal lifetime from 1 to 720 hours.",
        ));
    }
    if !rule::valid_note(tag, 64) || !rule::valid_note(&proposal.reason, 200) {
        return Err(INVALID_NOTE);
    }

    let config = Config::load(state)?;
    let command = Entry {
        id: id.clone(),
        program: proposal.program,
        args: proposal.args,
        run_as: proposal.runas,
    };
    command.validate()?;
    let rule = Rule {
        grantee: config.grantee.clone(),
        command,
        tag: tag.into(),
        reason: proposal.reason,
        expires: now + SignedDuration::from_hours(i64::from(proposal.ttl_hours)),
        proposal: Some(name.into()),
        approval_id: None,
    };
    shape::render(&config.grantee, &[&rule])?;
    if rules.0.len() >= MAX_RULES
        || rules.0.contains_key(&id)
        || config.find(&id).is_some()
        || rules
            .0
            .values()
            .any(|existing| rule.command.same_action(&existing.command))
    {
        return Err(EXISTS);
    }

    let archive = open_dir(&path.join("adopted"))?;
    renameat_with(
        &folder,
        &filename,
        &archive,
        &filename,
        RenameFlags::NOREPLACE,
    )
    .map_err(|_| STATE)?;
    let result = (|| {
        if read(&archive, &filename).map_err(|_| INVALID)? != bytes {
            return Err(INVALID);
        }
        archive.sync_all().map_err(|_| STATE)?;
        folder.sync_all().map_err(|_| STATE)?;
        let metadata = rule.metadata(now);
        rules.0.insert(id, rule);
        rules.save(state)?;
        Ok((metadata, digest_hex(&bytes)))
    })();
    if result.is_err() {
        // Leave an archived copy if the pending name has been filled in the meantime.
        let _ = renameat_with(
            &archive,
            &filename,
            &folder,
            &filename,
            RenameFlags::NOREPLACE,
        );
    }
    result
}
