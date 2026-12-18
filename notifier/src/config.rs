//! `config.toml` in the adapter's state directory.
//!
//! A file that does not parse or does not validate is an error that is shown to the person, never
//! a reason to start from the defaults: the file is not replaced, and while it is broken nothing is
//! sent. Saving keeps the previous version as `config.toml.bak` and writes through
//! `oxidepm_core::fsutil::write_atomic` (a 0600 temporary file and a rename).

use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::event::{valid_event, Severity, VALID_EVENTS};

/// The environment variable the manifest passes to the adapter.
pub const TOKEN_ENV: &str = "OXIDEPM_TELEGRAM_TOKEN";

pub const CHANNELS: &[&str] = &["telegram", "discord", "slack", "webhook"];

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telegram: Option<Telegram>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discord: Option<Hook>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack: Option<Hook>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook: Option<Webhook>,
    /// Event types to send (empty: all).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<String>,
    /// The lowest severity to send: info, warning or critical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_severity: Option<String>,
    /// How long one request to a channel may take, 1 to 60 seconds (default 10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spool: Option<Spool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Spool {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    pub sentinel_apps: Vec<String>,
}

impl Spool {
    pub fn active_dir(&self) -> Option<&Path> {
        self.dir.as_deref().filter(|_| self.enabled).map(Path::new)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Telegram {
    /// Prefer `bot_token_env`: the token then is not in a file.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bot_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_token_env: Option<String>,
    pub chat_id: String,
    /// The Bot API server, for a self-hosted one (default `https://api.telegram.org`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_base: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hook {
    pub webhook_url: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Webhook {
    pub url: String,
    /// Signs every request: HMAC-SHA256 over `timestamp.body`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

impl Telegram {
    /// The token: the environment variable when it is set and not empty, else `bot_token`.
    pub fn resolve_token(&self) -> Option<String> {
        if let Some(name) = &self.bot_token_env {
            if let Ok(value) = std::env::var(name) {
                if !value.is_empty() {
                    return Some(value);
                }
            }
        }
        (!self.bot_token.is_empty()).then(|| self.bot_token.clone())
    }
}

impl Config {
    pub fn min_severity(&self) -> Option<Severity> {
        self.min_severity.as_deref().and_then(|s| s.parse().ok())
    }

    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(
            self.timeout_secs
                .unwrap_or(crate::channels::DEFAULT_TIMEOUT_SECS),
        )
    }

    /// Everything wrong with the values, in one message; `Ok` if nothing is. Checked when the file
    /// is loaded and before it is saved.
    pub fn validate(&self) -> Result<(), String> {
        let mut problems = Vec::new();
        if let Some(spool) = &self.spool {
            match &spool.dir {
                None if spool.enabled => {
                    problems.push("spool: dir is required when enabled".into())
                }
                Some(dir)
                    if !Path::new(dir).is_absolute()
                        || dir.chars().any(char::is_control)
                        || Path::new(dir)
                            .components()
                            .any(|c| c == Component::ParentDir) =>
                {
                    problems.push(
                        "spool: dir must be absolute without '..' or control characters".into(),
                    );
                }
                _ => {}
            }
        }
        for event in &self.events {
            if !valid_event(event) {
                problems.push(format!(
                    "events: '{}' is not an event type (valid: {})",
                    event.escape_debug(),
                    VALID_EVENTS.join(", ")
                ));
            }
        }
        if let Some(level) = &self.min_severity {
            if level.parse::<Severity>().is_err() {
                problems.push(format!(
                    "min_severity: '{}' is not a severity (info, warning or critical)",
                    level.escape_debug()
                ));
            }
        }
        if let Some(secs) = self.timeout_secs {
            if !(1..=60).contains(&secs) {
                problems.push("timeout_secs: must be between 1 and 60".to_string());
            }
        }
        if let Some(t) = &self.telegram {
            if t.chat_id.trim().is_empty() {
                problems.push("telegram: chat_id is empty".to_string());
            }
            if !t.bot_token.is_empty() && !valid_telegram_token(&t.bot_token) {
                problems.push("telegram: bot_token contains invalid characters".to_string());
            }
            if let Some(name) = &t.bot_token_env {
                if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    problems.push(
                        "telegram: bot_token_env is not an environment variable name".to_string(),
                    );
                }
            }
            if let Some(base) = &t.api_base {
                if let Err(why) = check_telegram_base(base) {
                    problems.push(format!("telegram: api_base {why}"));
                }
            }
        }
        for (channel, hook) in [("discord", &self.discord), ("slack", &self.slack)] {
            if let Some(h) = hook {
                if let Err(why) = check_url(&h.webhook_url) {
                    problems.push(format!("{channel}: webhook_url {why}"));
                }
            }
        }
        if let Some(w) = &self.webhook {
            if let Err(why) = check_url(&w.url) {
                problems.push(format!("webhook: url {why}"));
            }
            if w.secret.as_deref() == Some("") {
                problems.push(
                    "webhook: secret is empty (leave it out for an unsigned webhook)".to_string(),
                );
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        }
    }
}

pub fn valid_telegram_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 256
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-'))
}

fn is_loopback_host(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Domain(name) => name.eq_ignore_ascii_case("localhost"),
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
    }
}

fn is_disallowed_ip(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Domain(_) => false,
        url::Host::Ipv4(ip) => {
            !ip.is_loopback()
                && (ip.is_private()
                    || ip.is_link_local()
                    || ip.is_unspecified()
                    || ip.is_broadcast()
                    || ip.is_multicast()
                    || (ip.octets()[0] == 100 && (ip.octets()[1] & 0b1100_0000) == 64))
        }
        url::Host::Ipv6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return is_disallowed_ip(&url::Host::Ipv4(v4));
            }
            let first = ip.segments()[0];
            let unique_local = (first & 0xfe00) == 0xfc00;
            let link_local = (first & 0xffc0) == 0xfe80;
            !ip.is_loopback()
                && (ip.is_unspecified() || ip.is_multicast() || unique_local || link_local)
        }
    }
}

