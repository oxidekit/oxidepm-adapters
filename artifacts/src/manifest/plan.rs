use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use oxidepm_adapter_ledger::files::{invalid, PrivateDir};
use oxidepm_adapter_ledger::journal::hash;
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::hash_file::{self, Failure};
use super::retention::{self, Rule};
use super::rows::{normalize_path, token, valid_hash, ProofClass, Row};
use super::store::Manifest;
use super::{CommandContext, RESULT_ITEMS_BYTES};
use crate::protect::{usage, Judge, Reply};
use crate::resolve::{resolve, Resolved};
use crate::store::{now_ms, Store};

pub(super) const QUARANTINE: &str = ".oxidepm-quarantine";
const DAY: u64 = 24 * 60 * 60 * 1000;
const MAX_ENTRIES: usize = 5_000;
const MAX_PLAN_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Plan {
    pub root: String,
    pub canonical_root: String,
    pub created: u64,
    pub entries: Vec<Entry>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    pub path: String,
    pub sha256: String,
    pub size: u64,
    pub dev: u64,
    pub ino: u64,
    pub mtime: i64,
    pub mtime_nsec: i64,
    age_days: u64,
    pub rule: String,
}

#[derive(Default, Serialize)]
struct Total {
    files: usize,
    bytes: u64,
}

impl Total {
    fn count(&mut self, bytes: u64) -> io::Result<()> {
        self.files += 1;
        self.bytes = self
            .bytes
            .checked_add(bytes)
            .ok_or_else(|| invalid("plan size overflow"))?;
        Ok(())
    }
}

pub(super) struct SavedPlan {
    pub plan: Plan,
    pub digest: String,
}

impl Plan {
    fn totals(&self) -> io::Result<(Total, BTreeMap<&str, Total>)> {
        let mut total = Total::default();
        let mut classes = BTreeMap::<&str, Total>::new();
        for entry in &self.entries {
            total.count(entry.size)?;
            classes.entry(&entry.rule).or_default().count(entry.size)?;
        }
        Ok((total, classes))
    }

    pub fn subject(&self) -> io::Result<String> {
        let (total, _) = self.totals()?;
        Ok(format!(
            "{} files, {} bytes in {}",
            total.files, total.bytes, self.root
        ))
    }

    pub fn check_age(&self, now: u64) -> io::Result<()> {
        if self.created > now || now - self.created > 7 * DAY {
            return Err(usage("prune plan is outside its seven-day lifetime"));
        }
        Ok(())
    }

    fn check_entries(&self) -> io::Result<()> {
        if self.entries.len() > MAX_ENTRIES {
            return Err(invalid("a prune plan may contain at most 5000 files"));
        }
        let mut seen = BTreeSet::new();
        for entry in &self.entries {
            check_path(&entry.path)?;
            if !seen.insert(&entry.path)
                || !valid_hash(&entry.sha256)
                || !(0..1_000_000_000).contains(&entry.mtime_nsec)
            {
                return Err(invalid("invalid or duplicate prune plan entry"));
            }
            token(&entry.rule, "retention class", 32)?;
        }
        Ok(())
    }

    fn reply(&self, id: Option<&str>) -> io::Result<Reply> {
        let (total, classes) = self.totals()?;
        let mut text = if let Some(id) = id {
            format!("Saved prune plan {id}.\n")
        } else {
            "Dry run.\n".into()
        };
        let mut entries = Vec::new();
        for entry in &self.entries {
            let _ = writeln!(
                text,
                "{:?}  {} bytes  {} days  rule {}",
                entry.path, entry.size, entry.age_days, entry.rule
            );
            entries.push(json!({
                "path": entry.path, "size": entry.size, "age_days": entry.age_days,
                "rule": entry.rule,
            }));
        }
        for (class, sum) in &classes {
            let _ = writeln!(text, "{class}  {} files  {} bytes", sum.files, sum.bytes);
        }
        let _ = writeln!(text, "Total  {} files  {} bytes", total.files, total.bytes);
        let data = json!({
            "root": self.root, "dry_run": id.is_none(), "plan_id": id,
            "entries": entries, "classes": classes, "total": total,
        });
        if serde_json::to_vec(&data)?.len() > RESULT_ITEMS_BYTES {
            return Err(usage("the candidate list exceeds the result size limit"));
        }
        Ok(Reply::ok(text, data))
    }
}

