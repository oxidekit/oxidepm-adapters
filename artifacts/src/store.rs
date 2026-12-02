//! Private storage for the protected list.
//!
//! `history.jsonl` is the record of every change, chained by checksum. `protected.toml` is a
//! copy of the list that history produces. Readers replay the history and refuse to answer
//! when the copy differs, so a hand edit of either file never weakens the list quietly.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use oxidepm_adapter_ledger::files::{invalid, open_private, private_dir, write_atomic};
use oxidepm_adapter_ledger::journal::{hash, Journal, Record};
use serde::{Deserialize, Serialize};

use crate::rules::{Rule, MAX_RULES};

const DIR: &str = "protected";
const LIST: &str = "protected.toml";
const HISTORY: &str = "history.jsonl";
const PENDING: &str = "history.pending";
const LOCK: &str = "protected.lock";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Add,
    Remove,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub sequence: u64,
    pub previous_sha256: Option<String>,
    pub operation: Operation,
    pub rule: Rule,
    pub actor: String,
    pub at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

pub type Entries = Record<Entry>;

/// The approval a removal is based on, as reported back by the daemon.
pub struct Approval {
    pub id: String,
    pub decider: String,
}

#[derive(Debug, Default)]
pub struct List {
    pub rules: BTreeMap<String, Rule>,
    pub records: u64,
    last_sha256: Option<String>,
}

impl List {
    fn apply(&mut self, record: Entries, line: &[u8]) -> io::Result<()> {
        let entry = &record.entry;
        if entry.sequence != self.records + 1 || entry.previous_sha256 != self.last_sha256 {
            return Err(invalid("record sequence or previous checksum mismatch"));
        }
        entry.rule.validate()?;
        valid_actor(&entry.actor)?;
        match entry.operation {
            Operation::Add => {
                if entry.approval_id.is_some()
                    || entry.approved_by.is_some()
                    || entry.digest.is_some()
                {
                    return Err(invalid("an add record cannot carry an approval"));
                }
                self.check_add(&entry.rule)?;
                self.rules.insert(entry.rule.id.clone(), entry.rule.clone());
            }
            Operation::Remove => {
                let (Some(id), Some(by), Some(digest)) =
                    (&entry.approval_id, &entry.approved_by, &entry.digest)
                else {
                    return Err(invalid("a remove record needs its approval"));
                };
                valid_approval_id(id)?;
                valid_actor(by)?;
                if self.rules.get(&entry.rule.id) != Some(&entry.rule)
                    || *digest != entry.rule.digest()?
                {
                    return Err(invalid("a remove record does not match its rule"));
                }
                self.rules.remove(&entry.rule.id);
            }
        }
        self.records = entry.sequence;
        self.last_sha256 = Some(hash(line));
        Ok(())
    }

    pub fn check_add(&self, rule: &Rule) -> io::Result<()> {
        if self.rules.contains_key(&rule.id) {
            return Err(input(format!(
                "{} is already protected by rule {}",
                rule.pattern, rule.id
            )));
        }
        if self.rules.len() >= MAX_RULES {
            return Err(input(format!(
                "the list already has the most rules allowed ({MAX_RULES})"
            )));
        }
        Ok(())
    }

    /// The list as it is written to `protected.toml`.
    pub fn render(&self) -> io::Result<String> {
        #[derive(Serialize)]
        struct File<'a> {
            rule: Vec<&'a Rule>,
        }
        toml::to_string(&File {
            rule: self.rules.values().collect(),
        })
        .map_err(io::Error::other)
    }
}

/// Read rules from the text `protected.toml` and `artifacts protect export` produce.
pub fn parse(text: &str) -> io::Result<Vec<Rule>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct File {
        #[serde(default)]
        rule: Vec<Rule>,
    }
    let file: File = toml::from_str(text).map_err(|error| invalid(error.to_string()))?;
    if file.rule.len() > MAX_RULES {
        return Err(invalid("too many rules"));
    }
    for rule in &file.rule {
        rule.validate()?;
    }
    Ok(file.rule)
}

pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn open(state: &Path) -> Self {
        Self {
            dir: state.join(DIR),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Replay the history and check the copy. Nothing is created. When an earlier write was
    /// interrupted, it is completed first.
    pub fn read(&self) -> io::Result<List> {
        match self.read_shared() {
            Err(error) if self.interrupted() => {
                let repaired = self.repair();
                repaired.and_then(|_| self.read_shared()).map_err(|_| error)
            }
            result => result,
        }
    }

    /// Replay both files and report how many records and rules there are.
    pub fn verify(&self) -> io::Result<(u64, usize)> {
        let list = self.read()?;
        Ok((list.records, list.rules.len()))
    }

    pub fn add(&self, rule: Rule, actor: &str, dry_run: bool) -> io::Result<Entries> {
        valid_actor(actor)?;
        let lock = self.lock(!dry_run, !dry_run)?;
        let mut list = match &lock {
            Some(_) if dry_run => {
                let list = self.replay(false)?;
                self.check_copy(&list)?;
                list
            }
            Some(_) => self.replay_locked()?,
            None => List::default(),
        };
        list.check_add(&rule)?;
        let record = Record::new(Entry {
            sequence: list.records + 1,
            previous_sha256: list.last_sha256.clone(),
            operation: Operation::Add,
            rule,
            actor: actor.into(),
            at: now_ms(),
            approval_id: None,
            approved_by: None,
            digest: None,
        })?;
        if !dry_run {
            self.append(&mut list, &record)?;
        }
        Ok(record)
    }

    /// Remove a rule. `consume` runs under the lock, after the rule is found and before the
    /// record is written, so the approval is used for exactly this removal.
    pub fn remove(
        &self,
        id: &str,
        actor: &str,
        consume: impl FnOnce(&Rule) -> io::Result<Approval>,
    ) -> io::Result<Entries> {
        valid_actor(actor)?;
        let _lock = self
            .lock(false, true)?
            .ok_or_else(|| input(format!("no rule with id {id}")))?;
        let mut list = self.replay_locked()?;
        let rule = list
            .rules
            .get(id)
            .cloned()
            .ok_or_else(|| input(format!("no rule with id {id}")))?;
        let approval = consume(&rule)?;
        let record = Record::new(Entry {
            sequence: list.records + 1,
            previous_sha256: list.last_sha256.clone(),
            operation: Operation::Remove,
            actor: actor.into(),
            at: now_ms(),
            approval_id: Some(approval.id),
            approved_by: Some(approval.decider),
            digest: Some(rule.digest()?),
            rule,
        })?;
        self.append(&mut list, &record)?;
        Ok(record)
    }

    pub(crate) fn read_shared(&self) -> io::Result<List> {
        let Some(_lock) = self.lock(false, false)? else {
            return Ok(List::default());
        };
        let list = self.replay(false)?;
        self.check_copy(&list)?;
        Ok(list)
    }

    pub(crate) fn locked_list(&self, live: bool) -> io::Result<(Option<std::fs::File>, List)> {
        let lock = self.lock(live, live)?;
        let Some(lock) = lock else {
            return Ok((None, List::default()));
        };
        let list = if live {
            self.replay_locked()?
        } else {
            let list = self.replay(false)?;
            self.check_copy(&list)?;
            list
        };
        Ok((Some(lock), list))
    }

    fn interrupted(&self) -> bool {
        self.dir.join(PENDING).symlink_metadata().is_ok()
    }

    fn repair(&self) -> io::Result<()> {
        if self.lock(false, true)?.is_some() {
            self.replay_locked()?;
        }
        Ok(())
    }

    /// Replay with recovery of an interrupted append, then make sure the copy matches. An
    /// interrupted write is the only reason the copy may be rewritten from history.
    fn replay_locked(&self) -> io::Result<List> {
        let list = self.replay(true)?;
        if let Err(error) = self.check_copy(&list) {
            if !self.interrupted() {
                return Err(error);
            }
            write_atomic(&self.dir, LIST, list.render()?.as_bytes())?;
        }
        self.journal().clear_stage()?;
        Ok(list)
    }

    fn append(&self, list: &mut List, record: &Entries) -> io::Result<()> {
        let line = record.line()?;
        list.apply(record.clone(), &line)?;
        let journal = self.journal();
        journal.stage_and_append(&line)?;
        write_atomic(&self.dir, LIST, list.render()?.as_bytes())?;
        journal.clear_stage()
    }

    fn replay(&self, recover: bool) -> io::Result<List> {
        let mut list = List::default();
        let journal = self.journal();
        let suffix = journal.replay(recover, |record, line| list.apply(record, line))?;
        journal.append(&suffix)?;
        Ok(list)
    }

    fn check_copy(&self, list: &List) -> io::Result<()> {
        let saved = open_private(&self.dir.join(LIST), OpenOptions::new().read(true))?;
        let saved = match saved {
            Some(mut file) => {
                let mut text = String::new();
                io::Read::read_to_string(&mut file, &mut text)
                    .map_err(|_| invalid("protected.toml is not valid text"))?;
                Some(text)
            }
            None => None,
        };
        let expected = if list.rules.is_empty() && saved.is_none() {
            None
        } else {
            Some(list.render()?)
        };
        if saved != expected {
            return Err(invalid(
                "protected.toml does not match the history: it was edited by hand or is damaged",
            ));
        }
        Ok(())
    }

    fn lock(&self, create: bool, exclusive: bool) -> io::Result<Option<std::fs::File>> {
        if !private_dir(&self.dir, create)? {
            return Ok(None);
        }
        let Some(file) = open_private(
            &self.dir.join(LOCK),
            OpenOptions::new()
                .read(true)
                .write(exclusive)
                .create(create),
        )?
        else {
            return Ok(None);
        };
        if exclusive {
            file.lock()?;
        } else {
            file.lock_shared()?;
        }
        Ok(Some(file))
    }

    fn journal(&self) -> Journal<'_> {
        Journal::path(&self.dir, HISTORY, PENDING, "history")
    }
}

fn valid_actor(actor: &str) -> io::Result<()> {
    let ok = actor.split_once(':').is_some_and(|(class, label)| {
        matches!(class, "human" | "ai" | "adapter" | "system")
            && (1..=64).contains(&label.len())
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-:".contains(&b))
    });
    if ok {
        Ok(())
    } else {
        Err(invalid("invalid actor label"))
    }
}

fn valid_approval_id(id: &str) -> io::Result<()> {
    let ok = id.strip_prefix("apr_").is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    });
    if ok {
        Ok(())
    } else {
        Err(invalid("invalid approval id"))
    }
}

fn input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}
