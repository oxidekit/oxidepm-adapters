use std::io;
use std::process::Stdio;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

use crate::legacy::ssh::read_output;
use crate::{SshOutput, SshRunner};

pub(super) const LOG_BYTES: usize = 1024 * 1024;

pub(crate) async fn capture(
    program: &std::path::Path,
    argv: &[String],
    limit: usize,
) -> io::Result<(Option<i32>, Vec<u8>)> {
    let mut child = Command::new(program)
        .args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = child
        .stdout
        .take()
        .expect("piped SSH stdout")
        .take(limit as u64 + 1);
    let mut stdout = Vec::new();
    input.read_to_end(&mut stdout).await?;
    if stdout.len() > limit {
        return Err(io::Error::other("device capture exceeded its output limit"));
    }
    Ok((child.wait().await?.code(), stdout))
}

pub(crate) async fn run_listing(
    argv: &[String],
    item: &mut (dyn for<'a> FnMut(&'a [u8]) -> io::Result<()> + Send),
) -> io::Result<SshOutput> {
    // Rsync may escape each filename byte as four printable characters.
    const LINE_BYTES: u64 = 24 * 1024;
    let mut child = Command::new("rsync")
        .args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdout = BufReader::new(child.stdout.take().expect("piped rsync stdout"));
    let stderr = child.stderr.take().expect("piped rsync stderr");
    let listing = async {
        let mut line = Vec::new();
        loop {
            line.clear();
            let bytes = (&mut stdout)
                .take(LINE_BYTES + 1)
                .read_until(b'\n', &mut line)
                .await?;
            if bytes == 0 {
                return Ok(());
            }
            if bytes as u64 > LINE_BYTES || !line.ends_with(b"\n") {
                return Err(io::Error::other(
                    "rsync returned an incomplete itemized line",
                ));
            }
            item(&line)?;
        }
    };
    let (status, (), stderr) = tokio::try_join!(child.wait(), listing, read_output(stderr))?;
    Ok(SshOutput {
        exit_code: status.code(),
        stdout: String::new(),
        stderr,
    })
}

pub(super) async fn resolve_dest(
    ssh: &dyn SshRunner,
    base: &str,
    argv: &[String],
) -> io::Result<String> {
    let output = ssh.run(argv).await?;
    require_success("remote path check", &output)?;
    let path = output.stdout.strip_suffix('\n').unwrap_or(&output.stdout);
    super::spec::guard(base, path)
        .map_err(|_| io::Error::other("destination resolves outside the configured base"))?;
    Ok(path.to_owned())
}

pub(super) fn require_success(step: &str, output: &SshOutput) -> io::Result<()> {
    if output.exit_code == Some(0) {
        return Ok(());
    }
    let hint: String = output
        .stderr
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(200)
        .collect();
    Err(io::Error::other(format!(
        "{step} failed (exit {:?}) {hint}",
        output.exit_code
    )))
}