pub(super) fn create(ctx: CommandContext<'_>, state: &Path, save: bool) -> io::Result<Reply> {
    let manifest = Manifest::open(ctx.dir, save && !ctx.dry_run)?;
    let rules = retention::read(manifest.dir())?;
    let protections = Store::open(state).read_shared()?;
    let judge = Judge::new(&protections)?;
    let now = now_ms();
    let root = local_root(&ctx.root)?;
    let mut entries = Vec::new();
    for row in select(&manifest.snapshot.rows, &rules, now) {
        if !Path::new(&row.path).starts_with(&ctx.relative_cwd) || check_path(&row.path).is_err() {
            continue;
        }
        if let Some(entry) = inspect(&root, row, now)? {
            let resolved = resolve(&ctx.root, &row.path)?;
            if check_unprotected(&judge, &resolved)? {
                entries.push(entry);
            }
        }
        if entries.len() > MAX_ENTRIES {
            return Err(usage("the candidate list exceeds 5000 files"));
        }
    }
    let plan = Plan {
        root: ctx.name.into(),
        canonical_root: ctx
            .root
            .to_str()
            .ok_or_else(|| invalid("invalid root path"))?
            .into(),
        created: now,
        entries,
    };
    if !save || ctx.dry_run {
        return plan.reply(None);
    }
    let bytes = serde_json::to_vec(&plan)?;
    let digest = hash(&bytes);
    let id = format!("p-{}", &digest[..12]);
    let reply = plan.reply(Some(&id))?;
    let plans = manifest
        .dir()
        .child("plans", true)?
        .ok_or_else(|| invalid("plans directory is missing"))?;
    let name = format!("{id}.json");
    match read_bytes(&plans, &name)? {
        Some(existing) if existing != bytes => return Err(invalid("prune plan id already exists")),
        Some(_) => {}
        None => plans.write_atomic(&name, &bytes)?,
    }
    Ok(reply)
}

fn select<'a>(
    rows: &'a BTreeMap<String, Row>,
    rules: &BTreeMap<String, Rule>,
    now: u64,
) -> Vec<&'a Row> {
    let mut matching: Vec<_> = rows
        .values()
        .filter(|row| rules.contains_key(&row.retention_class))
        .collect();
    matching.sort_unstable_by(|a, b| b.created.cmp(&a.created).then_with(|| a.path.cmp(&b.path)));
    let mut seen = BTreeMap::<&str, u16>::new();
    matching.retain(|row| {
        let rule = &rules[&row.retention_class];
        let rank = seen.entry(&row.retention_class).or_default();
        *rank += 1;
        *rank > rule.keep_last
            && !protected_row(row)
            && rule.kind.is_none_or(|kind| kind == row.kind)
            && now.saturating_sub(row.created) > u64::from(rule.min_age_days) * DAY
    });
    matching.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    matching
}

pub(super) fn local_root(path: &Path) -> io::Result<File> {
    let root = hash_file::open_root(path)?;
    let kind = rustix::fs::fstatfs(&root)?.f_type;
    // A FUSE or 9p mount can represent remote storage. Keep quarantine on local storage.
    if matches!(
        kind as u32,
        0x5346414f | 0x6b414653 // AFS
        | 0x00c36400 | 0x73757245 // Ceph, Coda
        | 0x65735546 | 0x01021997 // FUSE, 9p
        | 0x564c | 0x6969 // NCP, NFS
        | 0x517b | 0xff534d42 | 0xfe534d42 // SMB, CIFS, SMB2
    ) {
        return Err(usage("artifact quarantine needs a local filesystem"));
    }
    Ok(root)
}

pub(super) fn check_unprotected(judge: &Judge<'_>, resolved: &Resolved) -> io::Result<bool> {
    if !resolved.complete {
        return Err(usage(
            "cannot verify protected paths for an incompletely resolved artifact",
        ));
    }
    Ok(judge.find(resolved).is_none())
}

pub(super) fn protected_row(row: &Row) -> bool {
    row.protected
        || matches!(
            row.proof_class,
            ProofClass::PlayerSeen | ProofClass::OwnerSeen
        )
}

