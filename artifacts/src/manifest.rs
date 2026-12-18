//! Named roots and the artifact manifest.

mod add;
pub(crate) mod hash_file;
mod inspect;
mod plan;
mod quarantine;
mod retention;
mod roots;
pub(crate) mod rows;
mod store;
mod verify;

pub(crate) use roots::{lock, read_json};
pub(crate) use store::check_file_capacity;
pub(crate) use verify::required_entries_match;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use oxidepm_adapter_ledger::files::PrivateDir;
use oxidepm_adapter_proto::messages::{ActorView, InvokeParams};
use oxidepm_adapter_sdk::Host;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::protect::{self, require_human, usage, Reply};

// Leave room for the result envelope and cursor in a protocol frame.
const RESULT_ITEMS_BYTES: usize = 192 * 1024;

const HELP: &str = "Usage: oxidepm artifacts COMMAND\n\
    root add NAME\n\
    root list\n\
    add --root NAME PATH... [--kind K] [--lane L] [--class C] [--proof P] [--protected] [--note TEXT] [--update]\n\
    list --root NAME [--lane L] [--class C] [--kind K] [--after PATH]\n\
    show --root NAME PATH\n\
    remove --root NAME PATH\n\
    head --root NAME\n\
    verify --root NAME [--lane L] [--after PATH] [--budget-secs N]\n\
    retention set CLASS --min-age-days N [--keep-last K] [--kind K] --root NAME\n\
    retention list --root NAME\n\
    retention remove CLASS --root NAME\n\
    prune [plan | request PLAN_ID | apply PLAN_ID APPROVAL_ID] --root NAME\n\
    restore PLAN_ID [PATH] --root NAME\n\
    quarantine list --root NAME\n\
    judge RESULT.json --rules judge.toml [--root NAME] [--dry-run]\n\
    judge history [--suite S] [--after N]\n\
    judge verify\n";

pub fn execute(
    state: &Path,
    cwd: &Path,
    actor: &ActorView,
    dry_run: bool,
    args: &[&str],
) -> io::Result<Reply> {
    execute_inner(state, cwd, actor, dry_run, args, None)
}

pub fn execute_relayed(state: &Path, host: &Host, call: &InvokeParams) -> io::Result<Reply> {
    let args: Vec<_> = call.argv.iter().map(String::as_str).collect();
    execute_inner(
        state,
        Path::new(&call.cwd),
        &call.actor,
        call.dry_run,
        &args,
        Some(host),
    )
}

fn execute_inner(
    state: &Path,
    cwd: &Path,
    actor: &ActorView,
    dry_run: bool,
    args: &[&str],
    host: Option<&Host>,
) -> io::Result<Reply> {
    match args {
        [] | ["help" | "-h" | "--help"] => {
            let help = format!("{HELP}\n{}", protect::HELP);
            Ok(Reply::ok(help.clone(), json!({"usage": help})))
        }
        ["judge", rest @ ..] => crate::judge::execute(state, cwd, actor, dry_run, rest),
        ["root"] | ["root", "help" | "-h" | "--help"] => {
            Ok(Reply::ok(HELP.into(), json!({"usage": HELP})))
        }
        ["root", "add", name] => {
            require_human(actor, "bind an artifact root")?;
            roots::add(state, cwd, name, dry_run)
        }
        ["root", "list"] => roots::list(state),
        ["add", rest @ ..] => {
            let args = Arguments::parse(
                rest,
                &["--kind", "--lane", "--class", "--proof", "--note"],
                &["--protected", "--update"],
            )?;
            add::execute(CommandContext::new(state, cwd, args, dry_run)?, actor)
        }
        ["list", rest @ ..] => {
            let args = Arguments::parse(rest, &["--lane", "--class", "--kind", "--after"], &[])?;
            inspect::list(CommandContext::new(state, cwd, args, dry_run)?)
        }
        [command @ ("show" | "remove" | "head"), rest @ ..] => {
            let args = Arguments::parse(rest, &[], &[])?;
            let ctx = CommandContext::new(state, cwd, args, dry_run)?;
            if *command == "head" {
                inspect::head(ctx)
            } else {
                inspect::show_or_remove(ctx, actor, *command == "remove")
            }
        }
        ["verify", rest @ ..] => {
            let args = Arguments::parse(rest, &["--lane", "--after", "--budget-secs"], &[])?;
            verify::execute(CommandContext::new(state, cwd, args, dry_run)?)
        }
        ["retention", rest @ ..] => {
            let args = Arguments::parse(rest, &["--min-age-days", "--keep-last", "--kind"], &[])?;
            retention::execute(CommandContext::new(state, cwd, args, dry_run)?, actor)
        }
        ["prune", rest @ ..] => {
            let args = Arguments::parse(rest, &[], &[])?;
            match args.paths.as_slice() {
                [] | ["plan"] => {
                    let save = !args.paths.is_empty();
                    plan::create(CommandContext::new(state, cwd, args, dry_run)?, state, save)
                }
                ["request", id] => {
                    let id = *id;
                    require_human(actor, "request approval for a prune plan")?;
                    let host = host.ok_or_else(|| usage("prune request needs the daemon"))?;
                    quarantine::request(CommandContext::new(state, cwd, args, dry_run)?, host, id)
                }
                ["apply"] | ["apply", _] => Err(usage("prune apply needs a plan id and an approval id")),
                ["apply", id, approval] => {
                    let (id, approval) = (*id, *approval);
                    require_human(actor, "apply a prune plan")?;
                    let ctx = CommandContext::from_root(state, cwd, args, dry_run)?;
                    let host = host.ok_or_else(|| usage("prune apply needs the daemon"))?;
                    quarantine::apply(ctx, state, host, id, approval)
                }
                _ => Err(usage("use prune, prune plan, prune request PLAN_ID or prune apply PLAN_ID APPROVAL_ID")),
            }
        }
        ["restore", rest @ ..] => {
            require_human(actor, "restore an artifact")?;
            let args = Arguments::parse(rest, &[], &[])?;
            let (id, path) = match args.paths.as_slice() {
                [id] => (*id, None),
                [id, path] => (*id, Some(*path)),
                _ => return Err(usage("use restore PLAN_ID [PATH]")),
            };
            quarantine::restore(
                CommandContext::from_root(state, cwd, args, dry_run)?,
                id,
                path,
            )
        }
        ["quarantine", rest @ ..] => {
            let args = Arguments::parse(rest, &[], &[])?;
            if args.paths != ["list"] {
                return Err(usage("use quarantine list"));
            }
            quarantine::list(CommandContext::new(state, cwd, args, dry_run)?)
        }
        _ => Err(usage(HELP)),
    }
}

