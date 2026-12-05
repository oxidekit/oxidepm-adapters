use std::io;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{InvokeParams, InvokeResult, OutputStream};
use oxidepm_adapter_runs_kit::{actor::require_human, approval::HostCall};
use serde_json::json;
use tokio::runtime::Handle;

use crate::docs_publish::process::{PublishRunner, SystemPublish};
use crate::legacy::diff;
use crate::legacy::service::{answer, Emit};
use crate::legacy::ssh::run_program;
use crate::{device, docs_publish, remote_deploy, SshOutput, SshRunner};

pub const NAME: &str = "runs-remote";
const USAGE: &str = "Usage: oxidepm [--dry-run] runs-remote deploy HOST [--cwd DIR] [--branch B] [--restart T] [--post CMD] [--remote-bin P] [--request | --approval ID]\n       oxidepm [--dry-run] runs-remote diff HOST [--cwd DIR] [--count N]\n       oxidepm [--dry-run] runs-remote docs-publish SPEC [--request | --approval ID]\n       oxidepm [--dry-run] runs-remote device PROFILE_SPEC [--request | --approval ID] [--stop-previous]";

pub struct Tools {
    pub ssh: PathBuf,
}

impl Default for Tools {
    fn default() -> Self {
        Self { ssh: "ssh".into() }
    }
}

#[async_trait]
impl SshRunner for Tools {
    async fn run(&self, argv: &[String]) -> io::Result<SshOutput> {
        run_program(&self.ssh, argv).await
    }

    async fn capture(&self, argv: &[String], limit: usize) -> io::Result<(Option<i32>, Vec<u8>)> {
        device::process::capture(&self.ssh, argv, limit).await
    }
}

/// Invoke from a blocking task on a running Tokio runtime.
pub fn invoke(
    runner: &impl SshRunner,
    host: &dyn HostCall,
    state: &Path,
    call: InvokeParams,
    emit: &mut Emit<'_>,
) -> InvokeResult {
    invoke_with_publish(runner, &SystemPublish, host, state, call, emit)
}

pub fn invoke_with_publish(
    runner: &impl SshRunner,
    publish: &impl PublishRunner,
    host: &dyn HostCall,
    state: &Path,
    mut call: InvokeParams,
    emit: &mut Emit<'_>,
) -> InvokeResult {
    if let Err(error) = require_human(&call.actor) {
        emit(OutputStream::Stderr, &error);
        return answer(1, json!({"error": error}));
    }
    let command = call.argv.first().map(String::as_str);
    if matches!(command, Some("-h" | "--help"))
        || matches!(call.argv.as_slice(), [_, flag] if flag == "--help" || flag == "-h")
    {
        emit(OutputStream::Stdout, USAGE);
        return answer(0, json!({"usage": USAGE}));
    }

    let result = match command {
        Some("deploy") => {
            call.argv.remove(0);
            remote_deploy::run(runner, host, state, &call, emit)
        }
        Some("diff") => {
            call.argv.remove(0);
            Handle::current()
                .block_on(diff::run_with_mode(runner, &call, emit, true))
                .map_err(invalid)
        }
        Some("docs-publish") => {
            call.argv.remove(0);
            docs_publish::run(runner, publish, host, state, &call, emit)
        }
        Some("device") => {
            call.argv.remove(0);
            device::run(runner, publish, host, state, &call, emit)
        }
        _ => Err(invalid(
            "Expected a deploy, diff, docs-publish or device subcommand",
        )),
    };
    result.unwrap_or_else(|error| {
        let message = error.to_string();
        let message = &message[..message.floor_char_boundary(2048)];
        emit(OutputStream::Stderr, message);
        let code = if error.kind() == io::ErrorKind::InvalidInput {
            2
        } else {
            1
        };
        answer(code, json!({"error": message}))
    })
}

pub fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}
