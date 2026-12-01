//! Named roots for artifact manifests.

mod roots;

use std::io;
use std::path::Path;

use oxidepm_adapter_proto::messages::ActorView;
use serde_json::json;

use crate::protect::{self, require_human, usage, Reply};

const HELP: &str = "Usage: oxidepm artifacts root COMMAND\n\
    root add NAME\n\
    root list\n";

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
        _ => Err(usage(HELP)),
    }
}
