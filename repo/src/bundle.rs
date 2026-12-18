use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::DateTime;
use oxidepm_adapter_kit::scrub::clean_line;
use oxidepm_adapter_kit::state::StateDir;
use serde_json::{json, Value};

use crate::advertisement::{monitored, valid_ref};
use crate::config::{BundleGates, Config, Repo};
use crate::frozen;
use crate::git::{as_text, is_oid, Git, Repository};
use crate::size;

mod files;
mod header;

use files::Destination;
use header::Header;

const OK: &str = "OK";
const BAD_DIGEST: &str = "BAD_DIGEST";
const BAD_ANCESTRY: &str = "BAD_ANCESTRY";
const BAD_AUTHOR: &str = "BAD_AUTHOR";
const BAD_DATE: &str = "BAD_DATE";
const BAD_FROZEN: &str = "BAD_FROZEN";
const BAD_SIZE: &str = "BAD_SIZE";
const BAD_FORMAT: &str = "BAD_FORMAT";
pub(super) const AUDIT_DIR: &str = "bundle-audit";
const SUCCESS: &str = "verified: ready for you to push. Please fetch remote-tracking refs first.";

pub struct BundleOutcome {
    pub verdict: Value,
    pub audit: String,
}

pub(super) struct Failure {
    code: &'static str,
    detail: String,
}

impl Failure {
    fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

impl From<String> for Failure {
    fn from(detail: String) -> Self {
        Self::new(BAD_FORMAT, detail)
    }
}

impl From<&str> for Failure {
    fn from(detail: &str) -> Self {
        detail.to_owned().into()
    }
}

#[derive(Default)]
struct Counts {
    bytes: u64,
    heads: usize,
    commits: usize,
}

enum Request<'a> {
    Create {
        repo: &'a str,
        range: &'a str,
        file: &'a str,
    },
    Verify {
        repo: &'a str,
        file: &'a str,
    },
}

impl<'a> Request<'a> {
    fn parse(args: &[&'a str]) -> Result<Self, Failure> {
        match args {
            ["create", repo, "--range", range, "--out", file] => Ok(Self::Create { repo, range, file }),
            ["verify", repo, file] => Ok(Self::Verify { repo, file }),
            _ => Err("usage: repo bundle create NAME --range A..B --out FILE | repo bundle verify NAME FILE".into()),
        }
    }

    fn run(&self, state: &Path, git: &Git, counts: &mut Counts) -> Result<Value, Failure> {
        let (name, file) = match self {
            Self::Create { repo, file, .. } | Self::Verify { repo, file } => (*repo, *file),
        };
        let config = Config::load(state)?;
        let repo = config.repo(name)?;
        let handoff = config
            .handoff
            .as_ref()
            .ok_or("configure [handoff] dir in repo.toml")?;
        let repository = git.open(&repo.path)?;
        let destination = Destination::open(&handoff.dir, file, state, &repo.path)?;
        let scratch = files::scratch(state)?;
        let result = match self {
            Self::Create { range, .. } => create(
                &repository,
                repo,
                &destination,
                scratch.path(),
                range,
                counts,
            ),
            Self::Verify { .. } => verify(&repository, repo, &destination, scratch.path(), counts),
        };
        let cleanup = scratch.close();
        match result {
            Ok(value) => {
                cleanup?;
                Ok(value)
            }
            Err(error) => Err(error),
        }
    }
}

pub(super) fn sweep(state: &Path) -> Result<(), String> {
    files::sweep(state).map_err(|error| error.detail)
}

pub(super) fn run(state: &Path, git: Result<&Git, String>, args: &[&str]) -> BundleOutcome {
    let mut counts = Counts::default();
    let audit_dir = StateDir::open(state.join(AUDIT_DIR));
    let result = Request::parse(args).and_then(|request| {
        audit_dir
            .as_ref()
            .map_err(|_| "cannot open the private bundle audit directory")?;
        request.run(state, git?, &mut counts)
    });
    let verdict = match result {
        Ok(verdict) => verdict,
        Err(error) => json!({"schema":1, "ok":false, "code":error.code, "details":[error.detail]}),
    };
    let code = verdict["code"].as_str().unwrap_or(BAD_FORMAT);
    let action = match args.first() {
        Some(&"create") => "create",
        Some(&"verify") => "verify",
        _ => "request",
    };
    let repo = clean_line(args.get(1).copied().unwrap_or(""), usize::MAX);
    let file = args
        .last()
        .and_then(|arg| Path::new(arg).file_name())
        .and_then(OsStr::to_str)
        .unwrap_or("");
    let file = clean_line(file, usize::MAX);
    let Counts {
        bytes,
        heads,
        commits,
    } = counts;
    let audit = format!("bundle {action} repo={repo:?} file={file:?} code={code} commits={commits} heads={heads} bytes={bytes}");
    let verdict = match audit_dir.and_then(|dir| write_note(&dir, &audit)) {
        Ok(()) => verdict,
        Err(_) => json!({"schema":1, "ok":false, "code":BAD_FORMAT,
            "details":["could not record the private bundle audit note"]}),
    };
    let code = verdict["code"].as_str().unwrap_or(BAD_FORMAT);
    let audit =
        format!("bundle {action} code={code} commits={commits} heads={heads} bytes={bytes}");
    BundleOutcome { verdict, audit }
}

fn write_note(dir: &StateDir, note: &str) -> std::io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id();
    dir.write_private(
        &format!("{time}-{pid}-{sequence}.log"),
        format!("{note}\n").as_bytes(),
    )
}

