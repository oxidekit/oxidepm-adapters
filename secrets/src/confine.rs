//! The confinement of an approved command.
//!
//! A short-lived thread restricts only itself, with a Landlock ruleset and a seccomp filter, and
//! then starts the command, which inherits both. The adapter's other threads keep the adapter's
//! own sandbox. The thread starts nothing else and ends after the one spawn.
//!
//! The command may read the system library directories and its own program file, execute only
//! its program and the program's ELF loader, and write only its private working directory. It
//! cannot create a socket of any family, trace a process or read another process's memory. On a
//! kernel with Landlock ABI 6 or newer it also cannot signal processes outside its own group of
//! restrictions. It can still start copies of its own program; the time limit and the group kill
//! end them.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::mpsc;
use std::thread;

use landlock::{
    Access, AccessFs, AccessNet, BitFlags, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset,
    RulesetAttr, RulesetCreatedAttr, RulesetStatus, Scope, ABI,
};
use seccompiler::{sock_filter, BpfProgram, SeccompAction, SeccompFilter, SeccompRule, TargetArch};

/// The newest Landlock ABI whose rights are asked for. A kernel with an older ABI enforces the
/// rights it has, as long as it has every right in [`required_fs`].
const ABI_NEWEST: ABI = ABI::V9;

/// Files every dynamically linked program reads while it starts.
const LOADER_READ: &[&str] = &[
    "/lib",
    "/lib32",
    "/lib64",
    "/usr",
    "/etc/ld.so.cache",
    "/etc/ld.so.preload",
    "/dev/urandom",
];

const X32_SYSCALL_BIT: u32 = 0x4000_0000;

/// What the command may reach.
pub(crate) struct View {
    /// The program, by its resolved path.
    pub program: PathBuf,
    /// The private working directory.
    pub cwd: PathBuf,
}

/// The ELF loader `program` names, or `None` for a static executable. `Err` when the file is not
/// a 64-bit little-endian ELF executable: a script cannot start, because its interpreter could
/// not be executed.
pub(crate) fn elf_loader(program: &Path) -> io::Result<Option<PathBuf>> {
    let file = File::open(program)?;
    let not_elf = || io::Error::new(io::ErrorKind::InvalidData, "not an ELF executable");
    let mut header = [0u8; 64];
    file.read_exact_at(&mut header, 0).map_err(|_| not_elf())?;
    if &header[..4] != b"\x7fELF" || header[4] != 2 || header[5] != 1 {
        return Err(not_elf());
    }
    let word = |bytes: &[u8]| u64::from_le_bytes(bytes.try_into().unwrap_or([0; 8]));
    let half = |bytes: &[u8]| u64::from(u16::from_le_bytes(bytes.try_into().unwrap_or([0; 2])));
    let table = word(&header[32..40]);
    let entry_size = half(&header[54..56]);
    let entries = half(&header[56..58]);
    if entry_size < 56 || entries > 128 {
        return Err(not_elf());
    }
    for index in 0..entries {
        let mut entry = [0u8; 56];
        let offset = index
            .checked_mul(entry_size)
            .and_then(|delta| table.checked_add(delta))
            .ok_or_else(not_elf)?;
        file.read_exact_at(&mut entry, offset)
            .map_err(|_| not_elf())?;
        // PT_INTERP
        if u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]) != 3 {
            continue;
        }
        let offset = word(&entry[8..16]);
        let size = word(&entry[32..40]);
        if size == 0 || size > 4096 {
            return Err(not_elf());
        }
        let mut name = vec![0u8; size as usize];
        file.read_exact_at(&mut name, offset)
            .map_err(|_| not_elf())?;
        let end = name
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(name.len());
        name.truncate(end);
        let name = String::from_utf8(name).map_err(|_| not_elf())?;
        return Ok(Some(std::fs::canonicalize(name)?));
    }
    Ok(None)
}

/// A thread that has restricted itself to a command's view and waits to start it.
pub(crate) struct Confined {
    start: mpsc::SyncSender<Command>,
    started: mpsc::Receiver<io::Result<Child>>,
}

impl Confined {
    /// Start the thread and restrict it. `Err` when the kernel cannot enforce the file
    /// restrictions or the seccomp filter; nothing runs then.
    pub(crate) fn new(view: View) -> Result<Self, String> {
        Self::targeting(view, ABI_NEWEST)
    }

