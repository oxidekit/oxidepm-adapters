//! The `artifacts protect` verbs.

use std::fmt::Write;
use std::io;
use std::path::Path;

use oxidepm_adapter_proto::messages::{ActorView, InvokeParams};
use oxidepm_adapter_sdk::Host;
use serde_json::{json, Value};

use crate::approvals::{valid_id, RemovalApprovals};
use crate::manifest::ResultPage;
use crate::resolve::{real_path, resolve, Resolved};
use crate::rules::{check_owner, has_wildcard, valid_rule_id, Compiled, Rule};
use crate::store::{Entries, List, Store};

pub const HELP: &str = "Usage: oxidepm artifacts protect COMMAND [ARGUMENTS]\n\
    add PATTERN --reason TEXT [--owner NAME]\n\
    list [--after ID]\n\
    check [--] PATH...\n\
    export\n\
    verify\n\
    remove-request ID\n\
    remove ID APPROVAL_ID\n";

/// Exit code of `protect check` when at least one path is protected.
pub const EXIT_PROTECTED: i32 = 3;

#[derive(Debug)]
pub struct Reply {
    pub text: String,
    pub data: Value,
    pub exit_code: i32,
}

impl Reply {
    pub(crate) fn ok(text: String, data: Value) -> Self {
        Self {
            text,
            data,
            exit_code: 0,
        }
    }
}

pub fn execute(state: &Path, host: &Host, call: &InvokeParams) -> io::Result<Reply> {
    let args: Vec<_> = call.argv.iter().map(String::as_str).collect();
    let store = Store::open(state);
    let actor = &call.actor;
    match args.as_slice() {
        [] | ["help" | "-h" | "--help"] | ["protect"] => Ok(Reply::ok(HELP.into(), json!({"usage": HELP}))),
        ["protect", "add", rest @ ..] => add(&store, actor, call.dry_run, rest),
        ["protect", "list"] => list(&store),
        ["protect", "list", "--after", after] => list_after(&store, Some(after)),
        ["protect", "check", rest @ ..] => check(&store, Path::new(&call.cwd), rest),
        ["protect", "export"] => export(&store),
        ["protect", "verify"] => verify(&store),
        ["protect", "remove-request", id] => {
            let approvals = RemovalApprovals { host };
            remove_request(&store, &approvals, actor, call.dry_run, id)
        }
        ["protect", "remove-request"] | ["protect", "remove"] | ["protect", "remove", _] => {
            Err(usage(
                "removal needs a rule id and an approval: run `protect remove-request ID`, have a person approve it, then `protect remove ID APPROVAL_ID`",
            ))
        }
        ["protect", "remove", id, approval_id] => {
            let approvals = RemovalApprovals { host };
            remove(&store, &approvals, actor, call.dry_run, id, approval_id)
        }
        _ => Err(usage(HELP)),
    }
}

/// Add a rule. A person must run this.
pub fn add(store: &Store, actor: &ActorView, dry_run: bool, args: &[&str]) -> io::Result<Reply> {
    let (mut pattern, mut reason, mut owner) = (None, None, None);
    let mut args = args.iter().copied();
    while let Some(arg) = args.next() {
        match arg {
            "--reason" => reason = Some(args.next().ok_or_else(|| usage("--reason needs a text"))?),
            "--owner" => owner = Some(args.next().ok_or_else(|| usage("--owner needs a name"))?),
            flag if flag.starts_with('-') => return Err(usage(HELP)),
            value if pattern.is_none() => pattern = Some(value),
            _ => return Err(usage("give exactly one pattern")),
        }
    }
    let pattern = pattern.ok_or_else(|| usage("a pattern is required"))?;
    let reason = reason.ok_or_else(|| usage("--reason is required"))?;
    require_human(actor, "add a protected path")?;
    let owner = match owner {
        Some(owner) => {
            check_owner(owner)?;
            owner.to_string()
        }
        None => default_owner(actor),
    };
    let rule = Rule::new(pattern, reason, &owner, crate::store::now_ms())?;
    let record = store.add(rule, &actor_text(&actor.class, &actor.label), dry_run)?;
    let rule = &record.entry.rule;
    let verb = if dry_run {
        "Would protect"
    } else {
        "Protected"
    };
    Ok(Reply::ok(
        format!("{verb} {} as {}\n", rule.pattern, rule.id),
        json!({"dry_run": dry_run, "rule": rule, "record": record}),
    ))
}

pub fn list(store: &Store) -> io::Result<Reply> {
    list_after(store, None)
}

