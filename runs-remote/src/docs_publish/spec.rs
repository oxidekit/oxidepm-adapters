use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::net::Ipv6Addr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use oxidepm_adapter_proto::text::has_control;
use oxidepm_adapter_runs::skeleton::valid_campaign;
use oxidepm_adapter_runs::summary::{Summary, SummaryRowVerdict, SummaryVerdict};
use oxidepm_adapter_runs_kit::confine::{confine, confine_remote, valid_host};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

const SPEC_BYTES: u64 = 64 * 1024;
const SUMMARY_BYTES: u64 = 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Spec {
    pub name: String,
    pub host: String,
    pub site_dir: String,
    pub remote_dir: String,
    pub remote_base: String,
    pub tree: Option<String>,
    pub gates: Gates,
    pub live: Vec<Live>,
    #[serde(default = "default_wait")]
    pub live_wait_secs: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Gates {
    lint_summary: String,
    build_summary: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Live {
    pub url: String,
    pub expect: String,
    #[serde(default = "default_status")]
    pub status: u16,
}

fn default_wait() -> u64 {
    10
}

fn default_status() -> u16 {
    200
}

impl Spec {
    pub fn load(cwd: &Path, path: &str) -> io::Result<Self> {
        let path = local_path(cwd, path).map_err(|error| problem("spec", error))?;
        let bytes = read(&path, SPEC_BYTES).map_err(|error| problem("spec", error))?;
        let text = std::str::from_utf8(&bytes).map_err(|error| problem("spec", error))?;
        let mut spec: Self =
            toml::from_str(text).map_err(|error| problem("spec", error.message()))?;
        if !valid_campaign(&spec.name) {
            return Err(problem("name", "expected a campaign name"));
        }
        spec.rsync_host()?;
        if spec.remote_base == "/" || Path::new(&spec.remote_dir).components().count() < 3 {
            return Err(problem(
                "remote_dir",
                "must be a subdirectory of remote_base at least two levels below /",
            ));
        }
        for suffix in ["", ".next", ".prev", ".bad"] {
            let path = format!("{}{suffix}", spec.remote_dir);
            if path == spec.remote_base {
                return Err(problem("remote_dir", "must be strictly under remote_base"));
            }
            confine_remote(&spec.remote_base, &path)
                .map_err(|error| problem("remote_dir", error))?;
        }
        if !(1..=10).contains(&spec.live.len()) {
            return Err(problem("live", "expected 1 to 10 checks"));
        }
        if spec.live_wait_secs > 120 {
            return Err(problem("live_wait_secs", "must be 0 to 120 seconds"));
        }
        for (index, check) in spec.live.iter_mut().enumerate() {
            check.url = http_url(&check.url)
                .map_err(|reason| problem(&format!("live check {}", index + 1), reason))?;
            if check.expect.is_empty() || !(100..=599).contains(&check.status) {
                return Err(problem(
                    &format!("live check {}", index + 1),
                    "expected a nonempty body marker and HTTP status 100 to 599",
                ));
            }
        }
        Ok(spec)
    }

    pub fn rsync_host(&self) -> io::Result<String> {
        if valid_host(&self.host) {
            let (user, host) = self
                .host
                .rsplit_once('@')
                .map_or(("", self.host.as_str()), |(user, host)| (user, host));
            if !host.is_empty()
                && !host.starts_with('-')
                && !user.contains(['@', ':'])
                && !self.host.starts_with('@')
            {
                if !host.contains(':') {
                    return Ok(self.host.clone());
                }
                if host.parse::<Ipv6Addr>().is_ok() {
                    return Ok(if user.is_empty() {
                        format!("[{host}]")
                    } else {
                        format!("{user}@[{host}]")
                    });
                }
            }
        }
        Err(problem("host", "invalid SSH destination"))
    }

    pub fn check_gates(&self, cwd: &Path, state: &Path) -> io::Result<String> {
        let lint = proof(cwd, state, "lint_summary", &self.gates.lint_summary)?;
        let build = proof(cwd, state, "build_summary", &self.gates.build_summary)?;
        if lint != build {
            return Err(problem(
                "build_summary",
                "tree_hash differs from lint_summary",
            ));
        }
        if self.tree.as_ref().is_some_and(|expected| expected != &lint) {
            return Err(problem(
                "tree",
                "lint_summary and build_summary differ from the tree label",
            ));
        }
        Ok(lint)
    }
}

fn http_url(raw: &str) -> Result<String, &'static str> {
    let error = "expected an HTTP or HTTPS URL without credentials";
    let (scheme, rest) = raw.split_once("://").ok_or(error)?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https")
        || authority.is_empty()
        || authority.contains('@')
        || raw.contains('\\')
        || has_control(raw, false)
    {
        return Err(error);
    }
    let url = Url::parse(raw).map_err(|_| error)?;
    if url.host().is_none() || !url.username().is_empty() || url.password().is_some() {
        return Err(error);
    }
    Ok(url.into())
}

fn proof(cwd: &Path, state: &Path, label: &str, path: &str) -> io::Result<String> {
    let refuse = |error: &str| problem(label, error);
    let path = summary_path(cwd, state, path).map_err(|error| refuse(&error.to_string()))?;
    let bytes = read(&path, SUMMARY_BYTES).map_err(|error| refuse(&error.to_string()))?;
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|error| refuse(&error.to_string()))?;
    let summary: Summary =
        serde_json::from_slice(&bytes).map_err(|error| refuse(&error.to_string()))?;
    if value["schema"] != "runs-summary"
        || value["version"] != 1
        || serde_json::to_value(&summary)? != value
        || !valid_campaign(&summary.run_id)
        || summary.rows.iter().any(|row| {
            row.text.chars().nth(200).is_some()
                || row.log_sha256.len() != 64
                || !row
                    .log_sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                || (row.verdict == SummaryRowVerdict::Pass) != row.code.is_none()
        })
    {
        return Err(refuse("expected a runs-summary version 1 file"));
    }
    if summary.verdict != SummaryVerdict::Pass {
        return Err(refuse(&format!("verdict is {}", value["verdict"])));
    }
    if Summary::verdict_from_rows(
        &summary.rows,
        &summary.areas_declared,
        &summary.areas_covered,
    ) != SummaryVerdict::Pass
    {
        return Err(refuse("rows or coverage do not support a PASS verdict"));
    }
    summary
        .tree_hash
        .filter(|tree| !tree.trim().is_empty() && !has_control(tree, false))
        .ok_or_else(|| refuse("expected a nonempty tree_hash"))
}

