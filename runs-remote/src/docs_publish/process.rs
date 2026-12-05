use std::io;
use std::path::Path;
use std::process::Stdio;

use async_trait::async_trait;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::legacy::ssh::run_program;
use crate::SshOutput;

use super::plan::BODY_LIMIT;

#[async_trait]
pub trait PublishRunner: Sync {
    async fn rsync(&self, argv: &[String]) -> io::Result<SshOutput>;
    async fn curl(&self, argv: &[String]) -> io::Result<CurlOutput>;

    async fn rsync_listing(
        &self,
        argv: &[String],
        item: &mut (dyn for<'a> FnMut(&'a [u8]) -> io::Result<()> + Send),
    ) -> io::Result<SshOutput> {
        let output = self.rsync(argv).await?;
        if output.exit_code == Some(0) {
            for line in output
                .stdout
                .as_bytes()
                .split_inclusive(|&byte| byte == b'\n')
            {
                item(line)?;
            }
        }
        Ok(output)
    }
}

pub struct CurlOutput {
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
}

pub(crate) struct SystemPublish;

#[async_trait]
impl PublishRunner for SystemPublish {
    async fn rsync(&self, argv: &[String]) -> io::Result<SshOutput> {
        run_program(Path::new("rsync"), argv).await
    }

    async fn curl(&self, argv: &[String]) -> io::Result<CurlOutput> {
        run_curl(Path::new("curl"), argv).await
    }

    async fn rsync_listing(
        &self,
        argv: &[String],
        item: &mut (dyn for<'a> FnMut(&'a [u8]) -> io::Result<()> + Send),
    ) -> io::Result<SshOutput> {
        crate::device::process::run_listing(argv, item).await
    }
}

pub async fn run_curl(program: &Path, argv: &[String]) -> io::Result<CurlOutput> {
    const OUTPUT_LIMIT: u64 = BODY_LIMIT as u64 + 3;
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
        .expect("piped curl stdout")
        .take(OUTPUT_LIMIT + 1);
    let mut stdout = Vec::new();
    input.read_to_end(&mut stdout).await?;
    if stdout.len() as u64 > OUTPUT_LIMIT {
        child.kill().await?;
        return Err(io::Error::other("curl exceeded its output limit"));
    }
    Ok(CurlOutput {
        exit_code: child.wait().await?.code(),
        stdout,
    })
}
