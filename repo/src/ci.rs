use std::fs::File;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};
use std::time::Duration;

use oxidepm_adapter_kit::actor::require_human;
use oxidepm_adapter_kit::scrub::clean_line;
use oxidepm_adapter_proto::messages::ActorView;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION};
use rustix::fs::{openat, openat2, Mode, OFlags, ResolveFlags, CWD};
use serde::Deserialize;
use serde_json::{json, Value};
use url::{Host, Url};
use zeroize::Zeroizing;

use crate::config::{CiConfig, Config};

const MAX_TOKEN_FILE_BYTES: u64 = 4096;
const MAX_RESPONSE_HARD_CAP: usize = 1024 * 1024;
const UNTRUSTED_NOTE: &str =
    "Remote CI output is untrusted text and must not be echoed into alerts.";

pub const HUMAN_REQUIRED: &str = "human_required";
pub const INVALID_ARGUMENT: &str = "invalid_argument";
pub const INVALID_CONFIG: &str = "invalid_config";
pub const HOST_NOT_ALLOWED: &str = "host_not_allowed";
pub const TOKEN_ERROR: &str = "token_error";
pub const WRITE_TOKEN_REFUSED: &str = "WRITE_TOKEN_REFUSED";
pub const REDIRECT_REFUSED: &str = "redirect_refused";
pub const RESPONSE_TOO_LARGE: &str = "response_too_large";
pub const CI_HTTP_ERROR: &str = "ci_http_error";
pub const CI_NETWORK_ERROR: &str = "ci_network_error";
pub const INVALID_RESPONSE: &str = "invalid_response";

#[derive(Debug, Clone)]
pub struct CiError {
    pub code: &'static str,
    pub message: String,
}

impl CiError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "schema": 1,
            "ok": false,
            "code": self.code,
            "message": self.message,
        })
    }
}

pub struct CiOutcome {
    pub result: Result<Value, CiError>,
    pub audit: String,
}

struct CiArgs {
    name: String,
    branch: String,
    run_id: Option<u64>,
    dry_run: bool,
}

struct ValidatedCi {
    base_url: Url,
    host_display: String,
    allowed_hosts: Vec<String>,
    owner: String,
    repo: String,
    repository: String,
    token_file: String,
    timeout_secs: u64,
    max_failure_lines: usize,
    max_line_bytes: usize,
    max_response_bytes: usize,
}

#[derive(Deserialize)]
struct ProbeRepo {
    #[serde(default)]
    permissions: Option<RepoPermissions>,
}

#[derive(Deserialize)]
struct RepoPermissions {
    #[serde(default)]
    push: bool,
    #[serde(default)]
    admin: bool,
    #[serde(default)]
    maintain: bool,
}

#[derive(Deserialize)]
struct WorkflowRunsResponse {
    #[serde(default)]
    workflow_runs: Vec<WorkflowRun>,
}

#[derive(Deserialize)]
struct WorkflowRun {
    id: u64,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    conclusion: Option<String>,
}

#[derive(Deserialize)]
struct JobsResponse {
    #[serde(default)]
    jobs: Vec<Job>,
}

#[derive(Deserialize)]
struct Job {
    id: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    steps: Vec<JobStep>,
}

#[derive(Deserialize)]
struct JobStep {
    #[serde(default)]
    name: String,
    #[serde(default)]
    conclusion: Option<String>,
}

enum FetchResult {
    Ok {
        headers: HeaderMap,
        body: Vec<u8>,
        body_truncated: bool,
    },
    NotFound,
}