/// A URL is never put in a message: only what is wrong with it.
fn parse_checked_url(text: &str) -> Result<url::Url, &'static str> {
    let u = url::Url::parse(text).map_err(|_| "is not a URL")?;
    let Some(host) = u.host() else {
        return Err("must be an http or https URL with a host");
    };
    if !matches!(u.scheme(), "http" | "https") {
        return Err("must be an http or https URL with a host");
    }
    if u.scheme() == "http" && !is_loopback_host(&host) {
        return Err("must use https for non-loopback hosts");
    }
    if is_disallowed_ip(&host) {
        return Err("must not target a private, link-local, or metadata IP address");
    }
    Ok(u)
}

fn check_url(text: &str) -> Result<(), &'static str> {
    parse_checked_url(text).map(|_| ())
}

fn check_telegram_base(text: &str) -> Result<(), &'static str> {
    let u = parse_checked_url(text)?;
    if !u.username().is_empty() || u.password().is_some() {
        return Err("must not contain credentials");
    }
    if u.query().is_some() || u.fragment().is_some() {
        return Err("must not contain a query or fragment");
    }
    Ok(())
}

/// Parse a file's text. The error names the line and the problem and never quotes the file (it
/// holds tokens).
pub fn parse(text: &str) -> Result<Config, String> {
    let config: Config = toml::from_str(text).map_err(|e| {
        let (line, col) = e.span().map(|s| line_col(text, s.start)).unwrap_or((0, 0));
        if line > 0 {
            format!("line {line}, column {col}: {}", e.message())
        } else {
            e.message().to_string()
        }
    })?;
    config.validate()?;
    Ok(config)
}

fn line_col(text: &str, offset: usize) -> (usize, usize) {
    let before = &text[..offset.min(text.len())];
    let line = before.matches('\n').count() + 1;
    let col = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
    (line, col)
}

/// What the file looked like when it was read, to notice an edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
}

pub fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some(Stamp {
        modified: meta.modified().ok(),
        len: meta.len(),
    })
}

/// Read `path`. A missing file is an empty configuration; any other failure is an error.
pub fn load(path: &Path) -> Result<Config, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse(&text).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(format!("{}: cannot be read ({})", path.display(), e.kind())),
    }
}

pub fn backup_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".bak");
    path.with_file_name(name)
}

/// Save `config`: validated, the previous file kept as `.bak`, written atomically with mode 0600.
pub fn save(path: &Path, config: &Config) -> Result<(), String> {
    config.validate()?;
    let text =
        toml::to_string(config).map_err(|e| format!("cannot write the configuration: {}", e))?;
    if let Ok(previous) = std::fs::read(path) {
        oxidepm_core::fsutil::write_atomic(&backup_path(path), &previous, true)
            .map_err(|e| format!("cannot keep the backup ({})", e.kind()))?;
    }
    oxidepm_core::fsutil::write_atomic(path, text.as_bytes(), true)
        .map_err(|e| format!("{}: cannot be written ({})", path.display(), e.kind()))
}