struct CommandContext<'a> {
    args: Arguments<'a>,
    name: &'a str,
    root: PathBuf,
    relative_cwd: PathBuf,
    dir: PrivateDir,
    dry_run: bool,
}

impl<'a> CommandContext<'a> {
    fn new(state: &Path, cwd: &Path, args: Arguments<'a>, dry_run: bool) -> io::Result<Self> {
        Self::select(state, cwd, args, dry_run, false)
    }

    fn from_root(state: &Path, cwd: &Path, args: Arguments<'a>, dry_run: bool) -> io::Result<Self> {
        Self::select(state, cwd, args, dry_run, true)
    }

    fn select(
        state: &Path,
        cwd: &Path,
        args: Arguments<'a>,
        dry_run: bool,
        exact: bool,
    ) -> io::Result<Self> {
        let name = args.root()?;
        let (root, relative_cwd, dir) = roots::select(state, cwd, name, exact)?;
        Ok(Self {
            args,
            name,
            root,
            relative_cwd,
            dir,
            dry_run,
        })
    }
}

pub(crate) struct Arguments<'a> {
    options: BTreeMap<&'a str, Option<&'a str>>,
    pub(crate) paths: Vec<&'a str>,
}

impl<'a> Arguments<'a> {
    pub(crate) fn parse(args: &[&'a str], values: &[&str], switches: &[&str]) -> io::Result<Self> {
        let mut options = BTreeMap::new();
        let mut paths = Vec::new();
        let mut args = args.iter().copied();
        while let Some(arg) = args.next() {
            if arg == "--" {
                paths.extend(args);
                break;
            }
            let value = if arg == "--root" || values.contains(&arg) {
                Some(
                    args.next()
                        .ok_or_else(|| usage(format!("{arg} needs a value")))?,
                )
            } else if switches.contains(&arg) {
                None
            } else if arg.starts_with('-') {
                return Err(usage(format!("unknown option {arg:?}")));
            } else {
                paths.push(arg);
                continue;
            };
            if options.insert(arg, value).is_some() {
                return Err(usage(format!("{arg} can only be given once")));
            }
        }
        Ok(Self { options, paths })
    }

    pub(crate) fn value(&self, flag: &str) -> Option<&'a str> {
        self.options.get(flag).copied().flatten()
    }

    pub(crate) fn flag(&self, flag: &str) -> bool {
        self.options.contains_key(flag)
    }

    fn parse_value<T: DeserializeOwned>(&self, flag: &str) -> io::Result<Option<T>> {
        self.value(flag)
            .map(|value| {
                serde_json::from_value(Value::String(value.into()))
                    .map_err(|_| usage(format!("invalid value {value:?} for {flag}")))
            })
            .transpose()
    }

    pub(crate) fn no_paths(&self, command: &str) -> io::Result<()> {
        if !self.paths.is_empty() {
            return Err(usage(format!("{command} takes no paths")));
        }
        Ok(())
    }

    fn after(&self) -> io::Result<Option<String>> {
        self.value("--after").map(rows::normalize_path).transpose()
    }

    fn root(&self) -> io::Result<&'a str> {
        self.value("--root")
            .ok_or_else(|| usage("--root NAME is required"))
    }
}

#[derive(Default)]
pub(crate) struct ResultPage {
    pub(crate) items: Vec<Value>,
    bytes: usize,
}

impl ResultPage {
    pub(crate) fn push(&mut self, item: Value) -> bool {
        let bytes = item.to_string().len() + 1;
        if self.bytes + bytes > RESULT_ITEMS_BYTES {
            return false;
        }
        self.items.push(item);
        self.bytes += bytes;
        true
    }
}
