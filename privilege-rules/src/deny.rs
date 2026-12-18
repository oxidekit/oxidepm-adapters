const FAMILIES: &[(&str, &[&str])] = &[
    (
        "editor",
        &[
            "vi", "vim", "vimdiff", "nvim", "nano", "emacs", "ed", "ex", "view", "sed",
        ],
    ),
    ("pager", &["less", "more", "most", "man", "pg"]),
    (
        "interpreter",
        &[
            "sh", "bash", "dash", "zsh", "fish", "csh", "ksh", "python", "perl", "ruby", "node",
            "lua", "php", "awk", "gawk", "mawk", "nawk", "expect", "tclsh", "nodejs",
        ],
    ),
    (
        "package manager",
        &[
            "pacman", "yay", "paru", "apt", "apt-get", "dpkg", "dnf", "yum", "rpm", "pip", "pip3",
            "npm", "gem", "cargo",
        ],
    ),
    (
        "command runner",
        &[
            "env", "xargs", "find", "timeout", "nice", "ionice", "stdbuf", "flock", "watch",
            "script", "screen", "tmux", "busybox", "git", "make", "nohup", "setsid", "taskset",
            "bwrap",
        ],
    ),
    (
        "archive or transfer tool",
        &[
            "tar", "rsync", "cpio", "zip", "unzip", "scp", "ssh", "sftp", "ftp", "curl", "wget",
            "nc", "ncat", "socat",
        ],
    ),
    (
        "tracing or debugging tool",
        &["gdb", "strace", "ltrace", "perf", "tcpdump"],
    ),
    (
        "system administration tool",
        &[
            "docker",
            "podman",
            "nsenter",
            "unshare",
            "chroot",
            "mount",
            "umount",
            "systemctl",
            "systemd-run",
            "run0",
            "pkexec",
            "machinectl",
            "busctl",
            "setpriv",
            "capsh",
            "journalctl",
            "su",
            "sudo",
            "doas",
            "visudo",
            "sudoedit",
            "passwd",
            "useradd",
            "usermod",
            "groupadd",
            "crontab",
            "at",
            "kill",
            "killall",
            "pkill",
            "reboot",
            "shutdown",
            "poweroff",
            "halt",
            "openssl",
            "gpg",
        ],
    ),
    (
        "filesystem modification tool",
        &[
            "install", "cp", "mv", "dd", "tee", "chmod", "chown", "chattr", "setfacl", "ln", "rm",
            "mkdir", "rmdir",
        ],
    ),
];

pub(crate) fn family(program: &str) -> Option<&'static str> {
    let program = program.to_ascii_lowercase();
    let basename = program.rsplit('/').find(|part| !part.is_empty())?;
    let base = basename.split('.').next().unwrap_or(basename);
    let library_family = program
        .strip_prefix("/usr/lib/")
        .or_else(|| program.strip_prefix("/usr/libexec/"))
        .and_then(|path| path.split_once('/').map(|(family, _)| family));
    FAMILIES
        .iter()
        .find_map(|(family, names)| {
            names
                .iter()
                .any(|&name| {
                    let version_or_variant = basename.strip_prefix(name).is_some_and(|tail| {
                        tail.is_empty()
                            || tail.starts_with(['.', '-'])
                            || tail.as_bytes()[0].is_ascii_digit()
                    });
                    version_or_variant || library_family == Some(name)
                })
                .then_some(*family)
        })
        .or_else(|| (base.ends_with("sh") || base.starts_with("python")).then_some("interpreter"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_denied_command_has_a_family() {
        for (expected, names) in FAMILIES {
            for name in *names {
                assert_eq!(
                    family(&format!("/fixture/bin/{name}")),
                    Some(*expected),
                    "{name}"
                );
                assert!(family(&format!(
                    "/fixture/bin/{}.sample",
                    name.to_ascii_uppercase()
                ))
                .is_some());
            }
        }
        for (program, expected) in [
            ("/fixture/bin/python3.13", "interpreter"),
            ("/fixture/bin/samplesh", "interpreter"),
            (
                "/usr/libexec/systemctl/sample",
                "system administration tool",
            ),
        ] {
            assert_eq!(family(program), Some(expected));
        }
    }

    #[test]
    fn noexec_bypass_and_exec_wrapper_commands_are_denied() {
        for name in [
            "systemd-run",
            "run0",
            "pkexec",
            "machinectl",
            "busctl",
            "setpriv",
            "capsh",
            "bwrap",
            "mawk",
            "nawk",
            "sed",
            "expect",
            "nohup",
            "setsid",
            "taskset",
        ] {
            assert!(
                family(&format!("/usr/bin/{name}")).is_some(),
                "{name} must be denied"
            );
        }
    }
}
