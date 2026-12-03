//! Inspect an archive without following links or running engine tools.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use oxidepm_adapter_proto::messages::InvokeResult;
use oxidepm_adapter_sdk::Output;
use rustix::fs::{
    self as at, AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, ResolveFlags, Stat,
};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use crate::checksum;
use crate::package::{check_project, check_variant, record, revision};
use crate::run::{self, Refused};

pub const REPORT: &str = "validation.json";
pub const MAX_ENTRIES: usize = 200_000;
const LARGE_FILE_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const MAX_CHECK_DETAILS: usize = 128;
const SHADER_BYTES: u64 = 64 * 1024;
const SHADER_HITS: usize = 20;
const SHADER_MARKERS: [&str; 3] = ["SF_VULKAN_SM6", "PCD3D_SM6", "SF_D3D12_SM6"];
const SHADER_NOTE: &str = "shader check: crude (file names and the first 64 KiB of shader and config files); it cannot see inside compressed shader libraries";

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Status {
    Pass,
    Fail,
    Skip,
    Warn,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Verdict {
    Pass,
    Fail,
    #[serde(rename = "PARTIAL PASS")]
    Partial,
}

impl Verdict {
    fn text(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::Partial => "PARTIAL PASS",
        }
    }

    pub fn exit_code(self) -> i32 {
        i32::from(self != Self::Pass)
    }
}

#[derive(Serialize)]
pub struct Check {
    status: Status,
    code: &'static str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    marker: Option<String>,
}

impl Check {
    pub fn new(status: Status, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            path: None,
            marker: None,
        }
    }

    pub fn at(mut self, path: &Path) -> Self {
        self.path = Some(clean(&path.to_string_lossy()));
        self
    }

    fn marker(mut self, marker: &str) -> Self {
        self.marker = Some(clean(marker));
        self
    }

    pub fn io(code: &'static str, error: io::Error) -> Self {
        Self::new(Status::Fail, code, clean(&error.to_string()))
    }
}

pub fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(200).collect()
}

#[derive(Default, Serialize)]
pub struct Report {
    checks: Vec<Check>,
    #[serde(skip_serializing_if = "is_zero")]
    omitted_checks: usize,
    #[serde(skip)]
    omitted_failure: bool,
    #[serde(skip)]
    omitted_skip: bool,
    files: usize,
    files_over_64_gib: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    variant: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha256sums_sha256: Option<String>,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

impl Report {
    pub fn add(&mut self, check: Check) {
        if self.checks.len() < MAX_CHECK_DETAILS {
            self.checks.push(check);
        } else {
            self.omitted_checks += 1;
            self.omitted_failure |= check.status == Status::Fail;
            self.omitted_skip |= check.status == Status::Skip;
        }
    }

    pub fn record_walk(&mut self, archive: &Archive<'_>) {
        for entry in archive.files.iter().filter(|entry| payload(&entry.path)) {
            self.files += 1;
            self.files_over_64_gib += usize::from(entry.size() > LARGE_FILE_BYTES);
        }
        self.add(Check::new(
            Status::Pass,
            "archive_walk",
            format!(
                "{} files, {} over 64 GiB",
                self.files, self.files_over_64_gib
            ),
        ));
    }

    pub fn verdict(&self) -> Verdict {
        if self.omitted_failure || self.checks.iter().any(|check| check.status == Status::Fail) {
            Verdict::Fail
        } else if self.omitted_skip || self.checks.iter().any(|check| check.status == Status::Skip)
        {
            Verdict::Partial
        } else {
            Verdict::Pass
        }
    }

    pub fn value(&self) -> serde_json::Value {
        let verdict = self.verdict();
        let mut value = serde_json::json!(self);
        value["verdict"] = serde_json::json!(verdict);
        value["ok"] = serde_json::json!(verdict == Verdict::Pass);
        value
    }