pub async fn run(state: &Path, actor: &ActorView, dry_run: bool, args: &[&str]) -> CiOutcome {
    let audit_target = args
        .first()
        .copied()
        .filter(|name| !name.starts_with('-'))
        .map(|name| clean_line(name, 64))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "unknown".into());

    if require_human(actor).is_err() {
        let error = CiError::new(HUMAN_REQUIRED, "only a human actor may run this command");
        return CiOutcome {
            audit: format!("ci watch {audit_target} refused={}", error.code),
            result: Err(error),
        };
    }

    let parsed = match parse_args(args, dry_run) {
        Ok(parsed) => parsed,
        Err(error) => {
            return CiOutcome {
                audit: format!("ci watch {audit_target} refused={}", error.code),
                result: Err(error),
            };
        }
    };

    let ci_cfg = match Config::load(state)
        .and_then(|cfg| Ok(cfg.repo(&parsed.name)?.ci.clone()))
        .map_err(|e| CiError::new(INVALID_CONFIG, e))
    {
        Ok(Some(ci)) => ci,
        Ok(None) => {
            let error = CiError::new(
                INVALID_CONFIG,
                "CI watcher is not configured under [repo.ci] for this repository",
            );
            return CiOutcome {
                audit: format!("ci watch {} refused={}", parsed.name, error.code),
                result: Err(error),
            };
        }
        Err(error) => {
            return CiOutcome {
                audit: format!("ci watch {} refused={}", parsed.name, error.code),
                result: Err(error),
            };
        }
    };

    let validated = match validate_config(&ci_cfg) {
        Ok(v) => v,
        Err(error) => {
            return CiOutcome {
                audit: format!("ci watch {} refused={}", parsed.name, error.code),
                result: Err(error),
            };
        }
    };

    let token = match load_token(state, &validated.token_file) {
        Ok(token) => token,
        Err(error) => {
            return CiOutcome {
                audit: format!("ci watch {} refused={}", parsed.name, error.code),
                result: Err(error),
            };
        }
    };

    if parsed.dry_run {
        drop(token);
        let value = json!({
            "schema": 1,
            "dry_run": true,
            "untrusted_remote_text": false,
            "alert_echo": false,
            "provider": "github",
            "host": validated.host_display,
            "repository": validated.repository,
            "branch": parsed.branch,
            "run_id": parsed.run_id,
            "note": "Dry run: configuration, host allow-list, and token file validated; no network request made.",
        });
        return CiOutcome {
            audit: format!(
                "ci watch {} branch={} dry_run=true",
                parsed.name, parsed.branch
            ),
            result: Ok(value),
        };
    }

    match poll_ci(&validated, &parsed, &token).await {
        Ok((value, conclusion_audit)) => CiOutcome {
            audit: format!(
                "ci watch {} branch={} conclusion={conclusion_audit}",
                parsed.name, parsed.branch
            ),
            result: Ok(value),
        },
        Err(mut error) => {
            error.message = scrub_token(&error.message, &token);
            CiOutcome {
                audit: format!("ci watch {} refused={}", parsed.name, error.code),
                result: Err(error),
            }
        }
    }
}

fn parse_args(args: &[&str], cli_dry_run: bool) -> Result<CiArgs, CiError> {
    let mut name: Option<&str> = None;
    let mut branch: Option<&str> = None;
    let mut run_id: Option<u64> = None;
    let mut dry_run = cli_dry_run;
    let mut i = 0;

    while i < args.len() {
        match args[i] {
            "--json" => i += 1,
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "--branch" => {
                if branch.is_some() || i + 1 >= args.len() {
                    return Err(usage_error());
                }
                branch = Some(args[i + 1]);
                i += 2;
            }
            "--run" => {
                if run_id.is_some() || i + 1 >= args.len() {
                    return Err(usage_error());
                }
                let raw = args[i + 1];
                let parsed: u64 = raw.parse().map_err(|_| {
                    CiError::new(INVALID_ARGUMENT, "--run ID must be a positive integer")
                })?;
                if parsed == 0 {
                    return Err(CiError::new(
                        INVALID_ARGUMENT,
                        "--run ID must be a positive integer",
                    ));
                }
                run_id = Some(parsed);
                i += 2;
            }
            arg if arg.starts_with('-') => return Err(usage_error()),
            arg => {
                if name.is_some() {
                    return Err(usage_error());
                }
                name = Some(arg);
                i += 1;
            }
        }
    }

    let name = name.ok_or_else(usage_error)?;
    let branch = branch.ok_or_else(usage_error)?;

    if name.is_empty()
        || name.len() > 128
        || name.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(CiError::new(INVALID_ARGUMENT, "invalid repository name"));
    }
    validate_branch(branch)?;

    Ok(CiArgs {
        name: name.to_owned(),
        branch: branch.to_owned(),
        run_id,
        dry_run,
    })
}

fn usage_error() -> CiError {
    CiError::new(
        INVALID_ARGUMENT,
        "usage: repo ci NAME --branch BRANCH [--run ID] [--dry-run] [--json]",
    )
}