fn summary_path(cwd: &Path, state: &Path, path: &str) -> io::Result<PathBuf> {
    let local_summaries = state.join("runs/summaries");
    let runs_summaries = state.with_file_name("runs").join("runs/summaries");
    let candidate = Path::new(path);
    for base in [&local_summaries, &runs_summaries] {
        if candidate.is_absolute() && candidate.starts_with(base) {
            return local_path(base, path);
        }
        if let Ok(real_base) = fs::canonicalize(base) {
            if candidate.is_absolute() && candidate.starts_with(&real_base) {
                return local_path(&real_base, path);
            }
        }
    }
    let local = local_path(cwd, path)?;
    if local.exists() || !Path::new(path).starts_with("runs/summaries") {
        return Ok(local);
    }
    let relative = Path::new(path)
        .strip_prefix("runs/summaries")
        .expect("checked summary path prefix");
    let relative = relative.to_str().expect("summary path is UTF-8");
    if local_summaries.exists() {
        let local = local_path(&local_summaries, relative)?;
        if local.exists() {
            return Ok(local);
        }
    }
    local_path(&runs_summaries, relative)
}

pub(super) fn local_path(base: &Path, path: &str) -> io::Result<PathBuf> {
    let path = confine(base, path).map_err(io::Error::other)?;
    let normalized_base = confine(base, ".").map_err(io::Error::other)?;
    let relative = path
        .strip_prefix(&normalized_base)
        .map_err(|_| io::Error::other("path is outside the base directory"))?;
    let mut prefix = fs::canonicalize(base)?;
    for part in relative.components() {
        prefix.push(part);
        match fs::symlink_metadata(&prefix) {
            Ok(meta) if meta.is_symlink() => {
                return Err(io::Error::other("symbolic links are not allowed"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error),
        }
    }
    Ok(path)
}

pub(super) fn open_regular(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    Ok(file)
}

fn read(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open_regular(path)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other("file exceeds the size limit"));
    }
    Ok(bytes)
}

pub(super) fn problem(field: &str, error: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("{field}: {error}"))
}