    pub fn print(&self, out: &Output) {
        for check in &self.checks {
            let status = match check.status {
                Status::Pass => "PASS",
                Status::Fail => "FAIL",
                Status::Skip => "SKIP",
                Status::Warn => "WARN",
            };
            let path = check
                .path
                .as_ref()
                .map_or(String::new(), |p| format!(" {p}"));
            let marker = check
                .marker
                .as_ref()
                .map_or(String::new(), |m| format!(" ({m})"));
            out.stdout(format!(
                "{status} {}{path}{marker}: {}\n",
                check.code, check.message
            ));
        }
        if self.omitted_checks != 0 {
            out.stdout(format!(
                "{} additional checks omitted\n",
                self.omitted_checks
            ));
        }
        out.stdout(format!("{}\n", self.verdict().text()));
    }
}

#[derive(Clone, Copy)]
pub struct Limit<'a> {
    pub stop: &'a AtomicBool,
    pub deadline: Instant,
}

impl Limit<'_> {
    pub fn poll(self) -> io::Result<()> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "package validation stopped",
            ));
        }
        if Instant::now() >= self.deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "package validation timed out",
            ));
        }
        Ok(())
    }
}

pub struct Entry {
    pub path: PathBuf,
    stat: Stat,
}

impl Entry {
    fn name(&self) -> &OsStr {
        self.path.file_name().expect("an archive file has a name")
    }

    fn extension(&self) -> Option<&str> {
        self.path.extension().and_then(OsStr::to_str)
    }

    pub fn size(&self) -> u64 {
        self.stat.st_size as u64
    }

    pub fn matches(&self, file: &File) -> io::Result<()> {
        let meta = file.metadata()?;
        let same = meta.is_file()
            && meta.dev() == self.stat.st_dev
            && meta.ino() == self.stat.st_ino
            && meta.len() == self.size()
            && meta.mtime() == self.stat.st_mtime
            && meta.mtime_nsec() == self.stat.st_mtime_nsec as i64
            && meta.ctime() == self.stat.st_ctime
            && meta.ctime_nsec() == self.stat.st_ctime_nsec as i64;
        if !same {
            return Err(io::Error::other(
                "file changed while inspecting the archive",
            ));
        }
        Ok(())
    }
}

pub struct Archive<'a> {
    pub dir: &'a File,
    pub files: Vec<Entry>,
}

impl Archive<'_> {
    pub fn open_file(&self, entry: &Entry) -> io::Result<File> {
        let file = open_relative(self.dir, &entry.path, record::READ_FLAGS)?;
        entry.matches(&file)?;
        Ok(file)
    }
}

fn open_relative(dir: &File, path: &Path, flags: OFlags) -> io::Result<File> {
    let resolve = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS;
    Ok(at::openat2(dir, path, flags, Mode::empty(), resolve)?.into())
}

pub fn unusable(name: &OsStr) -> bool {
    let name = name.as_bytes();
    name.starts_with(b"-") || name.contains(&b'\n') || name.contains(&b'\\')
}

pub fn payload(path: &Path) -> bool {
    ![record::MANIFEST, checksum::NAME, REPORT]
        .iter()
        .any(|name| path == Path::new(name))
}

pub fn lock(dir: &File, writing: bool) -> Result<File, Check> {
    let guard: File = at::openat(dir, ".", record::DIR_FLAGS, Mode::empty())
        .map_err(|error| Check::io("archive_read", error.into()))?
        .into();
    let operation = if writing {
        FlockOperation::NonBlockingLockExclusive
    } else {
        FlockOperation::NonBlockingLockShared
    };
    match at::flock(&guard, operation) {
        Ok(()) => Ok(guard),
        Err(Errno::AGAIN) => Err(Check::new(
            Status::Fail,
            "archive_busy",
            "another command is checking this archive",
        )),
        Err(error) => Err(Check::io("archive_read", error.into())),
    }
}