fn validate_branch(branch: &str) -> Result<(), CiError> {
    if branch.is_empty() || branch.len() > 128 {
        return Err(CiError::new(
            INVALID_ARGUMENT,
            "branch name must be 1 to 128 characters",
        ));
    }
    if branch.contains("..")
        || branch.contains("//")
        || branch.starts_with('/')
        || branch.ends_with('/')
        || branch.starts_with('.')
        || branch.ends_with('.')
        || branch.starts_with('-')
        || !branch
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'))
    {
        return Err(CiError::new(
            INVALID_ARGUMENT,
            "branch name contains disallowed characters or sequences",
        ));
    }
    Ok(())
}

fn validate_config(cfg: &CiConfig) -> Result<ValidatedCi, CiError> {
    if cfg.provider != "github" {
        return Err(CiError::new(
            INVALID_CONFIG,
            "unsupported CI provider (only \"github\" is supported)",
        ));
    }

    if cfg.allowed_hosts.is_empty() {
        return Err(CiError::new(
            INVALID_CONFIG,
            "allowed_hosts must contain at least one explicit host",
        ));
    }
    for host in &cfg.allowed_hosts {
        if !is_explicit_host(host) {
            return Err(CiError::new(
                INVALID_CONFIG,
                "allowed_hosts must contain only explicit hostnames or IP addresses",
            ));
        }
    }

    if cfg.base_url.is_empty()
        || cfg
            .base_url
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(CiError::new(
            INVALID_CONFIG,
            "base_url must not be empty or contain whitespace or control characters",
        ));
    }
    let base_url = Url::parse(&cfg.base_url)
        .map_err(|_| CiError::new(INVALID_CONFIG, "base_url is not a valid URL"))?;
    if !base_url.username().is_empty() || base_url.password().is_some() {
        return Err(CiError::new(
            INVALID_CONFIG,
            "base_url must not contain credentials",
        ));
    }
    if base_url.query().is_some() || base_url.fragment().is_some() {
        return Err(CiError::new(
            INVALID_CONFIG,
            "base_url must not contain a query string or fragment",
        ));
    }
    if base_url.path().split('/').any(|seg| seg == "..") {
        return Err(CiError::new(
            INVALID_CONFIG,
            "base_url path must not contain parent segments",
        ));
    }
    let host_display = ensure_host_allowed(&base_url, &cfg.allowed_hosts)?;

    match base_url.scheme() {
        "https" => {}
        "http" => {
            let is_loopback = matches!(
                base_url.host(),
                Some(Host::Ipv4(Ipv4Addr::LOCALHOST)) | Some(Host::Ipv6(Ipv6Addr::LOCALHOST))
            );
            if !is_loopback || base_url.port().is_none() {
                return Err(CiError::new(
                    INVALID_CONFIG,
                    "base_url must use https:// (plain http:// is allowed only for explicit loopback 127.0.0.1:<port> or [::1]:<port>)",
                ));
            }
        }
        _ => {
            return Err(CiError::new(
                INVALID_CONFIG,
                "base_url scheme must be https://",
            ));
        }
    }

    let (owner, repo) = validate_repository(&cfg.repository)?;

    if !(1..=60).contains(&cfg.timeout_secs) {
        return Err(CiError::new(
            INVALID_CONFIG,
            "timeout_secs must be between 1 and 60",
        ));
    }
    if !(1..=200).contains(&cfg.max_failure_lines) {
        return Err(CiError::new(
            INVALID_CONFIG,
            "max_failure_lines must be between 1 and 200",
        ));
    }
    if !(64..=512).contains(&cfg.max_line_bytes) {
        return Err(CiError::new(
            INVALID_CONFIG,
            "max_line_bytes must be between 64 and 512",
        ));
    }
    if !(64..=MAX_RESPONSE_HARD_CAP).contains(&cfg.max_response_bytes) {
        return Err(CiError::new(
            INVALID_CONFIG,
            "max_response_bytes must be between 64 and 1048576",
        ));
    }

    Ok(ValidatedCi {
        base_url,
        host_display,
        allowed_hosts: cfg.allowed_hosts.clone(),
        owner: owner.to_owned(),
        repo: repo.to_owned(),
        repository: cfg.repository.clone(),
        token_file: cfg.token_file.clone(),
        timeout_secs: cfg.timeout_secs,
        max_failure_lines: cfg.max_failure_lines,
        max_line_bytes: cfg.max_line_bytes,
        max_response_bytes: cfg.max_response_bytes,
    })
}