fn create(
    repository: &Repository<'_>,
    config: &Repo,
    destination: &Destination,
    scratch: &Path,
    range: &str,
    counts: &mut Counts,
) -> Result<Value, Failure> {
    destination.require_absent()?;
    let (start, end) = frozen::split_range(range)?;
    let start = repository.commit(start)?;
    let name = repository.run(
        "rev-parse",
        ["--symbolic-full-name", "--verify", "--end-of-options", end],
        &[],
    )?;
    let name = as_text(&name)?.trim_end_matches('\n');
    if !valid_ref(name) || !monitored(name) {
        return Err("bundle range must end at a branch or tag ref".into());
    }
    let head = repository.oid(name)?;
    let tip = repository.commit(&head)?;
    let range = format!("{start}..{tip}");
    let count = repository.run("rev-list", ["--count", &range, "--"], &[])?;
    counts.commits = as_text(&count)?
        .trim()
        .parse()
        .map_err(|_| "invalid Git commit count")?;
    if counts.commits == 0 {
        return Err("bundle range has no commits".into());
    }

    let path = scratch.join("transfer.bundle");
    let range = format!("{start}..{name}");
    repository.run(
        "bundle",
        [
            OsStr::new("create"),
            OsStr::new("--quiet"),
            path.as_os_str(),
            OsStr::new(&range),
        ],
        &[],
    )?;
    counts.bytes = fs::metadata(&path)?.len();
    if counts.bytes > config.max_bundle_bytes {
        return Err(files::oversize());
    }
    let header = Header::read(repository, &path)?;
    counts.heads = header.heads.len();
    if header.heads.len() != 1 || header.heads[0].name != name || header.heads[0].oid != head {
        return Err("bundle tip changed while creating the file".into());
    }
    let size = destination.publish(&path, config.max_bundle_bytes)?;
    Ok(json!({"schema":1, "ok":true, "code":OK, "details":[],
        "size_bytes":size, "heads":header.heads, "commits":counts.commits}))
}

