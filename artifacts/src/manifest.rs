//! Named roots and the artifact manifest.

mod roots;
mod rows;
mod store;

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use oxidepm_adapter_ledger::journal::hash;
use oxidepm_adapter_proto::messages::ActorView;
use serde_json::json;

use crate::protect::{self, require_human, usage, Reply};
use store::Manifest;

const HELP: &str = "Usage: oxidepm artifacts COMMAND\n\
    root add NAME\n\
    root list\n\
    head --root NAME\n";

pub fn execute(
    state: &Path,
    cwd: &Path,
    actor: &ActorView,
    dry_run: bool,
    args: &[&str],
) -> io::Result<Reply> {
    match args {
        [] | ["help" | "-h" | "--help"] => {
            let help = format!("{HELP}\n{}", protect::HELP);
            Ok(Reply::ok(help.clone(), json!({"usage": help})))
        }
        ["root"] | ["root", "help" | "-h" | "--help"] => {
            Ok(Reply::ok(HELP.into(), json!({"usage": HELP})))
        }
        ["root", "add", name] => {
            require_human(actor, "bind an artifact root")?;
            roots::add(state, cwd, name, dry_run)
        }
        ["root", "list"] => roots::list(state),
        ["head", rest @ ..] => {
            let args = Arguments::parse(rest, &[], &[])?;
            if !args.paths.is_empty() {
                return Err(usage("head takes no paths"));
            }
            let name = args.root()?;
            let (_, _, dir) = roots::select(state, cwd, name)?;
            let manifest = Manifest::open(dir, false)?;
            let head = &manifest.snapshot.head;
            let sha256 = head.sha256.clone().unwrap_or_else(|| hash(b""));
            let evidence = json!({
                "kind": "manifest",
                "ref": format!("{name}/{}", &sha256[..12]),
                "sha256": sha256,
            });
            Ok(Reply::ok(
                format!("{sha256}  {} records\n{evidence}\n", head.records),
                json!({"root": name, "sha256": sha256, "records": head.records, "evidence": evidence}),
            ))
        }
        _ => Err(usage(HELP)),
    }
}

struct Arguments<'a> {
    options: BTreeMap<&'a str, Option<&'a str>>,
    paths: Vec<&'a str>,
}

impl<'a> Arguments<'a> {
    fn parse(args: &[&'a str], values: &[&str], switches: &[&str]) -> io::Result<Self> {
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

    fn value(&self, flag: &str) -> Option<&'a str> {
        self.options.get(flag).copied().flatten()
    }

    fn root(&self) -> io::Result<&'a str> {
        self.value("--root")
            .ok_or_else(|| usage("--root NAME is required"))
    }
}