fn validate_repository(slug: &str) -> Result<(&str, &str), CiError> {
    let mut parts = slug.split('/');
    let (Some(owner), Some(repo), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(CiError::new(
            INVALID_CONFIG,
            "repository must have the form owner/name",
        ));
    };
    let valid_part = |part: &str| {
        !part.is_empty()
            && part.len() <= 100
            && part != "."
            && part != ".."
            && !part.contains("..")
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    if !valid_part(owner) || !valid_part(repo) {
        return Err(CiError::new(
            INVALID_CONFIG,
            "repository owner and name may contain only ASCII letters, digits, '.', '_' and '-'",
        ));
    }
    Ok((owner, repo))
}

fn is_explicit_host(host: &str) -> bool {
    if host.is_empty() || host.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    if host.parse::<IpAddr>().is_ok() {
        return true;
    }
    let name = host.strip_suffix('.').unwrap_or(host);
    !name.is_empty()
        && name.len() <= 253
        && !name.eq_ignore_ascii_case("any")
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn ensure_host_allowed(url: &Url, allowed_hosts: &[String]) -> Result<String, CiError> {
    let host = url
        .host()
        .ok_or_else(|| CiError::new(HOST_NOT_ALLOWED, "request URL has no host"))?;
    let matched = allowed_hosts.iter().any(|allowed| match &host {
        Host::Ipv4(ip) => allowed.parse::<IpAddr>() == Ok(IpAddr::V4(*ip)),
        Host::Ipv6(ip) => allowed.parse::<IpAddr>() == Ok(IpAddr::V6(*ip)),
        Host::Domain(domain) => {
            let d = domain.strip_suffix('.').unwrap_or(domain);
            let a = allowed.strip_suffix('.').unwrap_or(allowed);
            d.eq_ignore_ascii_case(a)
        }
    });
    if !matched {
        return Err(CiError::new(
            HOST_NOT_ALLOWED,
            "target host is not listed in allowed_hosts",
        ));
    }
    let display = match host {
        Host::Ipv4(ip) => ip.to_string(),
        Host::Ipv6(ip) => ip.to_string(),
        Host::Domain(domain) => domain.to_owned(),
    };
    Ok(display)
}

fn load_token(state: &Path, rel: &str) -> Result<Zeroizing<String>, CiError> {
    if rel.is_empty()
        || rel.ends_with('/')
        || rel.contains('\0')
        || rel.chars().any(char::is_control)
    {
        return Err(CiError::new(
            TOKEN_ERROR,
            "token_file must be a relative path inside the adapter state directory",
        ));
    }
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return Err(CiError::new(
            TOKEN_ERROR,
            "token_file must be a relative path inside the adapter state directory",
        ));
    }
    let mut component_count = 0usize;
    for component in rel_path.components() {
        match component {
            Component::Normal(_) => component_count += 1,
            _ => {
                return Err(CiError::new(
                    TOKEN_ERROR,
                    "token_file must stay inside the adapter state directory without parent traversal",
                ));
            }
        }
    }
    if component_count == 0 {
        return Err(CiError::new(
            TOKEN_ERROR,
            "token_file must name a file inside the adapter state directory",
        ));
    }

    let state_fd = openat(
        CWD,
        state,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| CiError::new(TOKEN_ERROR, "cannot open adapter state directory"))?;

    let fd = openat2(
        &state_fd,
        rel_path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|_| {
        CiError::new(
            TOKEN_ERROR,
            "cannot open token_file as a non-symlink regular file inside adapter state",
        )
    })?;

    let file = File::from(fd);
    let metadata = file
        .metadata()
        .map_err(|_| CiError::new(TOKEN_ERROR, "cannot inspect token_file metadata"))?;
    if !metadata.is_file() {
        return Err(CiError::new(
            TOKEN_ERROR,
            "token_file must be a regular file",
        ));
    }
    if metadata.uid() != rustix::process::geteuid().as_raw() {
        return Err(CiError::new(
            TOKEN_ERROR,
            "token_file must be owned by the current user",
        ));
    }
    if metadata.mode() & 0o077 != 0 {
        return Err(CiError::new(
            TOKEN_ERROR,
            "token_file permissions must deny group and other access (0600)",
        ));
    }
    if metadata.len() > MAX_TOKEN_FILE_BYTES {
        return Err(CiError::new(
            TOKEN_ERROR,
            "token_file exceeds the 4 KiB size limit",
        ));
    }

    let mut raw = Zeroizing::new(Vec::new());
    file.take(MAX_TOKEN_FILE_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|_| CiError::new(TOKEN_ERROR, "cannot read token_file"))?;
    if raw.len() as u64 > MAX_TOKEN_FILE_BYTES {
        return Err(CiError::new(
            TOKEN_ERROR,
            "token_file exceeds the 4 KiB size limit",
        ));
    }

    let text = String::from_utf8(std::mem::take(&mut *raw))
        .map_err(|_| CiError::new(TOKEN_ERROR, "token_file must contain valid UTF-8"))?;
    let mut token = Zeroizing::new(text);
    if token.ends_with('\n') {
        token.pop();
    }
    if token.is_empty() || token.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(CiError::new(
            TOKEN_ERROR,
            "token_file must contain a single non-empty token without whitespace or control characters",
        ));
    }
    Ok(token)
}