pub fn list_after(store: &Store, after: Option<&str>) -> io::Result<Reply> {
    if let Some(id) = after {
        if !valid_rule_id(id) {
            return Err(usage("not a rule id"));
        }
    }
    let list = store.read()?;
    let mut page = ResultPage::default();
    let mut text = String::new();
    let mut last = None;
    let mut next_after = None;
    for rule in list
        .rules
        .values()
        .filter(|rule| after.is_none_or(|cursor| rule.id.as_str() > cursor))
    {
        if !page.push(serde_json::to_value(rule)?) {
            next_after = last;
            break;
        }
        let _ = writeln!(
            text,
            "{}  {}  {}  {}",
            rule.id, rule.pattern, rule.owner, rule.reason
        );
        last = Some(rule.id.as_str());
    }
    if page.items.is_empty() {
        text.push_str("No protected paths.\n");
    }
    if let Some(cursor) = next_after {
        let _ = writeln!(text, "More rules. Continue with --after {cursor}.");
    }
    Ok(Reply::ok(
        text,
        json!({"rules": page.items, "next_after": next_after}),
    ))
}

/// Judge paths against the list. Exit code 3 means at least one path is protected.
pub fn check(store: &Store, cwd: &Path, args: &[&str]) -> io::Result<Reply> {
    let literal = args.first() == Some(&"--");
    let paths = &args[usize::from(literal)..];
    if paths.is_empty() || (!literal && paths.iter().any(|path| path.starts_with('-'))) {
        return Err(usage("usage: protect check [--] PATH..."));
    }
    let resolved = paths
        .iter()
        .map(|path| resolve(cwd, path))
        .collect::<io::Result<Vec<_>>>()?;
    let list = store.read()?;
    let judge = Judge::new(&list)?;
    let (mut text, mut results, mut any) = (String::new(), Vec::new(), false);
    for (given, path) in paths.iter().zip(&resolved) {
        let hit = judge.find(path);
        any |= hit.is_some();
        let note = if path.complete {
            ""
        } else {
            " (could not be fully resolved)"
        };
        match hit {
            Some(hit) => {
                let _ = writeln!(
                    text,
                    "protected {}  {}  {}{note}",
                    hit.rule.id,
                    path.real.display(),
                    hit.rule.reason
                );
            }
            None => {
                let _ = writeln!(text, "not protected  {}{note}", path.real.display());
            }
        }
        results.push(json!({
            "path": given,
            "resolved": path.real.to_string_lossy(),
            "lexical": path.lexical.to_string_lossy(),
            "complete": path.complete,
            "protected": hit.is_some(),
            "rule": hit.map(|hit| hit.rule.id.clone()),
            "reason": hit.map(|hit| hit.rule.reason.clone()),
            "matched": hit.map(|hit| hit.matched),
        }));
    }
    Ok(Reply {
        text,
        data: json!({"results": results, "protected": any}),
        exit_code: if any { EXIT_PROTECTED } else { 0 },
    })
}

/// The rules as TOML text, in the form `protected.toml` has.
pub fn export(store: &Store) -> io::Result<Reply> {
    let list = store.read()?;
    let text = list.render()?;
    let mut page = ResultPage::default();
    let mut truncated = false;
    for rule in list.rules.values() {
        if !page.push(serde_json::to_value(rule)?) {
            truncated = true;
            break;
        }
    }
    Ok(Reply::ok(
        text,
        json!({
            "rules": page.items,
            "truncated": truncated,
            "total_rules": list.rules.len(),
        }),
    ))
}

pub fn verify(store: &Store) -> io::Result<Reply> {
    let (records, rules) = store.verify()?;
    Ok(Reply::ok(
        format!("ok: {records} records, {rules} rules\n"),
        json!({"records": records, "rules": rules}),
    ))
}

/// Ask for an approval to remove a rule. A person must run this.
pub fn remove_request(
    store: &Store,
    approvals: &RemovalApprovals,
    actor: &ActorView,
    dry_run: bool,
    id: &str,
) -> io::Result<Reply> {
    require_human(actor, "request the removal of a protected path")?;
    require_live(dry_run)?;
    let rule = find_rule(&store.read()?, id)?;
    let approval = approvals.request(&rule)?;
    let approval_id = approval["id"].as_str().unwrap_or_default();
    Ok(Reply::ok(
        format!(
            "Requested approval {approval_id} to remove {}. Approve it with `oxidepm approvals approve {approval_id}`, then run `oxidepm artifacts protect remove {} {approval_id}`.\n",
            rule.id, rule.id
        ),
        json!({"approval": approval, "rule": rule}),
    ))
}

