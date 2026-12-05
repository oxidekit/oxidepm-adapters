mod execute;
mod plan;
pub(crate) mod process;
mod spec;

use std::fs::{File, TryLockError};
use std::future::Future;
use std::io;
use std::path::Path;
use std::time::Duration;

use oxidepm_adapter_proto::messages::{InvokeParams, InvokeResult, OutputStream};
use oxidepm_adapter_runs_kit::approval::{Gate, HostCall};
use serde_json::json;
use tokio::runtime::Handle;
use tokio::time::{timeout_at, Instant};

use self::plan::{Commands, Listing};
use self::spec::{Package, Spec};
use crate::legacy::service::{answer, Emit};
use crate::legacy::shell::shell_quote;
use crate::remote::{invalid, NAME};
use crate::{PublishRunner, SshRunner};

const WALL_SECS: u64 = 880;
pub(crate) const USAGE: &str = "device PROFILE_SPEC [--request | --approval ID] [--stop-previous]";

pub(super) fn run(
    ssh: &impl SshRunner,
    tools: &impl PublishRunner,
    host: &dyn HostCall,
    state: &Path,
    call: &InvokeParams,
    emit: &mut Emit<'_>,
) -> io::Result<InvokeResult> {
    let args = Args::parse(&call.argv, call.dry_run)?;
    let deadline = Instant::now() + Duration::from_secs(WALL_SECS);
    let cwd = Path::new(&call.cwd).canonicalize()?;
    let spec = Spec::load(&cwd, args.path)?;
    let dest = spec.destination()?;
    let package = Package::read(&cwd, &spec)?;
    let mut commands = Commands::new(&spec, &package, &dest);

    // Share the lock with other remote deployments, from the fresh preview to the final record.
    let _lock = if matches!(args.action, Action::Apply(_)) {
        let lock = File::open(state)?;
        match lock.try_lock() {
            Ok(()) => Some(lock),
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::other("another deployment is active"))
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
    } else {
        None
    };

    let plan = Handle::current().block_on(within(deadline, async {
        let mut listing = Listing::default();
        let mut item = |line: &[u8]| listing.item(line);
        let output = tools.rsync_listing(&commands.dry_run, &mut item).await?;
        process::require_success("rsync dry run", &output)?;
        let resolved = process::resolve_dest(ssh, &spec.base, &commands.guard.argv).await?;
        if args.stop {
            commands.stop_at(&spec, &resolved);
        }
        listing.plan(&spec, &dest, &resolved, &package, &commands)
    }))?;
    let mut fields = plan::fields(&plan);
    fields["dry_run"] = json!(true);
    let gate = Gate {
        host,
        adapter: NAME,
        actor: &call.actor,
        dry_run: call.dry_run,
    };

    match args.action {
        Action::Plan => plan::print(&plan, emit),
        Action::Request => {
            let approval = gate.request(
                &plan,
                "Synchronize the package, including listed deletions, and launch it on the device",
            )?;
            let id = approval["id"]
                .as_str()
                .expect("approval ID checked by the gate");
            let approve_command = format!("oxidepm approvals approve {id}");
            let stop = if args.stop { " --stop-previous" } else { "" };
            let deploy_command = format!(
                "oxidepm runs-remote device {} --approval {id}{stop}",
                shell_quote(args.path),
            );
            fields["approval_id"] = json!(id);
            fields["approve_command"] = json!(approve_command);
            fields["deploy_command"] = json!(deploy_command);
            plan::print(&plan, emit);
            emit(OutputStream::Stdout, &approve_command);
            emit(OutputStream::Stdout, &deploy_command);
        }
        Action::Apply(id) => {
            if Package::read(&cwd, &spec)? != package {
                return Err(io::Error::other(
                    "package_dir changed during the device preview",
                ));
            }
            let resolved = plan.fields["resolved_dest"]
                .as_str()
                .expect("resolved destination");
            return execute::Deployment {
                ssh,
                tools,
                commands: &commands,
                plan: &plan,
                state,
                base: &spec.base,
                resolved,
                name: &spec.name,
                deadline,
            }
            .apply(&gate, id, emit);
        }
    }
    Ok(answer(0, fields))
}

async fn within<T>(
    deadline: Instant,
    future: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    timeout_at(deadline, future)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "device operation timed out"))?
}

struct Args<'a> {
    path: &'a str,
    action: Action<'a>,
    stop: bool,
}

enum Action<'a> {
    Plan,
    Request,
    Apply(&'a str),
}

impl<'a> Args<'a> {
    fn parse(argv: &'a [String], dry_run: bool) -> io::Result<Self> {
        let usage = || invalid(format!("Expected {USAGE}"));
        let mut argv = argv.iter().map(String::as_str);
        let path = argv
            .next()
            .filter(|path| !path.starts_with('-'))
            .ok_or_else(usage)?;
        let mut action = Action::Plan;
        let mut stop = false;
        while let Some(flag) = argv.next() {
            match flag {
                "--request" if matches!(action, Action::Plan) => action = Action::Request,
                "--approval" if matches!(action, Action::Plan) => {
                    let id = argv
                        .next()
                        .filter(|id| !id.starts_with('-'))
                        .ok_or_else(usage)?;
                    action = Action::Apply(id);
                }
                "--stop-previous" if !stop => stop = true,
                _ => return Err(usage()),
            }
        }
        if dry_run && !matches!(action, Action::Plan) {
            return Err(invalid("approval commands require a live invocation"));
        }
        Ok(Self { path, action, stop })
    }
}