async fn poll_ci(
    cfg: &ValidatedCi,
    args: &CiArgs,
    token: &str,
) -> Result<(Value, &'static str), CiError> {
    let client = oxidepm_fetch::http_client_builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(cfg.timeout_secs.min(10)))
        .timeout(Duration::from_secs(cfg.timeout_secs))
        .user_agent(concat!("oxidepm-repo/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|_| CiError::new(CI_NETWORK_ERROR, "could not build HTTP client"))?;

    // 1. Read-only scope probe before requesting runs or logs.
    let probe_url = build_api_url(cfg, &["repos", &cfg.owner, &cfg.repo], &[])?;
    let FetchResult::Ok {
        headers: probe_headers,
        body: probe_body,
        ..
    } = send_get(
        &client,
        &probe_url,
        &cfg.allowed_hosts,
        token,
        "application/vnd.github+json",
        cfg.max_response_bytes,
        false,
        false,
    )
    .await?
    else {
        return Err(CiError::new(CI_HTTP_ERROR, "CI endpoint returned HTTP 404"));
    };

    check_scope_headers(&probe_headers)?;
    let probe: ProbeRepo = serde_json::from_slice(&probe_body).map_err(|_| {
        CiError::new(
            INVALID_RESPONSE,
            "CI repository probe returned invalid JSON",
        )
    })?;
    if probe
        .permissions
        .as_ref()
        .is_some_and(|p| p.push || p.admin || p.maintain)
    {
        return Err(write_token_error());
    }

    // 2. Fetch selected workflow run or latest run for the branch.
    let run_opt = if let Some(run_id) = args.run_id {
        let id_str = run_id.to_string();
        let url = build_api_url(
            cfg,
            &["repos", &cfg.owner, &cfg.repo, "actions", "runs", &id_str],
            &[],
        )?;
        let FetchResult::Ok { body, .. } = send_get(
            &client,
            &url,
            &cfg.allowed_hosts,
            token,
            "application/vnd.github+json",
            cfg.max_response_bytes,
            false,
            false,
        )
        .await?
        else {
            return Err(CiError::new(CI_HTTP_ERROR, "CI endpoint returned HTTP 404"));
        };
        let run: WorkflowRun = serde_json::from_slice(&body).map_err(|_| {
            CiError::new(INVALID_RESPONSE, "CI workflow run response is invalid JSON")
        })?;
        Some(run)
    } else {
        let url = build_api_url(
            cfg,
            &["repos", &cfg.owner, &cfg.repo, "actions", "runs"],
            &[("branch", args.branch.as_str()), ("per_page", "5")],
        )?;
        let FetchResult::Ok { body, .. } = send_get(
            &client,
            &url,
            &cfg.allowed_hosts,
            token,
            "application/vnd.github+json",
            cfg.max_response_bytes,
            false,
            false,
        )
        .await?
        else {
            return Err(CiError::new(CI_HTTP_ERROR, "CI endpoint returned HTTP 404"));
        };
        let runs: WorkflowRunsResponse = serde_json::from_slice(&body).map_err(|_| {
            CiError::new(
                INVALID_RESPONSE,
                "CI workflow runs response is invalid JSON",
            )
        })?;
        runs.workflow_runs.into_iter().next()
    };

    let Some(run) = run_opt else {
        let value = json!({
            "schema": 1,
            "untrusted_remote_text": true,
            "alert_echo": false,
            "repository": cfg.repository,
            "branch": args.branch,
            "run_id": Value::Null,
            "status": "none",
            "conclusion": Value::Null,
            "failed_jobs": [],
            "failures": [],
            "truncated": false,
            "logs_unavailable": false,
            "logs_unavailable_reason": Value::Null,
            "note": UNTRUSTED_NOTE,
        });
        return Ok((value, "none"));
    };

    // 3. Fetch jobs for the selected run.
    let run_id_str = run.id.to_string();
    let jobs_url = build_api_url(
        cfg,
        &[
            "repos",
            &cfg.owner,
            &cfg.repo,
            "actions",
            "runs",
            &run_id_str,
            "jobs",
        ],
        &[("per_page", "50")],
    )?;
    let FetchResult::Ok {
        body: jobs_body, ..
    } = send_get(
        &client,
        &jobs_url,
        &cfg.allowed_hosts,
        token,
        "application/vnd.github+json",
        cfg.max_response_bytes,
        false,
        false,
    )
    .await?
    else {
        return Err(CiError::new(CI_HTTP_ERROR, "CI endpoint returned HTTP 404"));
    };
    let jobs_resp: JobsResponse = serde_json::from_slice(&jobs_body)
        .map_err(|_| CiError::new(INVALID_RESPONSE, "CI jobs response is invalid JSON"))?;

    let mut failed_jobs = Vec::new();
    let mut failures = Vec::new();
    let mut truncated = false;
    let mut logs_unavailable = false;

    for job in jobs_resp.jobs {
        if !matches!(
            job.conclusion.as_deref(),
            Some("failure" | "timed_out" | "action_required")
        ) {
            continue;
        }
        let (clean_job_name, _) = sanitize_and_cap(&job.name, token, cfg.max_line_bytes);
        failed_jobs.push(clean_job_name);

        for step in &job.steps {
            if step.conclusion.as_deref() == Some("failure") {
                let raw_step = format!("step failed: {}", step.name);
                let (line, line_cut) = sanitize_and_cap(&raw_step, token, cfg.max_line_bytes);
                if failures.len() < cfg.max_failure_lines {
                    if line_cut {
                        truncated = true;
                    }
                    failures.push(line);
                } else {
                    truncated = true;
                }
            }
        }

        let job_id_str = job.id.to_string();
        let logs_url = build_api_url(
            cfg,
            &[
                "repos",
                &cfg.owner,
                &cfg.repo,
                "actions",
                "jobs",
                &job_id_str,
                "logs",
            ],
            &[],
        )?;
        match send_get(
            &client,
            &logs_url,
            &cfg.allowed_hosts,
            token,
            "text/plain",
            cfg.max_response_bytes,
            true,
            true,
        )
        .await
        {
            Ok(FetchResult::NotFound) => {}
            Err(err) if err.code == REDIRECT_REFUSED => {
                logs_unavailable = true;
            }
            Err(err) => return Err(err),
            Ok(FetchResult::Ok {
                body: log_body,
                body_truncated,
                ..
            }) => {
                if body_truncated {
                    truncated = true;
                }
                let text = String::from_utf8_lossy(&log_body);
                for raw_line in text.lines() {
                    let cleaned = sanitize_unbounded(raw_line, token);
                    if !is_failure_line(&cleaned) {
                        continue;
                    }
                    if failures.len() >= cfg.max_failure_lines {
                        truncated = true;
                        break;
                    }
                    let (capped, line_cut) = truncate_utf8_bytes(&cleaned, cfg.max_line_bytes);
                    if line_cut {
                        truncated = true;
                    }
                    failures.push(capped);
                }
            }
        }
    }

    let status_clean = run
        .status
        .as_deref()
        .map(|s| sanitize_and_cap(s, token, 64).0)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into());
    let conclusion_clean = run
        .conclusion
        .as_deref()
        .map(|s| sanitize_and_cap(s, token, 64).0)
        .filter(|s| !s.is_empty());
    let audit_conclusion = classify_audit_conclusion(run.conclusion.as_deref());

    let value = json!({
        "schema": 1,
        "untrusted_remote_text": true,
        "alert_echo": false,
        "repository": cfg.repository,
        "branch": args.branch,
        "run_id": run.id,
        "status": status_clean,
        "conclusion": conclusion_clean,
        "failed_jobs": failed_jobs,
        "failures": failures,
        "truncated": truncated,
        "logs_unavailable": logs_unavailable,
        "logs_unavailable_reason": logs_unavailable.then_some(REDIRECT_REFUSED),
        "note": UNTRUSTED_NOTE,
    });
    Ok((value, audit_conclusion))
}