fn verify(
    repository: &Repository<'_>,
    config: &Repo,
    destination: &Destination,
    scratch: &Path,
    counts: &mut Counts,
) -> Result<Value, Failure> {
    let path = scratch.join("transfer.bundle");
    destination.snapshot(&path, config.max_bundle_bytes)?;
    counts.bytes = fs::metadata(&path)?.len();
    let header = Header::read(repository, &path)?;
    counts.heads = header.heads.len();
    repository
        .run(
            "bundle",
            [
                OsStr::new("verify"),
                OsStr::new("--quiet"),
                path.as_os_str(),
            ],
            &[],
        )
        .map_err(|_| {
            Failure::new(
                BAD_ANCESTRY,
                "bundle prerequisites are unavailable in the configured repository",
            )
        })?;

    let checkout = fetch(repository, scratch, &path)?;
    let mut tips = Vec::new();
    let mut revisions = String::new();
    for head in &header.heads {
        let name = format!(
            "refs/verify/{}",
            head.name.strip_prefix("refs/").expect("validated ref")
        );
        if checkout.oid(&name)? != head.oid {
            return Err("fetched bundle ref differs from its advertised object".into());
        }
        let commit = checkout.commit(&name)?;
        revisions.push_str(&commit);
        revisions.push('\n');
        tips.push(commit);
    }
    for prerequisite in &header.prerequisites {
        revisions.push('^');
        revisions.push_str(prerequisite);
        revisions.push('\n');
    }
    let log = checkout.run(
        "log",
        [
            "-z",
            "--no-show-signature",
            "--no-use-mailmap",
            "--encoding=UTF-8",
            "--format=%H%x00%an%x00%ae%x00%aI%x00%cn%x00%ce%x00%cI",
            "--stdin",
            "--",
        ],
        revisions.as_bytes(),
    )?;
    let commits = commits(&log)?;
    counts.commits = commits.len();
    if commits.is_empty() {
        return Err("bundle contains no new commits in its branches or tags".into());
    }
    check_identities(config, &commits)?;

    let mut details = Vec::new();
    let ids: Vec<_> = commits.iter().map(|commit| commit[0]).collect();
    if frozen::introduced(&checkout, config, &ids)? {
        gate(
            config,
            &mut details,
            BAD_FROZEN,
            "bundle changes a frozen path",
        )?;
    }
    tips.sort_unstable();
    tips.dedup();
    for tip in tips {
        if size::check(&checkout, config, &tip)?["ok"] == false {
            gate(
                config,
                &mut details,
                BAD_SIZE,
                "bundle tip exceeds a size ceiling or has an oversized blob",
            )?;
            break;
        }
    }
    details.push(SUCCESS.into());
    Ok(json!({"schema":1, "ok":true, "code":OK, "details":details}))
}

fn fetch<'a>(
    repository: &Repository<'a>,
    scratch: &Path,
    bundle: &Path,
) -> Result<Repository<'a>, Failure> {
    let format = repository.run("rev-parse", ["--show-object-format"], &[])?;
    let format = match as_text(&format)?.trim() {
        "sha1" => "--object-format=sha1",
        "sha256" => "--object-format=sha256",
        _ => return Err("unsupported Git object format".into()),
    };
    let dir = scratch.join("verify.git");
    repository.git.run(
        None,
        "init",
        [
            OsStr::new("--bare"),
            OsStr::new("--quiet"),
            OsStr::new("--template="),
            OsStr::new(format),
            dir.as_os_str(),
        ],
        &[],
    )?;

    let objects = repository.dir.join("objects");
    let mut alternate = objects.into_os_string().into_encoded_bytes();
    if alternate.contains(&b'\n') || alternate.contains(&b'\r') {
        return Err("repository object path contains a line break".into());
    }
    alternate.push(b'\n');
    fs::write(dir.join("objects/info/alternates"), alternate)?;

    let checkout = Repository {
        git: repository.git,
        dir,
    };
    let args = [
        OsStr::new("--no-tags"),
        OsStr::new("--no-write-fetch-head"),
        OsStr::new("--no-auto-maintenance"),
        OsStr::new("--"),
        bundle.as_os_str(),
        OsStr::new("refs/heads/*:refs/verify/heads/*"),
        OsStr::new("refs/tags/*:refs/verify/tags/*"),
    ];
    checkout.run("fetch", args, &[])?;
    Ok(checkout)
}

fn commits(log: &[u8]) -> Result<Vec<[&str; 7]>, Failure> {
    if log.is_empty() {
        return Ok(Vec::new());
    }
    let log = log
        .strip_suffix(b"\0")
        .ok_or("unterminated Git commit output")?;
    let fields: Vec<_> = as_text(log)?.split('\0').collect();
    let (records, extra) = fields.as_chunks::<7>();
    if !extra.is_empty() || records.iter().any(|record| !is_oid(record[0])) {
        return Err("invalid Git commit output".into());
    }
    Ok(records.to_vec())
}