pub fn walk<'a>(dir: &'a File, limit: Limit<'_>) -> Result<Archive<'a>, Check> {
    let mut pending = vec![PathBuf::new()];
    let mut files = Vec::new();
    let mut count = 0;
    while let Some(relative) = pending.pop() {
        let read_error = |error| Check::io("archive_read", error).at(&relative);
        let directory = if relative.as_os_str().is_empty() {
            dir.try_clone()
        } else {
            open_relative(dir, &relative, record::DIR_FLAGS)
        }
        .map_err(read_error)?;
        for entry in Dir::read_from(&directory).map_err(|e| read_error(e.into()))? {
            limit.poll().map_err(read_error)?;
            let entry = entry.map_err(|e| read_error(e.into()))?;
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            if name == "." || name == ".." {
                continue;
            }
            count += 1;
            if count > MAX_ENTRIES {
                return Err(Check::new(
                    Status::Fail,
                    "too_many_entries",
                    "archive exceeds 200,000 entries",
                ));
            }
            let path = relative.join(name);
            let stat = at::statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|e| Check::io("archive_read", e.into()).at(&path))?;
            let kind = FileType::from_raw_mode(stat.st_mode);
            if kind == FileType::Symlink {
                return Err(Check::new(
                    Status::Fail,
                    "symlink_in_package",
                    "symbolic link in the archive",
                )
                .at(&path));
            }
            if unusable(name) {
                return Err(Check::new(
                    Status::Fail,
                    "unusable_name",
                    "name begins with '-' or contains a newline or backslash",
                )
                .at(&path));
            }
            match kind {
                FileType::Directory => pending.push(path),
                FileType::RegularFile => files.push(Entry { path, stat }),
                _ => {
                    return Err(Check::new(
                        Status::Fail,
                        "unsupported_entry",
                        "archive entry is neither a file nor a directory",
                    )
                    .at(&path))
                }
            }
        }
    }
    files.sort_unstable_by(|a, b| {
        a.path
            .as_os_str()
            .as_bytes()
            .cmp(b.path.as_os_str().as_bytes())
    });
    Ok(Archive { dir, files })
}

pub struct Options {
    variant: Option<String>,
    project: Option<PathBuf>,
    expected: Vec<String>,
    min_size: u64,
    markers: Vec<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            variant: None,
            project: None,
            expected: Vec::new(),
            min_size: 1024,
            markers: Vec::new(),
        }
    }
}

impl Options {
    pub fn from_build(variant: &str, project: &Path) -> Self {
        Self {
            variant: Some(variant.into()),
            project: Some(project.into()),
            ..Self::default()
        }
    }

    fn parse(args: &[String]) -> Result<Self, Refused> {
        let mut options = Self::default();
        let (pairs, remainder) = args.as_chunks::<2>();
        let mut seen = std::collections::HashSet::new();
        for [flag, value] in pairs {
            if value.is_empty() {
                return Err(Refused(format!("{} needs a value", clean(flag))));
            }
            if !matches!(flag.as_str(), "--expect-pak" | "--shader-marker") && !seen.insert(flag) {
                return Err(Refused(format!("{} may only be set once", clean(flag))));
            }
            match flag.as_str() {
                "--variant" => {
                    check_variant(value)?;
                    options.variant = Some(value.clone());
                }
                "--project" => options.project = Some(value.into()),
                "--expect-pak" => options.expected.push(value.clone()),
                "--min-pak-kib" => {
                    options.min_size = value
                        .parse::<u64>()
                        .ok()
                        .and_then(|n| n.checked_mul(1024))
                        .ok_or_else(|| {
                            Refused("--min-pak-kib must be a whole number of KiB".into())
                        })?;
                }
                "--shader-marker" => options.markers.push(value.clone()),
                _ => {
                    return Err(Refused(format!(
                        "unknown validation argument {:?}",
                        clean(flag)
                    )))
                }
            }
        }
        if let [flag] = remainder {
            return Err(Refused(format!("{} needs a value", clean(flag))));
        }
        Ok(options)
    }
}