/// Show only the edges of a long secret; a short one is hidden completely. Works on characters,
/// so non-ASCII input cannot panic.
pub fn mask(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() < 16 {
        return "*".repeat(8);
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}...{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_never_reveals_short_secrets_and_is_char_safe() {
        assert_eq!(mask(""), "********");
        assert_eq!(mask("abcde"), "********");
        assert_eq!(mask("ééééé"), "********");
        assert_eq!(mask("123456789:ABCdefGHIjklMNO"), "1234...lMNO");
        assert_eq!(mask("ééééééééééééééééé"), "éééé...éééé");
    }

    #[test]
    fn a_parse_error_names_the_line_and_never_quotes_the_file() {
        let text = "events = []\n[telegram]\nbot_token = \"123456:SECRET\nchat_id = \"1\"\n";
        let err = parse(text).unwrap_err();
        assert!(err.starts_with("line 3"), "{err}");
        assert!(!err.contains("SECRET"), "{err}");
    }

    #[test]
    fn values_are_validated_at_load() {
        let err =
            parse("events = [\"crash\", \"explode\"]\nmin_severity = \"loud\"\n").unwrap_err();
        assert!(
            err.contains("'explode' is not an event type")
                && err.contains("'loud' is not a severity"),
            "{err}"
        );
        assert!(
            err.contains("crash, ") || err.contains("valid: start"),
            "the valid list is shown: {err}"
        );
        let err = parse("[webhook]\nurl = \"ftp://x/y\"\n").unwrap_err();
        assert_eq!(err, "webhook: url must be an http or https URL with a host");
        let err = parse("[discord]\nwebhook_url = \"not a url SECRET\"\n").unwrap_err();
        assert!(!err.contains("SECRET"), "a URL is not repeated: {err}");
        assert!(parse("surprise = 1\n")
            .unwrap_err()
            .contains("unknown field"));
        assert_eq!(parse("").unwrap(), Config::default());
    }

    #[test]
    fn save_keeps_a_backup_and_writes_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("config.toml");
        let mut config = Config {
            events: vec!["crash".into()],
            ..Config::default()
        };
        save(&path, &config).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            !backup_path(&path).exists(),
            "nothing to keep the first time"
        );
        let first = std::fs::read(&path).unwrap();
        config.events = vec!["stop".into()];
        save(&path, &config).unwrap();
        assert_eq!(std::fs::read(backup_path(&path)).unwrap(), first);
        assert_eq!(load(&path).unwrap(), config);
        assert_eq!(
            std::fs::metadata(backup_path(&path))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        // an invalid configuration is never written
        config.events = vec!["nope".into()];
        assert!(save(&path, &config).is_err());
        assert_eq!(load(&path).unwrap().events, vec!["stop".to_string()]);
    }

    #[test]
    fn token_comes_from_the_environment_first() {
        let t = Telegram {
            bot_token: "from-file".into(),
            bot_token_env: Some("OXIDEPM_NOTIFIER_TEST_TOKEN_A".into()),
            chat_id: "1".into(),
            api_base: None,
        };
        assert_eq!(t.resolve_token().as_deref(), Some("from-file"));
        std::env::set_var("OXIDEPM_NOTIFIER_TEST_TOKEN_A", "from-env");
        assert_eq!(t.resolve_token().as_deref(), Some("from-env"));
        let none = Telegram {
            bot_token: String::new(),
            bot_token_env: Some("OXIDEPM_NOTIFIER_TEST_TOKEN_UNSET".into()),
            chat_id: "1".into(),
            api_base: None,
        };
        assert_eq!(none.resolve_token(), None);
    }

    #[test]
    fn url_and_token_validation_enforces_https_ssrf_and_token_safety() {
        for bad in [
            "[webhook]\nurl = \"http://example.com/hook\"\n",
            "[discord]\nwebhook_url = \"http://discord.com/api/webhooks/1/2\"\n",
            "[slack]\nwebhook_url = \"http://hooks.slack.com/services/1/2/3\"\n",
            "[telegram]\nchat_id = \"1\"\napi_base = \"http://api.telegram.org\"\n",
            "[webhook]\nurl = \"https://169.254.169.254/latest/meta-data\"\n",
            "[webhook]\nurl = \"https://10.0.0.5/hook\"\n",
            "[webhook]\nurl = \"https://172.16.0.1/hook\"\n",
            "[webhook]\nurl = \"https://192.168.1.2/hook\"\n",
            "[webhook]\nurl = \"https://0.0.0.0/hook\"\n",
            "[webhook]\nurl = \"https://[fe80::1]/hook\"\n",
            "[webhook]\nurl = \"https://[fc00::1]/hook\"\n",
            "[webhook]\nurl = \"https://[::ffff:169.254.169.254]/hook\"\n",
            "[telegram]\nchat_id = \"1\"\napi_base = \"https://user:pass@api.telegram.org\"\n",
            "[telegram]\nchat_id = \"1\"\napi_base = \"https://api.telegram.org?a=1\"\n",
            "[telegram]\nchat_id = \"1\"\napi_base = \"https://api.telegram.org#frag\"\n",
            "[telegram]\nchat_id = \"1\"\nbot_token = \"123:abc/../../evil\"\n",
            "[telegram]\nchat_id = \"1\"\nbot_token = \"123:abc?x=1\"\n",
        ] {
            assert!(parse(bad).is_err(), "accepted unsafe config: {bad}");
        }
        for ok in [
            "[webhook]\nurl = \"http://127.0.0.1:9000/hook\"\n",
            "[webhook]\nurl = \"http://localhost:9000/hook\"\n",
            "[webhook]\nurl = \"http://[::1]:9000/hook\"\n",
            "[webhook]\nurl = \"https://example.com/hook\"\n",
            "[telegram]\nchat_id = \"1\"\nbot_token = \"123456:ABCdef_01-23\"\napi_base = \"https://api.telegram.org\"\n",
            "[telegram]\nchat_id = \"1\"\napi_base = \"http://127.0.0.1:9000\"\n",
        ] {
            assert!(parse(ok).is_ok(), "rejected valid config {ok}: {:?}", parse(ok));
        }
    }
}