fn check_identities(config: &Repo, commits: &[[&str; 7]]) -> Result<(), Failure> {
    let allowed = |name: &str, email: &str| {
        config
            .author_allow
            .iter()
            .any(|allowed| allowed == name || allowed == email)
    };
    for &[oid, author, author_email, _, committer, committer_email, _] in commits {
        if !allowed(author, author_email) || !allowed(committer, committer_email) {
            return Err(Failure::new(
                BAD_AUTHOR,
                format!("commit {oid} has an author or committer outside the allowlist"),
            ));
        }
    }
    if config
        .date_min
        .zip(config.date_max)
        .is_some_and(|(min, max)| min > max)
    {
        return Err("date_min must be at or before date_max".into());
    }
    for &[oid, _, _, authored, _, _, committed] in commits {
        for date in [authored, committed] {
            let date = DateTime::parse_from_rfc3339(date)
                .map_err(|_| Failure::new(BAD_DATE, format!("commit {oid} has an invalid date")))?;
            if config.date_min.is_some_and(|min| date < min)
                || config.date_max.is_some_and(|max| date > max)
            {
                return Err(Failure::new(
                    BAD_DATE,
                    format!("commit {oid} is outside the date window"),
                ));
            }
        }
    }
    Ok(())
}

fn gate(
    config: &Repo,
    details: &mut Vec<String>,
    code: &'static str,
    message: &str,
) -> Result<(), Failure> {
    match config.bundle_gates {
        BundleGates::Fail => Err(Failure::new(code, message)),
        BundleGates::Warn => {
            details.push(format!("{code}: {message}"));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[allow(dead_code)]
    mod cases {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../oxidepm/crates/oxidepm-core/tests/fixtures/timestamp_cases.rs"
        ));
    }

    type ConfigTime = chrono::DateTime<chrono::FixedOffset>;

    fn try_at(secs: i64, nanos: u32) -> Option<ConfigTime> {
        chrono::DateTime::from_timestamp(secs, nanos).map(|dt| dt.fixed_offset())
    }

    fn parts(time: ConfigTime) -> (i64, u32) {
        (time.timestamp(), time.timestamp_subsec_nanos())
    }

    fn base_repo(date_min: Option<ConfigTime>, date_max: Option<ConfigTime>) -> Repo {
        Repo {
            name: "r".into(),
            path: "/srv/r".into(),
            base: "origin/main".into(),
            frozen: Vec::new(),
            ceilings: Vec::new(),
            total_max_lines: None,
            author_allow: vec!["Alice".into()],
            date_min,
            date_max,
            max_bundle_bytes: 1024,
            bundle_gates: BundleGates::Fail,
            ci: None,
        }
    }

    #[test]
    fn config_date_window_reads_with_the_relaxed_rfc3339_profile() {
        cases::check_timestamp_reader(cases::Profile::Relaxed, |text| {
            let quoted = toml::Value::String(text.to_string()).to_string();
            let raw = format!(
                "[[repo]]\nname = \"r\"\npath = \"/srv/r\"\ndate_min = {quoted}\ndate_max = {quoted}\n"
            );
            let cfg: Config = toml::from_str(&raw).ok()?;
            let repo = cfg.repo("r").ok()?;
            let min = repo.date_min?;
            let max = repo.date_max?;
            assert_eq!(parts(min), parts(max));
            Some(parts(min))
        });
    }

    #[test]
    fn commit_dates_read_with_the_strict_rfc3339_profile() {
        cases::check_timestamp_filter(cases::Profile::Strict, |text, (secs, nanos)| {
            let Some(min) = try_at(secs, nanos) else {
                return false;
            };
            let repo = base_repo(Some(min), None);
            check_identities(
                &repo,
                &[[
                    "0123456789abcdef",
                    "Alice",
                    "alice@example.invalid",
                    text,
                    "Alice",
                    "alice@example.invalid",
                    text,
                ]],
            )
            .is_ok()
        });
    }

    #[test]
    fn commit_dates_respect_window_bounds_across_offsets() {
        let min = try_at(1_796_906_096, 123_400_000).unwrap();
        let max = try_at(1_796_906_096, 123_456_789).unwrap();
        let repo = base_repo(Some(min), Some(max));
        let commit = |date: &str| {
            check_identities(
                &repo,
                &[[
                    "0123456789abcdef",
                    "Alice",
                    "alice@example.invalid",
                    date,
                    "Alice",
                    "alice@example.invalid",
                    date,
                ]],
            )
        };
        assert!(commit("2026-12-10T12:34:56.123400Z").is_ok());
        assert!(commit("2026-12-10T14:34:56.123456789+02:00").is_ok());
        assert!(commit("2026-12-10T12:34:56.123399999Z").is_err());
        assert!(commit("2026-12-10T12:34:56.123456790Z").is_err());
    }
}