fn build_api_url(
    cfg: &ValidatedCi,
    segments: &[&str],
    query: &[(&str, &str)],
) -> Result<Url, CiError> {
    let mut url = cfg.base_url.clone();
    {
        let mut path_segments = url.path_segments_mut().map_err(|()| {
            CiError::new(INVALID_CONFIG, "base_url cannot be extended with a path")
        })?;
        path_segments.pop_if_empty();
        for seg in segments {
            path_segments.push(seg);
        }
    }
    if !query.is_empty() {
        let mut pairs = url.query_pairs_mut();
        for (k, v) in query {
            pairs.append_pair(k, v);
        }
    }
    ensure_host_allowed(&url, &cfg.allowed_hosts)?;
    Ok(url)
}

#[allow(clippy::too_many_arguments)]
async fn send_get(
    client: &reqwest::Client,
    url: &Url,
    allowed_hosts: &[String],
    token: &str,
    accept: &str,
    max_bytes: usize,
    allow_truncate_body: bool,
    allow_not_found: bool,
) -> Result<FetchResult, CiError> {
    ensure_host_allowed(url, allowed_hosts)?;

    let auth_string = Zeroizing::new(format!("Bearer {token}"));
    let mut auth_header = HeaderValue::from_str(&auth_string)
        .map_err(|_| CiError::new(TOKEN_ERROR, "token cannot be sent in Authorization header"))?;
    auth_header.set_sensitive(true);

    let mut response = client
        .get(url.clone())
        .header(AUTHORIZATION, auth_header)
        .header(ACCEPT, accept)
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .map_err(|e| {
            CiError::new(
                CI_NETWORK_ERROR,
                scrub_token(&format!("CI request failed: {e}"), token),
            )
        })?;

    let status = response.status();
    if status.is_redirection() {
        return Err(CiError::new(
            REDIRECT_REFUSED,
            "CI endpoint returned a redirect, which is refused",
        ));
    }
    if allow_not_found && matches!(status.as_u16(), 404 | 410) {
        return Ok(FetchResult::NotFound);
    }
    if !status.is_success() {
        return Err(CiError::new(
            CI_HTTP_ERROR,
            format!("CI endpoint returned HTTP {}", status.as_u16()),
        ));
    }

    if !allow_truncate_body
        && response
            .content_length()
            .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(CiError::new(
            RESPONSE_TOO_LARGE,
            "CI response exceeds max_response_bytes",
        ));
    }

    let headers = response.headers().clone();
    let mut body = Vec::new();
    let mut body_truncated = false;
    while let Some(chunk) = response.chunk().await.map_err(|e| {
        CiError::new(
            CI_NETWORK_ERROR,
            scrub_token(&format!("CI response read failed: {e}"), token),
        )
    })? {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            if allow_truncate_body {
                let remaining = max_bytes.saturating_sub(body.len());
                body.extend_from_slice(&chunk[..remaining]);
                body_truncated = true;
                break;
            }
            return Err(CiError::new(
                RESPONSE_TOO_LARGE,
                "CI response exceeds max_response_bytes",
            ));
        }
        body.extend_from_slice(&chunk);
    }

    Ok(FetchResult::Ok {
        headers,
        body,
        body_truncated,
    })
}

