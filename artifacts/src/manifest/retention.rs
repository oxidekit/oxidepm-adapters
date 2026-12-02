use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{self, Read};

use oxidepm_adapter_ledger::files::{invalid, PrivateDir};
use oxidepm_adapter_proto::messages::ActorView;
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::roots::{lock, MANIFEST_LOCK};
use super::rows::{token, Kind};
use super::CommandContext;
use crate::protect::{require_human, usage, Reply};

const FILE: &str = "retention.toml";
const MAX_RULES: usize = 32;
const MAX_RULE_BYTES: u64 = 16 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Rule {
    pub class: String,
    pub min_age_days: u16,
    pub keep_last: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<Kind>,
}

impl Rule {
    fn validate(&self) -> io::Result<()> {
        token(&self.class, "retention class", 32)?;
        if !(1..=3650).contains(&self.min_age_days) {
            return Err(usage("--min-age-days must be between 1 and 3650"));
        }
        if self.keep_last > 1000 {
            return Err(usage("--keep-last must be between 0 and 1000"));
        }
        Ok(())
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Retention {
    #[serde(default)]
    rules: Vec<Rule>,
}

pub(super) fn read(dir: &PrivateDir) -> io::Result<BTreeMap<String, Rule>> {
    let Some(file) = dir.file(FILE, OFlags::RDONLY)? else {
        return Ok(BTreeMap::new());
    };
    let mut text = String::new();
    file.take(MAX_RULE_BYTES + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_RULE_BYTES {
        return Err(invalid("retention rules file is too large"));
    }
    let retention: Retention = toml::from_str(&text).map_err(|error| invalid(error.to_string()))?;
    let mut rules = BTreeMap::new();
    for rule in retention.rules {
        rule.validate()
            .map_err(|error| invalid(error.to_string()))?;
        if rules.insert(rule.class.clone(), rule).is_some() {
            return Err(invalid("duplicate retention class"));
        }
    }
    if rules.len() > MAX_RULES {
        return Err(invalid("too many retention rules"));
    }
    Ok(rules)
}

pub(super) fn execute(ctx: CommandContext<'_>, actor: &ActorView) -> io::Result<Reply> {
    require_human(actor, "manage retention rules")?;
    let args = &ctx.args;
    let command = match args.paths.as_slice() {
        ["list"] if args.options.len() == 1 => Command::List,
        ["set", class] => {
            let rule = Rule {
                class: (*class).into(),
                min_age_days: number(args.value("--min-age-days"), "--min-age-days")?,
                keep_last: number(args.value("--keep-last").or(Some("0")), "--keep-last")?,
                kind: args.parse_value("--kind")?,
            };
            rule.validate()?;
            Command::Set(rule)
        }
        ["remove", class] if args.options.len() == 1 => {
            token(class, "retention class", 32)?;
            Command::Remove(class)
        }
        _ => return Err(usage("use retention set CLASS --min-age-days N [--keep-last K] [--kind K], retention list or retention remove CLASS")),
    };
    let write = !ctx.dry_run && !matches!(command, Command::List);
    let _lock = lock(&ctx.dir, MANIFEST_LOCK, write, false)?
        .ok_or_else(|| invalid("manifest lock is missing"))?;
    let mut rules = read(&ctx.dir)?;

    let text = match command {
        Command::List => describe(&rules),
        Command::Set(rule) => {
            if rules.len() == MAX_RULES && !rules.contains_key(&rule.class) {
                return Err(usage(format!(
                    "at most {MAX_RULES} retention rules are allowed"
                )));
            }
            let class = rule.class.clone();
            rules.insert(class.clone(), rule);
            let verb = if ctx.dry_run { "Would set" } else { "Set" };
            format!("{verb} retention for {class}.\n")
        }
        Command::Remove(class) => {
            if rules.remove(class).is_none() {
                return Err(usage(format!("no retention rule for {class}")));
            }
            let verb = if ctx.dry_run {
                "Would remove"
            } else {
                "Removed"
            };
            format!("{verb} retention for {class}.\n")
        }
    };
    let rules = rules.into_values().collect();
    let retention = Retention { rules };
    if write {
        let text = toml::to_string(&retention).map_err(io::Error::other)?;
        ctx.dir.write_atomic(FILE, text.as_bytes())?;
    }
    Ok(Reply::ok(
        text,
        json!({"root": ctx.name, "dry_run": ctx.dry_run, "rules": retention.rules}),
    ))
}

enum Command<'a> {
    List,
    Set(Rule),
    Remove(&'a str),
}

fn number(value: Option<&str>, option: &str) -> io::Result<u16> {
    value
        .ok_or_else(|| usage(format!("{option} is required")))?
        .parse()
        .map_err(|_| usage(format!("{option} must be a whole number")))
}

fn describe(rules: &BTreeMap<String, Rule>) -> String {
    if rules.is_empty() {
        return "No retention rules.\n".into();
    }
    let mut text = String::new();
    for rule in rules.values() {
        let _ = writeln!(
            text,
            "{}  older than {} days  keep last {}{}",
            rule.class,
            rule.min_age_days,
            rule.keep_last,
            rule.kind.map_or_else(String::new, |kind| {
                format!(
                    "  kind {}",
                    serde_json::json!(kind).as_str().unwrap_or_default()
                )
            })
        );
    }
    text
}