#[derive(Default, Deserialize)]
struct Manifest {
    schema: String,
    version: u32,
    #[serde(default)]
    variant: Option<String>,
    #[serde(default)]
    project: Option<PathBuf>,
    #[serde(default)]
    commit: Option<String>,
    #[serde(default)]
    dirty: bool,
}

impl Manifest {
    fn read(dir: &File) -> io::Result<Self> {
        let bytes = match record::read(dir, record::MANIFEST, false) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        let manifest: Self = serde_json::from_slice(&bytes)?;
        if manifest.schema != record::MANIFEST_SCHEMA || manifest.version != record::VERSION {
            return Err(io::Error::other(
                "unknown package manifest schema or version",
            ));
        }
        Ok(manifest)
    }

    fn commit(&self) -> Option<&str> {
        self.commit.as_deref().filter(|&hash| hash != "nogit")
    }
}

fn in_paks(path: &Path) -> bool {
    let mut components = path.parent().into_iter().flat_map(Path::components);
    let mut content = false;
    components.any(|component| {
        if content && component.as_os_str() == "Paks" {
            return true;
        }
        content = component.as_os_str() == "Content";
        false
    })
}

fn pak_check(archive: &Archive<'_>, options: &Options, report: &mut Report) -> Option<i64> {
    let paks: Vec<_> = archive
        .files
        .iter()
        .filter(|entry| {
            matches!(entry.extension(), Some("pak" | "utoc" | "ucas")) && in_paks(&entry.path)
        })
        .collect();
    let mut failed = false;
    if paks.is_empty() {
        failed = true;
        report.add(Check::new(
            Status::Fail,
            "no_pak",
            "no .pak, .utoc or .ucas under Content/Paks",
        ));
    }
    let names: std::collections::HashSet<_> = paks.iter().map(|e| e.name()).collect();
    let paths: std::collections::HashSet<_> = paks.iter().map(|e| &e.path).collect();
    for expected in &options.expected {
        if !names.contains(OsStr::new(expected)) {
            failed = true;
            report.add(
                Check::new(
                    Status::Fail,
                    "missing_pak",
                    "expected package file is missing",
                )
                .at(Path::new(expected)),
            );
        }
    }
    for entry in &paks {
        match entry.extension() {
            Some("pak") if entry.size() < options.min_size => {
                failed = true;
                report.add(
                    Check::new(
                        Status::Fail,
                        "pak_too_small",
                        format!("{} bytes; minimum is {}", entry.size(), options.min_size),
                    )
                    .at(&entry.path),
                );
            }
            Some("utoc") if !paths.contains(&entry.path.with_extension("ucas")) => {
                failed = true;
                report.add(
                    Check::new(
                        Status::Fail,
                        "incomplete_iostore",
                        "missing the matching .ucas file",
                    )
                    .at(&entry.path),
                );
            }
            _ => {}
        }
    }
    if !failed {
        report.add(Check::new(
            Status::Pass,
            "paks",
            format!("{} package files", paks.len()),
        ));
    }
    paks.iter().map(|e| e.stat.st_mtime).max()
}