fn inspect(root: &File, row: &Row, now: u64) -> io::Result<Option<Entry>> {
    let file = match hash_file::open(root, &row.path, OFlags::PATH) {
        Ok(file) => file,
        Err(Failure::Missing | Failure::NotRegular) => return Ok(None),
        Err(error) => return Err(error.error(&row.path)),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() != row.size {
        return Ok(None);
    }
    Ok(Some(Entry {
        path: row.path.clone(),
        sha256: row.sha256.clone(),
        size: row.size,
        dev: meta.dev(),
        ino: meta.ino(),
        mtime: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
        age_days: (now - row.created) / DAY,
        rule: row.retention_class.clone(),
    }))
}

pub(super) fn valid_id(id: &str) -> bool {
    id.strip_prefix("p-").is_some_and(|hex| {
        hex.len() == 12
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

pub(super) fn check_path(path: &str) -> io::Result<()> {
    if normalize_path(path)? != path || path.split('/').next() == Some(QUARANTINE) {
        return Err(usage("invalid quarantine or prune path"));
    }
    Ok(())
}

pub(super) fn read(
    dir: &PrivateDir,
    root: &Path,
    root_name: &str,
    id: &str,
) -> io::Result<SavedPlan> {
    if !valid_id(id) {
        return Err(usage("a prune plan id is required"));
    }
    let missing = || usage(format!("no prune plan {id}"));
    let plans = dir.child("plans", false)?.ok_or_else(missing)?;
    let bytes = read_bytes(&plans, &format!("{id}.json"))?.ok_or_else(missing)?;
    let digest = hash(&bytes);
    if digest[0..12] != id[2..] {
        return Err(invalid("prune plan digest does not match its id"));
    }
    let plan: Plan = serde_json::from_slice(&bytes)?;
    if plan.root != root_name || Path::new(&plan.canonical_root).as_os_str() != root.as_os_str() {
        return Err(invalid("prune plan has a different root"));
    }
    plan.check_entries()?;
    Ok(SavedPlan { plan, digest })
}

fn read_bytes(plans: &PrivateDir, name: &str) -> io::Result<Option<Vec<u8>>> {
    let Some(file) = plans.file(name, OFlags::RDONLY)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(MAX_PLAN_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PLAN_BYTES {
        return Err(invalid("prune plan is too large"));
    }
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::rows::Kind;

    #[test]
    fn selection_uses_creation_time_and_keeps_the_newest_rows_of_the_whole_class() {
        let now = 100 * DAY;
        let policy = |class: &str, keep_last, kind| Rule {
            class: class.into(),
            min_age_days: 10,
            keep_last,
            kind,
        };
        let rules = BTreeMap::from([
            ("cache".into(), policy("cache", 2, Some(Kind::Log))),
            ("other".into(), policy("other", 0, None)),
        ]);
        let row = |path: &str, age, retention_class: &str, kind| Row {
            path: path.into(),
            sha256: hash(b""),
            size: 0,
            kind,
            lane: "default".into(),
            created: now - age * DAY,
            retention_class: retention_class.into(),
            proof_class: ProofClass::Compiled,
            protected: false,
            note: None,
        };
        let rows = [
            row("newest-kind", 1, "cache", Kind::Build),
            row("newest-log", 11, "cache", Kind::Log),
            row("oldest-log", 20, "cache", Kind::Log),
            row("old-build", 30, "cache", Kind::Build),
            row("threshold", 10, "other", Kind::Log),
            row("old-other", 11, "other", Kind::Log),
            row("no-rule", 50, "unused", Kind::Log),
        ]
        .into_iter()
        .map(|row| (row.path.clone(), row))
        .collect();
        let selected: Vec<_> = select(&rows, &rules, now)
            .into_iter()
            .map(|row| row.path.as_str())
            .collect();
        assert_eq!(selected, ["old-other", "oldest-log"]);
    }

    #[test]
    fn plans_expire_after_seven_days() {
        let plan = Plan {
            root: "root".into(),
            canonical_root: "/root".into(),
            created: DAY,
            entries: Vec::new(),
        };
        assert!(plan.check_age(DAY - 1).is_err());
        assert!(plan.check_age(8 * DAY).is_ok());
        assert!(plan.check_age(8 * DAY + 1).is_err());
    }

    #[test]
    fn incomplete_path_resolution_fails_closed_for_prune() {
        let empty = crate::store::List::default();
        let judge = Judge::new(&empty).unwrap();
        let incomplete = Resolved {
            lexical: "/data/link/file".into(),
            real: "/data/link/file".into(),
            complete: false,
        };
        assert!(check_unprotected(&judge, &incomplete).is_err());

        let complete = Resolved {
            lexical: "/data/file".into(),
            real: "/data/file".into(),
            complete: true,
        };
        assert!(check_unprotected(&judge, &complete).unwrap());
    }
}