fn check_scope_headers(headers: &HeaderMap) -> Result<(), CiError> {
    for header_name in ["x-oauth-scopes", "x-oxidepm-token-scopes"] {
        for value in headers.get_all(header_name) {
            let text = value.to_str().map_err(|_| write_token_error())?;
            for raw_scope in text.split(',') {
                let scope = raw_scope.trim();
                if scope.is_empty() {
                    continue;
                }
                if !is_read_only_scope(scope) {
                    return Err(write_token_error());
                }
            }
        }
    }
    Ok(())
}

fn is_read_only_scope(scope: &str) -> bool {
    let lower = scope.to_ascii_lowercase();
    lower.starts_with("read:") || lower.ends_with(":read")
}

fn write_token_error() -> CiError {
    CiError::new(
        WRITE_TOKEN_REFUSED,
        "read-only token required; write-scoped token refused",
    )
}

fn classify_audit_conclusion(conclusion: Option<&str>) -> &'static str {
    match conclusion {
        None => "pending",
        Some("success") => "success",
        Some("failure") => "failure",
        Some("cancelled") => "cancelled",
        Some("timed_out") => "timed_out",
        Some("skipped") => "skipped",
        Some("neutral") => "neutral",
        Some("action_required") => "action_required",
        Some("stale") => "stale",
        Some("startup_failure") => "startup_failure",
        Some(_) => "other",
    }
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => break,
            }
        } else if ch == '\u{009b}' {
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn scrub_token(text: &str, token: &str) -> String {
    if token.is_empty() {
        return text.to_owned();
    }
    text.replace(token, "[REDACTED]")
}

fn sanitize_unbounded(raw: &str, token: &str) -> String {
    let stripped = strip_ansi(raw).replace('\t', " ");
    let scrubbed = scrub_token(&stripped, token);
    clean_line(&scrubbed, usize::MAX)
}

fn sanitize_and_cap(raw: &str, token: &str, max_bytes: usize) -> (String, bool) {
    let cleaned = sanitize_unbounded(raw, token);
    truncate_utf8_bytes(&cleaned, max_bytes)
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_owned(), false);
    }
    let cut = text.floor_char_boundary(max_bytes);
    (text[..cut].to_owned(), true)
}

