use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;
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
    pub program: Option<&'a Path>,
    pub repo: &'a Path,
    pub directory: &'a File,
    pub home: &'a Path,
    pub started: Instant,
}

enum ReadOp<'a> {
    Root,
    Head,
    Tag(&'a str),
    Tree(&'a Oid),
    Branch,
    ObjectsPath,
    IndexPath,
    ExcludePath,
    Status,
    IndexFlags,
    Entries(&'a Oid),
    Blob(&'a Oid),
    Diff(&'a Oid, &'a Oid),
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
            Self::Tag(tag) => resolve(&format!("refs/tags/{tag}^{{commit}}")),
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
            Self::Diff(old, new) => args(&[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--no-renames",
                "--no-indent-heuristic",
                "--no-prefix",
                "--text",
                "--unified=0",
                "--inter-hunk-context=0",
                "--diff-algorithm=myers",
                "--output-indicator-new=+",
                "--output-indicator-old=-",
                "--output-indicator-context= ",
                old.as_str(),
                new.as_str(),
                "--",
            ]),
        }
    }
}

impl Git<'_> {
    pub fn snapshot(&self) -> io::Result<Snapshot> {
        if self.path(ReadOp::Root)? != self.repo {
            return Err(io::Error::other("Git opened a different worktree"));
        }
        let commit = self.id(ReadOp::Head)?;
        let tree = self.id(ReadOp::Tree(&commit))?;
        Ok(Snapshot { commit, tree })
    }

    pub fn branch_matches(&self, expected: &str) -> io::Result<bool> {
        let actual = self.read(ReadOp::Branch)?;
        Ok(actual == format!("refs/heads/{expected}\n").as_bytes())
    }

    pub fn clean(&self, head: &Oid) -> io::Result<bool> {
        let projection = StatusRepo::new(self, head)?;
        let flags = self.run(&ReadOp::IndexFlags.argv(), Some(&projection))?;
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
            .run(&ReadOp::Status.argv(), Some(&projection))?
            .is_empty())
    }

    pub fn entries(&self, tree: &Oid) -> io::Result<Tree> {
        let output = self.read(ReadOp::Entries(tree))?;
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

    pub fn blob(&self, entry: &Entry) -> io::Result<Vec<u8>> {
        let bytes = self.read(ReadOp::Blob(&entry.oid))?;
        if bytes.len() as u64 != entry.size {
            return Err(io::Error::other("Git returned an unexpected blob size"));
        }
        Ok(bytes)
    }

    pub fn tag_entries(&self, tag: &str) -> io::Result<Tree> {
        let commit = self.id(ReadOp::Tag(tag))?;
        let tree = self.id(ReadOp::Tree(&commit))?;
        self.entries(&tree)
    }

    pub fn diff(&self, old: &Oid, new: &Oid) -> io::Result<Vec<u8>> {
        self.read(ReadOp::Diff(old, new))
    }

    fn read(&self, op: ReadOp<'_>) -> io::Result<Vec<u8>> {
        self.run(&op.argv(), None)
    }

    fn id(&self, op: ReadOp<'_>) -> io::Result<Oid> {
        let output = self.read(op)?;
        Oid::parse(output.strip_suffix(b"\n").unwrap_or(&output))
    }

    fn path(&self, op: ReadOp<'_>) -> io::Result<PathBuf> {
        let output = self.read(op)?;
        let path = PathBuf::from(OsString::from_vec(
            output.strip_suffix(b"\n").unwrap_or(&output).into(),
        ));
        if !path.is_absolute() {
            return Err(io::Error::other("Git did not return an absolute path"));
        }
        Ok(path)
    }

    fn run(&self, argv: &[OsString], status: Option<&StatusRepo>) -> io::Result<Vec<u8>> {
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
        let program = self
            .program
            .ok_or_else(|| io::Error::other("Git is unavailable"))?;
        let mut command = Command::new(program);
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
            ])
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
                .env("GIT_WORK_TREE", ".")
                .env("GIT_OBJECT_DIRECTORY", &status.objects)
                .env("GIT_INDEX_FILE", &status.index);
        }
        let directory = self.directory.as_raw_fd();
        // SAFETY: both calls are async-signal-safe. The descriptor is open until spawn returns.
        unsafe {
            command.pre_exec(move || {
                if libc::fchdir(directory) != 0 {
                    return Err(io::Error::last_os_error());
                }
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
    fn new(git: &Git<'_>, head: &Oid) -> io::Result<Self> {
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

        let exclude = git.path(ReadOp::ExcludePath)?;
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
            index: git.path(ReadOp::IndexPath)?,
            objects: git.path(ReadOp::ObjectsPath)?,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admits_only_the_fixed_git_reads() {
        let dir = tempfile::tempdir().unwrap();
        let program = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/git-argv.sh"
        ));
        let directory = File::open(dir.path()).unwrap();
        let git = Git {
            program: Some(program),
            repo: dir.path(),
            directory: &directory,
            home: dir.path(),
            started: Instant::now(),
        };
        let oid = Oid("a".repeat(40));
        let old = Oid("b".repeat(40));
        let reads: [(ReadOp<'_>, &[&str]); 13] = [
            (ReadOp::Root, &["rev-parse", "--show-toplevel"]),
            (
                ReadOp::Head,
                &["rev-parse", "--verify", "--end-of-options", "HEAD^{commit}"],
            ),
            (
                ReadOp::Tree(&oid),
                &[
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    &format!("{}^{{tree}}", oid.as_str()),
                ],
            ),
            (
                ReadOp::Tag("release/base"),
                &[
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    "refs/tags/release/base^{commit}",
                ],
            ),
            (
                ReadOp::Branch,
                &["rev-parse", "--symbolic-full-name", "HEAD"],
            ),
            (
                ReadOp::ObjectsPath,
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--git-path",
                    "objects",
                ],
            ),
            (
                ReadOp::IndexPath,
                &["rev-parse", "--path-format=absolute", "--git-path", "index"],
            ),
            (
                ReadOp::ExcludePath,
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--git-path",
                    "info/exclude",
                ],
            ),
            (
                ReadOp::Status,
                &[
                    "status",
                    "--porcelain=v1",
                    "--untracked-files=all",
                    "--ignore-submodules=all",
                    "-z",
                ],
            ),
            (ReadOp::IndexFlags, &["ls-files", "-v", "-z"]),
            (
                ReadOp::Entries(&oid),
                &["ls-tree", "-rlz", "--full-tree", oid.as_str(), "--"],
            ),
            (ReadOp::Blob(&oid), &["cat-file", "blob", oid.as_str()]),
            (
                ReadOp::Diff(&old, &oid),
                &[
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--no-renames",
                    "--no-indent-heuristic",
                    "--no-prefix",
                    "--text",
                    "--unified=0",
                    "--inter-hunk-context=0",
                    "--diff-algorithm=myers",
                    "--output-indicator-new=+",
                    "--output-indicator-old=-",
                    "--output-indicator-context= ",
                    old.as_str(),
                    oid.as_str(),
                    "--",
                ],
            ),
        ];
        for (operation, expected) in reads {
            let bytes = git.read(operation).unwrap();
            let args: Vec<_> = nul_records(&bytes)
                .unwrap()
                .map(|argument| std::str::from_utf8(argument).unwrap())
                .collect();
            assert_eq!(
                &args[..11],
                &[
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
                ]
            );
            assert_eq!(&args[11..], expected);
        }
        for invalid in [
            "push",
            "tag",
            "fetch",
            "remote",
            "commit",
            "config",
            "checkout",
            "reset",
            "update-ref",
            "clone",
            "pull",
            "init",
            "--help",
        ] {
            let error = git.run(&[invalid.into()], None).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }
}
