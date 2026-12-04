use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use oxidepm_adapter_kit::scrub::digest_hex;
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

pub const SOCKET_ENV: &str = "OXIDEPM_RELAY_TMUX_SOCKET";
const TIMEOUT: Duration = Duration::from_secs(4);
const FORMAT: &str = "#{pane_id}\t#{pid}\t#{pane_pid}\t#{pane_dead}\t#{pane_in_mode}\t#{pane_input_off}\t#{pane_current_command}\t#{pane_start_command}";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expected {
    pub exe: PathBuf,
    pub argv_contains: Option<String>,
}

impl Expected {
    pub fn valid(&self) -> bool {
        self.exe.is_absolute()
            && self
                .exe
                .file_name()
                .and_then(|name| name.to_str())
                .is_some()
            && self
                .argv_contains
                .as_ref()
                .is_none_or(|arg| !arg.is_empty())
    }
}

pub struct Tmux {
    socket: PathBuf,
    pub endpoint: String,
}

impl Tmux {
    pub fn from_env() -> Option<Self> {
        let socket = PathBuf::from(std::env::var_os(SOCKET_ENV)?);
        if !socket.is_absolute() {
            return None;
        }
        let endpoint = digest_hex(socket.as_os_str().as_encoded_bytes());
        Some(Self { socket, endpoint })
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new("tmux");
        cmd.args(["-N", "-S"])
            .arg(&self.socket)
            .args(args)
            .env_remove("TMUX")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        cmd
    }

    pub async fn foreground(
        &self,
        pane: &str,
        expected: &[Expected],
    ) -> Result<String, &'static str> {
        let output = tokio::time::timeout(TIMEOUT, async {
            let mut child = self
                .command(&["display-message", "-p", "-t", pane, FORMAT])
                .stdout(Stdio::piped())
                .spawn()
                .ok()?;
            let mut bytes = Vec::new();
            child
                .stdout
                .take()?
                .take(16 * 1024 + 1)
                .read_to_end(&mut bytes)
                .await
                .ok()?;
            if bytes.len() > 16 * 1024 || !child.wait().await.ok()?.success() {
                return None;
            }
            String::from_utf8(bytes).ok()
        })
        .await
        .ok()
        .flatten()
        .ok_or("could not inspect the tmux foreground")?;

        let mut fields = output.strip_suffix('\n').unwrap_or(&output).splitn(8, '\t');
        let valid_pid = |field: Option<&str>| {
            field
                .and_then(|pid| pid.parse::<u32>().ok())
                .is_some_and(|pid| pid > 0)
        };
        if fields.next() != Some(pane)
            || !valid_pid(fields.next())
            || !valid_pid(fields.next())
            || fields.next() != Some("0")
            || fields.next() != Some("0")
            || fields.next() != Some("0")
        {
            return Err("tmux foreground is unavailable");
        }
        let command = fields
            .next()
            .filter(|value| !value.is_empty() && !value.contains(char::is_control));
        let start_command = fields.next().ok_or("tmux foreground is unavailable")?;
        if !expected.iter().any(|entry| {
            entry.exe.file_name().and_then(|name| name.to_str()) == command
                && entry
                    .argv_contains
                    .as_ref()
                    .is_none_or(|text| start_command.contains(text))
        }) {
            return Err("tmux foreground does not match the expected command");
        }

        Ok(digest_hex(output.as_bytes()))
    }

    pub async fn paste(
        &self,
        pane: &str,
        recipient: &str,
        expected: &[Expected],
        frame: &[u8],
    ) -> Result<(), &'static str> {
        // Give this transfer its own buffer and stage it over the client's stdin.
        let mut nonce = [0; 16];
        if rustix::rand::getrandom(&mut nonce[..], rustix::rand::GetRandomFlags::empty()).ok()
            != Some(nonce.len())
        {
            return Err("could not prepare a private tmux buffer name");
        }
        let buffer = format!("oxidepm-relay-{:032x}", u128::from_ne_bytes(nonce));
        let loaded = tokio::time::timeout(TIMEOUT, async {
            let mut child = self
                .command(&["load-buffer", "-b", &buffer, "-"])
                .stdin(Stdio::piped())
                .spawn()
                .ok()?;
            let mut stdin = child.stdin.take()?;
            stdin.write_all(frame).await.ok()?;
            drop(stdin);
            child.wait().await.ok().filter(|status| status.success())
        })
        .await
        .ok()
        .flatten()
        .is_some();
        let result = if loaded {
            match self.foreground(pane, expected).await {
                Ok(found) if found == recipient => {
                    // Preserve the single frame and have tmux delete its buffer on success.
                    if self
                        .succeeded(&["paste-buffer", "-drS", "-b", &buffer, "-t", pane])
                        .await
                    {
                        return Ok(());
                    }
                    Err("tmux could not confirm the paste")
                }
                Ok(_) => Err("tmux foreground changed since the relay request"),
                Err(error) => Err(error),
            }
        } else {
            Err("tmux could not load the paste")
        };
        self.succeeded(&["delete-buffer", "-b", &buffer]).await;
        result
    }

    async fn succeeded(&self, args: &[&str]) -> bool {
        tokio::time::timeout(TIMEOUT, async {
            self.command(args).spawn().ok()?.wait().await.ok()
        })
        .await
        .ok()
        .flatten()
        .is_some_and(|status| status.success())
    }
}
