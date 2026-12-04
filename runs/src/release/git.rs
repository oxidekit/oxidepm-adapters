use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::time::Instant;

use crate::caps::{spawn_group, supervise_row, Caps, Ended};
use crate::spec::MAX_BYTES;
use crate::STOPPING;

use super::WALL_SECS;

const OUTPUT_LIMIT: u64 = 8 * 1024 * 1024;
const MAX_TREE_PATHS: usize = 10_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Oid(String);

impl Oid {
    fn parse(raw: &[u8]) -> io::Result<Self> {
        if !matches!(raw.len(), 40 | 64)
            || !raw
                .iter()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
        {
            return Err(io::Error::other("Git returned an invalid object ID"));
        }
        Ok(Self(
            String::from_utf8(raw.to_vec()).map_err(io::Error::other)?,
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    File,
    Symlink,
    Gitlink,
}

pub(super) struct Entry {
    pub oid: Oid,
    pub kind: Kind,
    pub size: u64,
}

pub(super) type Tree = BTreeMap<Vec<u8>, Entry>;

#[derive(PartialEq, Eq)]
pub(super) struct Snapshot {
    pub commit: Oid,
    pub tree: Oid,
}

pub(super) struct Git<'a> {
    pub program: &'a Path,
    pub home: &'a Path,
    pub started: Instant,
}

enum ReadOp<'a> {
    Root,
    Head,
    Tree(&'a Oid),
    Branch,
    ObjectsPath,
    IndexPath,
    ExcludePath,
    Status,
    IndexFlags,
    Entries(&'a Oid),
    Blob(&'a Oid),
}

impl ReadOp<'_> {
    fn argv(&self) -> Vec<OsString> {
        let args = |words: &[&str]| words.iter().map(OsString::from).collect();
        let resolve =
            |revision: &str| args(&["rev-parse", "--verify", "--end-of-options", revision]);
        let git_path = |name| args(&["rev-parse", "--path-format=absolute", "--git-path", name]);
        match self {
            Self::Root => args(&["rev-parse", "--show-toplevel"]),
            Self::Head => resolve("HEAD^{commit}"),
            Self::Tree(commit) => resolve(&format!("{}^{{tree}}", commit.as_str())),
            Self::Branch => args(&["rev-parse", "--symbolic-full-name", "HEAD"]),
            Self::ObjectsPath => git_path("objects"),
            Self::IndexPath => git_path("index"),
            Self::ExcludePath => git_path("info/exclude"),
            Self::Status => args(&[
                "status",
                "--porcelain=v1",
                "--untracked-files=all",
                "--ignore-submodules=all",
                "-z",
            ]),
            Self::IndexFlags => args(&["ls-files", "-v", "-z"]),
            Self::Entries(tree) => args(&["ls-tree", "-rlz", "--full-tree", tree.as_str(), "--"]),
            Self::Blob(oid) => args(&["cat-file", "blob", oid.as_str()]),
        }
    }
}

impl Git<'_> {
    pub fn snapshot(&self, repo: &Path) -> io::Result<Snapshot> {
        if self.path(repo, ReadOp::Root)? != repo {
            return Err(io::Error::other("Git opened a different worktree"));
        }
        let commit = self.id(repo, ReadOp::Head)?;
        let tree = self.id(repo, ReadOp::Tree(&commit))?;
        Ok(Snapshot { commit, tree })
    }

    pub fn branch_matches(&self, repo: &Path, expected: &str) -> io::Result<bool> {
        let actual = self.read(repo, ReadOp::Branch)?;
        Ok(actual == format!("refs/heads/{expected}\n").as_bytes())
    }

    pub fn clean(&self, repo: &Path, head: &Oid) -> io::Result<bool> {
        let projection = StatusRepo::new(self, repo, head)?;
        let flags = self.run(repo, &ReadOp::IndexFlags.argv(), Some(&projection))?;
        for entry in nul_records(&flags)? {
            // A hidden worktree change invalidates the cleanliness check.
            let flag = entry
                .first()
                .copied()
                .filter(u8::is_ascii_alphabetic)
                .ok_or_else(|| io::Error::other("Git returned an invalid index flag"))?;
            if flag.is_ascii_lowercase() || flag == b'S' {
                return Ok(false);
            }
        }
        Ok(self
            .run(repo, &ReadOp::Status.argv(), Some(&projection))?
            .is_empty())
    }

    pub fn entries(&self, repo: &Path, tree: &Oid) -> io::Result<Tree> {
        let output = self.read(repo, ReadOp::Entries(tree))?;
        let mut entries = Tree::new();
        for record in nul_records(&output)? {
            let end = record
                .iter()
                .position(|byte| *byte == b'\t')
                .ok_or_else(|| io::Error::other("Git returned an invalid tree record"))?;
            let (header, path) = (&record[..end], &record[end + 1..]);
            let entry = parse_entry(header, path)?;
            if entries.len() == MAX_TREE_PATHS || entries.insert(path.to_vec(), entry).is_some() {
                return Err(io::Error::other(
                    "Git tree exceeds the path limit or has duplicate paths",
                ));
            }
        }
        Ok(entries)
    }

    pub fn blob(&self, repo: &Path, entry: &Entry) -> io::Result<Vec<u8>> {
        let bytes = self.read(repo, ReadOp::Blob(&entry.oid))?;
        if bytes.len() as u64 != entry.size {
            return Err(io::Error::other("Git returned an unexpected blob size"));
        }
        Ok(bytes)
    }

    fn read(&self, repo: &Path, op: ReadOp<'_>) -> io::Result<Vec<u8>> {
        self.run(repo, &op.argv(), None)
    }

    fn id(&self, repo: &Path, op: ReadOp<'_>) -> io::Result<Oid> {
        let output = self.read(repo, op)?;
        Oid::parse(output.strip_suffix(b"\n").unwrap_or(&output))
    }

    fn path(&self, repo: &Path, op: ReadOp<'_>) -> io::Result<PathBuf> {
        let output = self.read(repo, op)?;
        let path = PathBuf::from(OsString::from_vec(
            output.strip_suffix(b"\n").unwrap_or(&output).into(),
        ));
        if !path.is_absolute() {
            return Err(io::Error::other("Git did not return an absolute path"));
        }
        Ok(path)
    }

    fn run(
        &self,
        repo: &Path,
        argv: &[OsString],
        status: Option<&StatusRepo>,
    ) -> io::Result<Vec<u8>> {
        if !matches!(
            argv.first().and_then(|arg| arg.to_str()),
            Some("rev-parse" | "status" | "ls-files" | "ls-tree" | "cat-file" | "diff")
        ) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Git operation is not allowed",
            ));
        }
        let left = WALL_SECS.saturating_sub(self.started.elapsed().as_secs());
        let caps = Caps::new(Some(left), None).map_err(io::Error::other)?;
        let mut command = Command::new(self.program);
        command
            .args([
                "--no-pager",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.attributesFile=/dev/null",
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
                "-C",
            ])
            .arg(repo)
            .args(argv)
            .current_dir(self.home)
            .env_clear()
            .env("HOME", self.home)
            .env("TMPDIR", self.home)
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ALLOW_PROTOCOL", "")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_OPTIONAL_LOCKS", "0");
        if let Some(status) = status {
            command
                .env("GIT_DIR", status.dir.path())
                .env("GIT_WORK_TREE", repo)
                .env("GIT_OBJECT_DIRECTORY", &status.objects)
                .env("GIT_INDEX_FILE", &status.index);
        }
        // SAFETY: setrlimit is async-signal-safe. The limit applies only in the child.
        unsafe {
            command.pre_exec(|| {
                let limit = libc::rlimit {
                    rlim_cur: OUTPUT_LIMIT,
                    rlim_max: OUTPUT_LIMIT,
                };
                if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) == 0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            });
        }
        let mut output = tempfile::tempfile_in(self.home)?;
        let started = Instant::now();
        let mut child = spawn_group(&mut command, &output)?;
        let result = supervise_row(&mut child, &caps, started, || {
            Ok(STOPPING.load(Ordering::Relaxed))
        })?;
        if result.ended != Ended::Exited(0) || output.metadata()?.len() >= OUTPUT_LIMIT {
            return Err(io::Error::other("a required Git read did not complete"));
        }
        output.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        output.take(OUTPUT_LIMIT).read_to_end(&mut bytes)?;
        Ok(bytes)
    }
}