fn shader_check(
    archive: &Archive<'_>,
    low: bool,
    extra: &[String],
    limit: Limit<'_>,
    report: &mut Report,
) -> io::Result<()> {
    if !low && extra.is_empty() {
        return Ok(());
    }
    let built_in = if low { &SHADER_MARKERS[..] } else { &[] };
    let markers: Vec<_> = built_in
        .iter()
        .copied()
        .chain(extra.iter().map(String::as_str))
        .collect();
    let mut hits = 0;
    let mut bytes = Vec::with_capacity(SHADER_BYTES as usize);
    for entry in archive
        .files
        .iter()
        .filter(|entry| entry.path != Path::new(REPORT))
    {
        limit.poll()?;
        let hit = |marker| {
            Check::new(Status::Fail, "sm6_marker", "shader marker found")
                .at(&entry.path)
                .marker(marker)
        };
        if low
            && entry
                .name()
                .as_encoded_bytes()
                .windows(3)
                .any(|part| part.eq_ignore_ascii_case(b"SM6"))
        {
            report.add(hit("SM6"));
            hits += 1;
        }
        if hits == SHADER_HITS {
            break;
        }
        if matches!(
            entry.extension(),
            Some("ushaderbytecode" | "upipelinecache" | "ini" | "json")
        ) {
            bytes.clear();
            let file = match archive.open_file(entry) {
                Ok(file) => file,
                Err(error) => {
                    report.add(Check::io("shader_read", error).at(&entry.path));
                    continue;
                }
            };
            if let Err(error) = (&file)
                .take(SHADER_BYTES)
                .read_to_end(&mut bytes)
                .and_then(|_| entry.matches(&file))
            {
                report.add(Check::io("shader_read", error).at(&entry.path));
                continue;
            }
            for &marker in &markers {
                if bytes
                    .windows(marker.len())
                    .any(|window| window == marker.as_bytes())
                {
                    report.add(hit(marker));
                    hits += 1;
                    if hits == SHADER_HITS {
                        break;
                    }
                }
            }
        }
        if hits == SHADER_HITS {
            break;
        }
    }
    if hits == 0
        && !report
            .checks
            .iter()
            .any(|check| check.code == "shader_read")
    {
        report.add(Check::new(
            Status::Pass,
            "shader_markers",
            "no selected markers found",
        ));
    }
    Ok(())
}

fn freshness(
    cwd: &Path,
    options: &Options,
    manifest: &Manifest,
    newest: Option<i64>,
    dry_run: bool,
    report: &mut Report,
) -> Result<(), Refused> {
    let skip = |why| Check::new(Status::Skip, "freshness", why);
    if manifest.dirty {
        report.add(Check::new(
            Status::Warn,
            "dirty_tree",
            "the package was started from a dirty Git tree",
        ));
    }
    let project = if let Some(explicit) = &options.project {
        Some(check_project(cwd, explicit).map_err(|e| Refused(clean(&e.0)))?)
    } else if manifest.commit().is_some() {
        manifest
            .project
            .as_deref()
            .and_then(|project| check_project(cwd, project).ok())
    } else {
        None
    };
    if dry_run {
        report.add(skip("Git is unavailable during a dry run"));
        return Ok(());
    }
    let Some(project) = project else {
        report.add(skip(
            "no project with a recorded revision; supply --project",
        ));
        return Ok(());
    };
    let dir = project.parent().expect("checked project has a parent");
    let (head, committed_at) = match revision::timestamp(dir) {
        Ok(Some(head)) => head,
        Ok(None) => {
            report.add(skip("the project has no readable Git HEAD"));
            return Ok(());
        }
        Err(error) => {
            report.add(Check::new(Status::Skip, "freshness", clean(&error.0)));
            return Ok(());
        }
    };
    if manifest.commit().is_some_and(|commit| commit != head) {
        report.add(Check::new(
            Status::Fail,
            "commit_mismatch",
            "manifest commit differs from the current project HEAD",
        ));
    }
    let check = match newest {
        Some(time) if time < committed_at => Check::new(
            Status::Fail,
            "stale_package",
            format!("newest package mtime {time} predates commit time {committed_at}"),
        ),
        Some(_) => Check::new(
            Status::Pass,
            "freshness",
            "package mtime is at least the commit time",
        ),
        None => skip("no package file has a timestamp to compare"),
    };
    report.add(check);
    Ok(())
}