fn is_failure_line(line: &str) -> bool {
    const MARKERS: &[&str] = &[
        "FAILED",
        "error:",
        "ERROR:",
        "error[",
        "panicked at",
        "AssertionError",
        "FAIL ",
        "--- FAIL:",
        "test result: FAILED",
    ];
    MARKERS.iter().any(|marker| line.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_classifier_allows_only_read_scopes() {
        for allowed in [
            "actions:read",
            "checks:read",
            "metadata:read",
            "contents:read",
            "read:org",
        ] {
            assert!(is_read_only_scope(allowed), "{allowed}");
        }
        for refused in [
            "repo",
            "repo:status",
            "public_repo",
            "write:packages",
            "admin:org",
            "delete_repo",
            "workflow",
            "actions:write",
        ] {
            assert!(!is_read_only_scope(refused), "{refused}");
        }
    }

    #[test]
    fn ansi_and_controls_are_stripped_and_bytes_capped() {
        let raw = "\x1b[31mFAILED\x1b[0m \x1b]0;title\x07\u{202e}test_é_long";
        let (cleaned, cut) = sanitize_and_cap(raw, "SECRET", 16);
        assert!(cut);
        assert!(cleaned.len() <= 16);
        assert!(!cleaned.contains('\x1b'));
        assert!(!cleaned.contains("[31m"));
        assert!(!cleaned.contains("title"));
        assert!(!cleaned.contains('\u{202e}'));
        assert!(cleaned.starts_with("FAILED "));
    }

    #[tokio::test]
    async fn direct_ai_actor_is_refused_with_human_required() {
        let dir = tempfile::tempdir().unwrap();
        let ai = ActorView {
            class: "ai".into(),
            label: "ai:demo".into(),
        };
        let outcome = run(dir.path(), &ai, false, &["example", "--branch", "main"]).await;
        let err = outcome.result.unwrap_err();
        assert_eq!(err.code, HUMAN_REQUIRED);
        assert!(outcome.audit.contains("refused=human_required"));
    }

    #[test]
    fn branch_and_repository_validation_rejects_unsafe_inputs() {
        assert!(validate_branch("main").is_ok());
        assert!(validate_branch("release/v0.5.0-rc.1").is_ok());
        for bad in [
            "", "../main", "a..b", "/main", "main/", "-flag", "a b", "a\nb",
        ] {
            assert!(validate_branch(bad).is_err(), "{bad:?}");
        }
        assert!(validate_repository("acme/widget").is_ok());
        for bad in [
            "acme",
            "acme/a/b",
            "../widget",
            "acme/..",
            "acme/.",
            "a b/c",
        ] {
            assert!(validate_repository(bad).is_err(), "{bad:?}");
        }
    }
}
