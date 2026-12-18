use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use oxidepm_adapter_kit::scrub::digest_hex;
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

pub const SOCKET_ENV: &str = "OXIDEPM_RELAY_TMUX_SOCKET";
const TIMEOUT: Duration = Duration::from_secs(4);
const META_FORMAT: &str =
    "#{pane_id}\t#{pid}\t#{pane_pid}\t#{pane_dead}\t#{pane_in_mode}\t#{pane_input_off}";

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
    #[cfg(test)]
    program: PathBuf,
}

impl Tmux {
    pub fn from_env() -> Option<Self> {
        let socket = PathBuf::from(std::env::var_os(SOCKET_ENV)?);
        if !socket.is_absolute() {
            return None;
        }
        let endpoint = digest_hex(socket.as_os_str().as_encoded_bytes());
        Some(Self {
            socket,
            endpoint,
            #[cfg(test)]
            program: PathBuf::from("tmux"),
        })
    }

    fn command(&self, args: &[&str]) -> Command {
        #[cfg(test)]
        let mut cmd = Command::new(&self.program);
        #[cfg(not(test))]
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

    async fn display(&self, pane: &str, format: &str) -> Result<String, &'static str> {
        let output = tokio::time::timeout(TIMEOUT, async {
            let mut child = self
                .command(&["display-message", "-p", "-t", pane, format])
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
        Ok(output.strip_suffix('\n').unwrap_or(&output).to_owned())
    }

    pub async fn foreground(
        &self,
        pane: &str,
        expected: &[Expected],
    ) -> Result<String, &'static str> {
        // Query pane metadata, current command, and start command separately so a tab or
        // other control character in one field cannot split into another.
        let meta = self.display(pane, META_FORMAT).await?;
        let command = self.display(pane, "#{pane_current_command}").await?;
        let start_command = self.display(pane, "#{pane_start_command}").await?;
        let meta_after = self.display(pane, META_FORMAT).await?;
        if meta_after != meta {
            return Err("tmux foreground is unavailable");
        }

        let mut fields = meta.split('\t');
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
            || fields.next().is_some()
        {
            return Err("tmux foreground is unavailable");
        }
        if command.is_empty()
            || command.contains(char::is_control)
            || start_command.contains(char::is_control)
        {
            return Err("tmux foreground is unavailable");
        }
        if !expected.iter().any(|entry| {
            entry.exe.file_name().and_then(|name| name.to_str()) == Some(command.as_str())
                && entry
                    .argv_contains
                    .as_ref()
                    .is_none_or(|text| start_command.contains(text))
        }) {
            return Err("tmux foreground does not match the expected command");
        }

        let canonical = format!("{meta}\0{command}\0{start_command}");
        Ok(digest_hex(canonical.as_bytes()))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fake_tmux(dir: &std::path::Path, current_cmd: &str, start_cmd: &str) -> Tmux {
        let script_path = dir.join("fake-tmux");
        // Substitute tmux format placeholders in the last argument (the format string)
        // using Python so arbitrary tab/control characters are preserved verbatim.
        let script = format!(
            "#!/usr/bin/env python3\n\
import sys\n\
fmt = sys.argv[-1]\n\
out = (fmt\n\
    .replace('#{{pane_id}}', '%0')\n\
    .replace('#{{pid}}', '100')\n\
    .replace('#{{pane_pid}}', '101')\n\
    .replace('#{{pane_dead}}', '0')\n\
    .replace('#{{pane_in_mode}}', '0')\n\
    .replace('#{{pane_input_off}}', '0')\n\
    .replace('#{{pane_current_command}}', {current_cmd:?})\n\
    .replace('#{{pane_start_command}}', {start_cmd:?}))\n\
sys.stdout.write(out + '\\n')\n"
        );
        std::fs::write(&script_path, script).unwrap();
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = dir.join("tmux.sock");
        Tmux {
            endpoint: digest_hex(socket.as_os_str().as_encoded_bytes()),
            socket,
            program: script_path,
        }
    }

    #[tokio::test]
    async fn tab_in_pane_current_command_cannot_spoof_command_or_argv() {
        let dir = tempfile::tempdir().unwrap();
        let tmux = fake_tmux(dir.path(), "cat\t--flag", "/usr/bin/python3 other.py");
        let expected = [Expected {
            exe: PathBuf::from("/usr/bin/cat"),
            argv_contains: Some("--flag".into()),
        }];
        let result = tmux.foreground("%0", &expected).await;
        assert!(
            result.is_err(),
            "tab in pane_current_command must not spoof exe or argv_contains: {result:?}"
        );
    }

    #[tokio::test]
    async fn control_chars_in_start_command_are_rejected_and_clean_match_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let expected = [Expected {
            exe: PathBuf::from("/usr/bin/dd"),
            argv_contains: Some("bs=1".into()),
        }];

        let dirty = fake_tmux(dir.path(), "dd", "/bin/sh\t-c dd bs=1");
        assert!(dirty.foreground("%0", &expected).await.is_err());

        let clean = fake_tmux(dir.path(), "dd", "/bin/sh -c dd bs=1");
        let digest = clean.foreground("%0", &expected).await.unwrap();
        assert_eq!(digest.len(), 64);
    }
}