/// Status reads the real index and object store with a pinned HEAD and neutral configuration.
/// This keeps worktree clean filters and other local programs out of the check.
struct StatusRepo {
    dir: tempfile::TempDir,
    index: PathBuf,
    objects: PathBuf,
}

impl StatusRepo {
    fn new(git: &Git<'_>, repo: &Path, head: &Oid) -> io::Result<Self> {
        let dir = tempfile::tempdir_in(git.home)?;
        fs::create_dir(dir.path().join("refs"))?;
        fs::create_dir(dir.path().join("objects"))?;
        fs::write(dir.path().join("HEAD"), format!("{}\n", head.as_str()))?;
        if head.as_str().len() == 64 {
            fs::write(
                dir.path().join("config"),
                "[core]\n repositoryFormatVersion = 1\n[extensions]\n objectFormat = sha256\n",
            )?;
        }

        let exclude = git.path(repo, ReadOp::ExcludePath)?;
        match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(exclude)
        {
            Ok(file) => {
                let meta = file.metadata()?;
                if !meta.is_file() || meta.len() > MAX_BYTES {
                    return Err(io::Error::other(
                        "Git exclude file exceeds the status limits",
                    ));
                }
                fs::create_dir(dir.path().join("info"))?;
                let mut bytes = Vec::new();
                file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
                if bytes.len() as u64 > MAX_BYTES {
                    return Err(io::Error::other(
                        "Git exclude file exceeds the status limits",
                    ));
                }
                fs::write(dir.path().join("info/exclude"), bytes)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(Self {
            dir,
            index: git.path(repo, ReadOp::IndexPath)?,
            objects: git.path(repo, ReadOp::ObjectsPath)?,
        })
    }
}

fn nul_records(bytes: &[u8]) -> io::Result<impl Iterator<Item = &[u8]>> {
    if !bytes.is_empty() && !bytes.ends_with(b"\0") {
        return Err(io::Error::other("Git returned an incomplete path list"));
    }
    let data = bytes.strip_suffix(b"\0").unwrap_or(bytes);
    Ok(data
        .split(|byte| *byte == 0)
        .take_while(move |_| !bytes.is_empty()))
}

fn parse_entry(header: &[u8], path: &[u8]) -> io::Result<Entry> {
    let invalid = || io::Error::other("Git returned an invalid tree entry");
    if path.len() > 4096
        || path
            .split(|byte| *byte == b'/')
            .any(|part| matches!(part, b"" | b"." | b".."))
    {
        return Err(invalid());
    }
    let header = std::str::from_utf8(header).map_err(|_| invalid())?;
    let columns: Vec<_> = header.split_ascii_whitespace().collect();
    let [mode, kind, id, size] = columns.as_slice() else {
        return Err(invalid());
    };
    let kind = match (*mode, *kind) {
        ("100644" | "100755", "blob") => Kind::File,
        ("120000", "blob") => Kind::Symlink,
        ("160000", "commit") if *size == "-" => Kind::Gitlink,
        _ => return Err(invalid()),
    };
    Ok(Entry {
        kind,
        oid: Oid::parse(id.as_bytes())?,
        size: if kind == Kind::Gitlink {
            0
        } else {
            size.parse().map_err(|_| invalid())?
        },
    })
}