    /// As [`Confined::new`], asking for no right newer than `target`. Tests pass an older ABI to
    /// take the path that a kernel with that ABI takes.
    fn targeting(view: View, target: ABI) -> Result<Self, String> {
        let loader = elf_loader(&view.program).map_err(|error| error.to_string())?;
        let (ready_tx, ready) = mpsc::sync_channel(1);
        let (start, start_rx) = mpsc::sync_channel::<Command>(1);
        let (started_tx, started) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("secrets-command".into())
            .spawn(move || {
                let restricted = restrict(&view, loader.as_deref(), target);
                let failed = restricted.is_err();
                let _ = ready_tx.send(restricted);
                if failed {
                    return;
                }
                // Dropping the handle without a command ends the thread without a spawn.
                if let Ok(mut command) = start_rx.recv() {
                    let _ = started_tx.send(command.spawn());
                }
            })
            .map_err(|error| error.to_string())?;
        match ready.recv() {
            Ok(Ok(())) => Ok(Self { start, started }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => Err("the confinement thread ended early".into()),
        }
    }

    /// Start `command` from the restricted thread.
    pub(crate) fn spawn(self, command: Command) -> io::Result<Child> {
        self.start
            .send(command)
            .map_err(|_| io::Error::other("the confinement thread ended early"))?;
        self.started
            .recv()
            .map_err(|_| io::Error::other("the confinement thread ended early"))?
    }
}

/// The filesystem rights that decide what the command may read, execute and write, truncation
/// included. They all came with Landlock ABI 3 (Linux 6.2). A kernel that cannot enforce every one
/// of them does not run the command.
///
/// Rights from newer ABIs are asked for only where the kernel has them: TCP (ABI 4), ioctl on
/// devices (ABI 5), abstract unix sockets and signals (ABI 6) and connecting to a pathname unix
/// socket (ABI 9). Without them the command reaches no more sockets, because the seccomp filter
/// stops it creating any. Before ABI 6 it can signal other processes of the same user.
fn required_fs() -> BitFlags<AccessFs> {
    AccessFs::from_all(ABI::V3)
}

/// Restrict the calling thread, and only it.
fn restrict(view: &View, loader: Option<&Path>, target: ABI) -> Result<(), String> {
    landlock(view, loader, target)?;
    seccomp()
}

fn landlock(view: &View, loader: Option<&Path>, target: ABI) -> Result<(), String> {
    let error = |what: &str, cause: &dyn std::fmt::Display| format!("landlock: {what}: {cause}");
    let handled = required_fs() | AccessFs::from_all(target);
    let read = AccessFs::ReadFile | AccessFs::ReadDir;
    let execute = AccessFs::ReadFile | AccessFs::Execute;
    // Connecting to a socket is never allowed, not even in the working directory.
    let mut write = AccessFs::from_write(ABI::V3) | AccessFs::from_write(target) | read;
    write.remove(AccessFs::ResolveUnix);
    let mut rules: Vec<(PathBuf, BitFlags<AccessFs>, bool)> = LOADER_READ
        .iter()
        .map(|path| (PathBuf::from(path), read, false))
        .collect();
    rules.push((
        "/dev/null".into(),
        AccessFs::ReadFile | AccessFs::WriteFile | AccessFs::Truncate | AccessFs::IoctlDev,
        false,
    ));
    rules.push((view.program.clone(), execute, true));
    if let Some(loader) = loader {
        rules.push((loader.to_path_buf(), execute, true));
    }
    rules.push((view.cwd.clone(), write, true));

    let mut ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(required_fs())
        .map_err(|cause| error("cannot handle the filesystem rights", &cause))?
        // Newer rights only where the kernel has them.
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(handled)
        .map_err(|cause| error("cannot handle the newer filesystem rights", &cause))?;
    let network = AccessNet::from_all(target);
    if !network.is_empty() {
        ruleset = ruleset
            .handle_access(network)
            .map_err(|cause| error("cannot handle the network rights", &cause))?;
    }
    let scopes = Scope::from_all(target);
    if !scopes.is_empty() {
        ruleset = ruleset
            .scope(scopes)
            .map_err(|cause| error("cannot scope sockets and signals", &cause))?;
    }
    let mut ruleset = ruleset
        .create()
        .map_err(|cause| error("cannot create the ruleset", &cause))?;
    for (path, access, required) in rules {
        let fd = match PathFd::new(&path) {
            Ok(fd) => fd,
            // A loader file this system does not have opens nothing.
            Err(_) if !required => continue,
            Err(cause) => return Err(error(&format!("cannot open {}", path.display()), &cause)),
        };
        // A rule may hold only handled rights, and on a file only those that apply to files.
        let access = access & handled;
        let access = if std::fs::metadata(&path).is_ok_and(|meta| meta.is_dir()) {
            access
        } else {
            access & AccessFs::from_file(ABI_NEWEST)
        };
        ruleset = ruleset
            .add_rule(PathBeneath::new(fd, access))
            .map_err(|cause| error(&format!("cannot allow {}", path.display()), &cause))?;
    }
    let status = ruleset
        .restrict_self()
        .map_err(|cause| error("cannot restrict the thread", &cause))?;
    // The required rights were a hard requirement above. Anything else asked for may be missing
    // only where the kernel is older than the target.
    let enforced = match status.ruleset {
        RulesetStatus::FullyEnforced => true,
        RulesetStatus::PartiallyEnforced => ABI::from(status.landlock) < target,
        _ => false,
    };
    if !enforced || !status.no_new_privs {
        return Err("landlock: the kernel does not enforce every restriction".into());
    }
    Ok(())
}

/// Calls the command may not make: sockets of any family, tracing, other processes' memory and
/// descriptors, session creation that would leave its process group, and `io_uring`, which could
/// open sockets past this filter.
fn denied_calls() -> Vec<i64> {
    vec![
        libc::SYS_socket,
        libc::SYS_socketpair,
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_pidfd_getfd,
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
        libc::SYS_setsid,
    ]
}

fn arch() -> Option<TargetArch> {
    match std::env::consts::ARCH {
        "x86_64" => Some(TargetArch::x86_64),
        "aarch64" => Some(TargetArch::aarch64),
        _ => None,
    }
}

fn compile(arch: TargetArch) -> Result<BpfProgram, String> {
    let error = |what: &str, cause: &dyn std::fmt::Display| format!("seccomp: {what}: {cause}");
    let rules = denied_calls()
        .into_iter()
        .map(|call| (call, Vec::<SeccompRule>::new()))
        .collect();
    let filter = SeccompFilter::new(
        rules,
        SeccompAction::Allow,
        SeccompAction::Errno(libc::EPERM as u32),
        arch,
    )
    .map_err(|cause| error("cannot build the filter", &cause))?;
    let mut program: BpfProgram = filter
        .try_into()
        .map_err(|cause| error("cannot compile the filter", &cause))?;
    if arch == TargetArch::x86_64 {
        // x32 calls share the audit architecture of x86-64 but have other numbers: deny them all.
        let load_word = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
        let nr_offset = std::mem::offset_of!(libc::seccomp_data, nr) as u32;
        let nr_load = program
            .iter()
            .position(|instruction| instruction.code == load_word && instruction.k == nr_offset)
            .ok_or("seccomp: the compiled filter does not load the call number")?;
        let check = [
            sock_filter {
                code: (libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K) as u16,
                jt: 0,
                jf: 1,
                k: X32_SYSCALL_BIT,
            },
            sock_filter {
                code: (libc::BPF_RET | libc::BPF_K) as u16,
                jt: 0,
                jf: 0,
                k: libc::SECCOMP_RET_ERRNO | libc::EPERM as u32,
            },
        ];
        program.splice(nr_load + 1..nr_load + 1, check);
    }
    Ok(program)
}

fn seccomp() -> Result<(), String> {
    let arch = arch().ok_or("seccomp: no filter for this architecture")?;
    let program = compile(arch)?;
    // Without the flag that synchronises threads, the filter applies to this thread only.
    seccompiler::apply_filter(&program)
        .map_err(|cause| format!("seccomp: cannot install the filter: {cause}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_loader_of_a_dynamic_program_is_found_and_a_script_is_refused() {
        let me = std::fs::canonicalize("/proc/self/exe").unwrap();
        let loader = elf_loader(&me)
            .unwrap()
            .expect("a dynamic executable names its loader");
        assert!(loader.is_absolute() && loader.exists(), "{loader:?}");
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("script");
        std::fs::write(
            &script,
            b"#!/bin/sh\necho this is a script and not a program\n",
        )
        .unwrap();
        assert!(elf_loader(&script).is_err());
        let tiny = dir.path().join("tiny");
        std::fs::write(&tiny, b"\x7fELF").unwrap();
        assert!(elf_loader(&tiny).is_err());
    }

    #[test]
    fn a_confined_command_runs_in_its_view_only() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("cwd");
        std::fs::create_dir(&cwd).unwrap();
        let outside = dir.path().join("outside");
        std::fs::write(&outside, b"outside").unwrap();
        let bash = std::fs::canonicalize("/bin/bash").unwrap();
        let confined = Confined::new(View {
            program: bash.clone(),
            cwd: cwd.clone(),
        })
        .unwrap();
        let script =
            r#"echo inside > inside; if x=$(< "$1"); then echo read; else echo no-read; fi"#;
        let mut command = Command::new(&bash);
        command
            .args(["-c", script, "probe"])
            .arg(&outside)
            .current_dir(&cwd)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let output = confined.spawn(command).unwrap().wait_with_output().unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout), "no-read\n");
        assert_eq!(std::fs::read(cwd.join("inside")).unwrap(), b"inside\n");
        // This thread was not restricted.
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
    }

    /// `program` confined for each Landlock ABI a kernel may offer, and once unconfined (`None`),
    /// each with a new working directory under `dir`.
    fn each_confinement(program: &Path, dir: &Path) -> Vec<(String, PathBuf, Option<Confined>)> {
        let mut runs = Vec::new();
        for (index, target) in [None, Some(ABI::V3), Some(ABI::V8), Some(ABI_NEWEST)]
            .into_iter()
            .enumerate()
        {
            let cwd = dir.join(format!("cwd-{index}"));
            std::fs::create_dir(&cwd).unwrap();
            let view = || View {
                program: program.to_path_buf(),
                cwd: cwd.clone(),
            };
            let (name, confined) = match target {
                None => ("unconfined".to_string(), None),
                Some(ABI_NEWEST) => ("the newest ABI".to_string(), Some(Confined::new(view()))),
                Some(target) => (
                    format!("{target:?}"),
                    Some(Confined::targeting(view(), target)),
                ),
            };
            let confined =
                confined.map(|result| result.unwrap_or_else(|error| panic!("{name}: {error}")));
            runs.push((name, cwd, confined));
        }
        runs
    }

    fn run(confined: Option<Confined>, mut command: Command) -> String {
        command
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let child = match confined {
            Some(confined) => confined.spawn(command),
            None => command.spawn(),
        };
        let output = child.unwrap().wait_with_output().unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    #[test]
    fn the_rights_that_must_be_enforced_exist_on_older_kernels() {
        let required = required_fs();
        for right in [
            AccessFs::ReadFile,
            AccessFs::ReadDir,
            AccessFs::Execute,
            AccessFs::WriteFile,
            AccessFs::Truncate,
            AccessFs::RemoveFile,
            AccessFs::RemoveDir,
            AccessFs::MakeReg,
            AccessFs::MakeDir,
            AccessFs::MakeSym,
            AccessFs::MakeSock,
            AccessFs::MakeFifo,
            AccessFs::MakeChar,
            AccessFs::MakeBlock,
            AccessFs::Refer,
        ] {
            assert!(required.contains(right), "{right:?} is not required");
        }
        // A kernel without pathname socket rules can still confine a command.
        assert!(AccessFs::from_all(ABI::V3).contains(required));
        assert!(AccessFs::from_all(ABI::V8).contains(required));
    }

    #[test]
    fn a_command_confined_for_an_older_kernel_runs_in_its_view_only() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::write(&outside, b"outside").unwrap();
        let bash = std::fs::canonicalize("/bin/bash").unwrap();
        let other = std::fs::canonicalize("/usr/bin/true").unwrap();
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = tcp.local_addr().unwrap().port().to_string();
        let script = r#"
            echo inside > inside && echo wrote-inside
            if x=$(< "$1"); then echo read-outside; fi
            if { echo new > "$2"; } 2>/dev/null; then echo wrote-outside; fi
            if "$3" 2>/dev/null; then echo ran-other; fi
            if { : 3<>"/dev/tcp/127.0.0.1/$4"; } 2>/dev/null; then echo socket; fi
            echo done"#;
        for (name, cwd, confined) in each_confinement(&bash, dir.path()) {
            let _ = std::fs::remove_file(dir.path().join("new"));
            let mut command = Command::new(&bash);
            command
                .args(["-c", script, "probe"])
                .arg(&outside)
                .arg(dir.path().join("new"))
                .arg(&other)
                .arg(&port)
                .current_dir(&cwd);
            let expected = if confined.is_some() {
                "wrote-inside\ndone\n"
            } else {
                "wrote-inside\nread-outside\nwrote-outside\nran-other\nsocket\ndone\n"
            };
            assert_eq!(run(confined, command), expected, "{name}");
            assert_eq!(std::fs::read(cwd.join("inside")).unwrap(), b"inside\n");
        }
        // This thread was not restricted.
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
    }

    #[test]
    fn on_an_older_kernel_the_command_still_cannot_open_a_socket() {
        let Ok(python) = std::fs::canonicalize("/usr/bin/python3") else {
            eprintln!("skipped: this system has no /usr/bin/python3");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("listening");
        let _unix = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = tcp.local_addr().unwrap().port().to_string();
        let script = r#"
import socket, sys
def attempt(name, make):
    try:
        make()
        print(name, "open")
    except PermissionError:
        print(name, "denied")
    except OSError as error:
        print(name, "error", error.errno)
def unix():
    socket.socket(socket.AF_UNIX, socket.SOCK_STREAM).connect(sys.argv[1])
attempt("unix", unix)
attempt("pair", socket.socketpair)
attempt("tcp", lambda: socket.create_connection(("127.0.0.1", int(sys.argv[2]))))
"#;
        for (name, cwd, confined) in each_confinement(&python, dir.path()) {
            let mut command = Command::new(&python);
            command
                .args(["-I", "-c", script])
                .arg(&path)
                .arg(&port)
                .current_dir(&cwd);
            let expected = if confined.is_some() {
                "unix denied\npair denied\ntcp denied\n"
            } else {
                "unix open\npair open\ntcp open\n"
            };
            assert_eq!(run(confined, command), expected, "{name}");
        }
    }

    #[test]
    fn the_filter_compiles_with_the_x32_check_after_the_call_number() {
        let program = compile(TargetArch::x86_64).unwrap();
        let jset = (libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K) as u16;
        assert!(program
            .iter()
            .any(|instruction| instruction.code == jset && instruction.k == X32_SYSCALL_BIT));
        assert!(compile(TargetArch::aarch64).is_ok());
    }

    #[test]
    fn elf_loader_rejects_overflowing_program_header_table_offset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("overflow-elf");
        let mut header = [0u8; 64];
        header[..4].copy_from_slice(b"\x7fELF");
        header[4] = 2;
        header[5] = 1;
        header[32..40].copy_from_slice(&u64::MAX.to_le_bytes());
        header[54..56].copy_from_slice(&56u16.to_le_bytes());
        header[56..58].copy_from_slice(&2u16.to_le_bytes());
        std::fs::write(&path, header).unwrap();
        assert!(elf_loader(&path).is_err());
    }

    #[test]
    fn confined_command_cannot_call_setsid() {
        let Ok(python) = std::fs::canonicalize("/usr/bin/python3") else {
            eprintln!("skipped: this system has no /usr/bin/python3");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let script = r#"
import os, sys
pid = os.fork()
if pid == 0:
    try:
        os.setsid()
        print("setsid ok", flush=True)
    except PermissionError:
        print("setsid denied", flush=True)
    except OSError as error:
        print("setsid error", error.errno, flush=True)
    os._exit(0)
os.waitpid(pid, 0)
"#;
        for (name, cwd, confined) in each_confinement(&python, dir.path()) {
            let mut command = Command::new(&python);
            command.args(["-I", "-c", script]).current_dir(&cwd);
            let expected = if confined.is_some() {
                "setsid denied\n"
            } else {
                "setsid ok\n"
            };
            assert_eq!(run(confined, command), expected, "{name}");
        }
    }
}