pub fn inspect(
    cwd: &Path,
    path: &Path,
    dir: &File,
    options: &Options,
    dry_run: bool,
    limit: Limit<'_>,
    out: &Output,
) -> Result<InvokeResult, Refused> {
    let mut report = Report::default();
    let locked = match lock(dir, !dry_run) {
        Ok(lock) => lock,
        Err(check) => {
            report.add(check);
            report.print(out);
            let mut value = report.value();
            value["dry_run"] = serde_json::json!(dry_run);
            return Ok(InvokeResult {
                exit_code: 1,
                result: Some(value),
            });
        }
    };
    let dir = &locked;
    match walk(dir, limit) {
        Ok(archive) => {
            report.record_walk(&archive);
            let manifest = Manifest::read(dir).unwrap_or_else(|error| {
                report.add(Check::io("manifest_read", error).at(Path::new(record::MANIFEST)));
                Manifest::default()
            });
            let variant = options
                .variant
                .as_deref()
                .or(manifest.variant.as_deref())
                .unwrap_or("normal");
            check_variant(variant).map_err(|e| Refused(clean(&e.0)))?;
            report.variant = Some(variant.into());
            let newest = pak_check(&archive, options, &mut report);
            if variant == "sm5-low" || !options.markers.is_empty() {
                out.stdout(format!("{SHADER_NOTE}\n"));
                if let Err(error) = shader_check(
                    &archive,
                    variant == "sm5-low",
                    &options.markers,
                    limit,
                    &mut report,
                ) {
                    report.add(Check::io("shader_read", error));
                }
            }
            freshness(cwd, options, &manifest, newest, dry_run, &mut report)?;
            if !dry_run {
                match checksum::write(&archive, limit) {
                    Ok(hash) => {
                        report.sha256sums_sha256 = Some(hash);
                        report.add(Check::new(
                            Status::Pass,
                            "checksums",
                            "checksum list is ready",
                        ));
                    }
                    Err(check) => report.add(check),
                }
            }
        }
        Err(check) => report.add(check),
    }
    let mut value = report.value();
    if !dry_run && limit.poll().is_ok() {
        match record::publish_json_once(dir, REPORT, &value) {
            Ok(()) => {}
            Err(error) => report.add(Check::io("validation_conflict", error).at(Path::new(REPORT))),
        }
        value = report.value();
    }
    report.print(out);
    if let Some(hash) = &report.sha256sums_sha256 {
        let evidence_path = path.join(checksum::NAME);
        let absolute = evidence_path.to_string_lossy();
        let mut reference = clean(&absolute);
        if reference != absolute {
            let relative = evidence_path.strip_prefix(cwd).unwrap_or(&evidence_path);
            reference = clean(&relative.to_string_lossy());
        }
        let evidence = serde_json::json!({
            "kind": "manifest",
            "ref": reference,
            "checksum": hash,
        });
        out.stdout(format!("{evidence}\n"));
        value["evidence"] = evidence;
    }
    value["dry_run"] = serde_json::json!(dry_run);
    Ok(InvokeResult {
        exit_code: report.verdict().exit_code(),
        result: Some(value),
    })
}

pub fn invoke(
    cwd: &Path,
    verb: &str,
    archive: &str,
    args: &[String],
    dry_run: bool,
    limit: Limit<'_>,
    out: &Output,
) -> Result<InvokeResult, Refused> {
    let result = (|| {
        let path = run::inside(cwd, Path::new(archive), "archive directory")?;
        let dir = record::open_below(cwd, &path, false, false)
            .map_err(|e| Refused(format!("archive directory: {e}")))?;
        if verb == "verify" {
            if !args.is_empty() {
                return Err(Refused("verify takes only ARCHIVE_DIR".into()));
            }
            let report = checksum::verify(&dir, limit);
            report.print(out);
            return Ok(InvokeResult {
                exit_code: report.verdict().exit_code(),
                result: Some(report.value()),
            });
        }
        let options = Options::parse(args)?;
        inspect(cwd, &path, &dir, &options, dry_run, limit, out)
    })();
    result.map_err(|Refused(error)| Refused(clean(&error)))
}