/// Remove a rule with an approved request. A person must run this.
pub fn remove(
    store: &Store,
    approvals: &RemovalApprovals,
    actor: &ActorView,
    dry_run: bool,
    id: &str,
    approval_id: &str,
) -> io::Result<Reply> {
    require_human(actor, "remove a protected path")?;
    require_live(dry_run)?;
    if !valid_rule_id(id) {
        return Err(usage("not a rule id"));
    }
    if !valid_id(approval_id) {
        return Err(usage("a valid approval id is required"));
    }
    let record: Entries = store.remove(id, &actor_text(&actor.class, &actor.label), |rule| {
        approvals.consume(rule, approval_id)
    })?;
    let rule = &record.entry.rule;
    Ok(Reply::ok(
        format!("Removed protection of {} ({})\n", rule.pattern, rule.id),
        json!({"rule": rule, "record": record}),
    ))
}

fn find_rule(list: &List, id: &str) -> io::Result<Rule> {
    if !valid_rule_id(id) {
        return Err(usage("not a rule id"));
    }
    list.rules
        .get(id)
        .cloned()
        .ok_or_else(|| usage(format!("no rule with id {id}")))
}

/// Rules prepared for matching. A rule that names a path is also matched under the real path
/// it resolves to, so a second route to the same directory is covered.
pub(crate) struct Judge<'a> {
    rules: Vec<Prepared<'a>>,
}

struct Prepared<'a> {
    rule: &'a Rule,
    compiled: Compiled,
    alias: Option<Compiled>,
}

#[derive(Clone, Copy)]
pub struct Hit<'a> {
    pub rule: &'a Rule,
    /// Which spelling of the path matched: `resolved` or `given`.
    pub matched: &'static str,
}

impl<'a> Judge<'a> {
    pub(crate) fn new(list: &'a List) -> io::Result<Self> {
        let mut rules = Vec::new();
        for rule in list.rules.values() {
            let alias = if !rule.is_glob() {
                let (real, _) = real_path(Path::new(&rule.pattern));
                (real.as_path() != Path::new(&rule.pattern)).then(|| Compiled::literal(&real))
            } else {
                glob_alias(&rule.pattern)?
            };
            rules.push(Prepared {
                rule,
                compiled: Compiled::new(rule)?,
                alias,
            });
        }
        Ok(Self { rules })
    }

    pub(crate) fn find(&self, path: &Resolved) -> Option<Hit<'a>> {
        self.rules.iter().find_map(|prepared| {
            let matches = |candidate: &Path| {
                prepared.compiled.matches(candidate)
                    || prepared
                        .alias
                        .as_ref()
                        .is_some_and(|alias| alias.matches(candidate))
            };
            let matched = if matches(&path.real) {
                "resolved"
            } else if matches(&path.lexical) {
                "given"
            } else {
                return None;
            };
            Some(Hit {
                rule: prepared.rule,
                matched,
            })
        })
    }
}

fn glob_alias(pattern: &str) -> io::Result<Option<Compiled>> {
    let parts: Vec<&str> = pattern.split('/').filter(|part| !part.is_empty()).collect();
    let Some(first_glob) = parts.iter().position(|part| has_wildcard(part)) else {
        return Ok(None);
    };
    if first_glob == 0 {
        return Ok(None);
    }
    let static_prefix = format!("/{}", parts[..first_glob].join("/"));
    let (real_prefix, _) = real_path(Path::new(&static_prefix));
    if real_prefix.as_path() == Path::new(&static_prefix) {
        return Ok(None);
    }
    Ok(Some(Compiled::prefixed_glob(
        &real_prefix,
        &parts[first_glob..],
    )?))
}

pub(crate) fn require_human(actor: &ActorView, what: &str) -> io::Result<()> {
    if actor.class != "human" {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("only a human actor may {what}"),
        ));
    }
    Ok(())
}

fn require_live(dry_run: bool) -> io::Result<()> {
    if dry_run {
        return Err(usage("removal commands require a live invocation"));
    }
    Ok(())
}

/// `class:label` with the label limited to characters the history accepts.
pub fn actor_text(class: &str, label: &str) -> String {
    let clean: String = label
        .chars()
        .take(64)
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let class = if matches!(class, "human" | "ai" | "adapter" | "system") {
        class
    } else {
        "system"
    };
    format!(
        "{class}:{}",
        if clean.is_empty() { "unknown" } else { &clean }
    )
}

fn default_owner(actor: &ActorView) -> String {
    let label = actor_text("human", &actor.label);
    let label = &label["human:".len()..];
    if label.len() <= 32 && check_owner(label).is_ok() {
        label.into()
    } else {
        "operator".into()
    }
}

pub(crate) fn usage(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}
