//! Deterministic adapter security & health audit and preflight checks.

use std::collections::BTreeSet;

use oxidepm_adapter_kit::scrub::clean_line;
use oxidepm_adapter_proto::manifest::Manifest;
use oxidepm_adapter_proto::permissions::{Enforce, HostLevel, NetworkMode, Permissions, SpawnMode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Severity of one adapter audit finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FindingSeverity {
    Info,
    Warn,
    Fail,
}

/// One typed finding emitted by `oxidepm_adapter_check` and `oxidepm_doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub severity: FindingSeverity,
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}

/// Parsed view of `AdapterInfo` returned by the daemon.
#[derive(Debug, Clone, Deserialize)]
pub struct AdapterRecord {
    pub name: String,
    pub kind: String,
    pub version: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub trust: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub exe_sha256: String,
    #[serde(default)]
    pub manifest_json: String,
    #[serde(default)]
    pub grant_json: Option<String>,
    #[serde(default)]
    pub enforced_json: Option<String>,
    #[serde(default)]
    pub prev_version: Option<String>,
    #[serde(default)]
    pub yanked: Option<String>,
    #[serde(default)]
    pub crashes: u32,
    #[serde(default)]
    pub strikes: u64,
    #[serde(default)]
    pub installed_at: String,
}

/// Minimal parsed shape of `enforced_json` written by `oxidepmd`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct EnforcedSummary {
    #[serde(default)]
    pub allow_unenforced: bool,
    #[serde(default)]
    pub enforced: Vec<Enforce>,
    #[serde(default)]
    pub unix_reachable: Vec<String>,
}

/// Result of auditing one installed adapter.
#[derive(Debug, Clone, Serialize)]
pub struct AdapterAudit {
    pub name: String,
    pub version: String,
    pub enabled: bool,
    pub state: String,
    pub status: String,
    pub ai_driven: bool,
    pub trust: String,
    pub source: String,
    pub dependent_apps: Vec<String>,
    pub findings: Vec<Finding>,
    pub recommendations: Vec<String>,
}

/// Minimal app projection `(name, runtime_mode)` used to map runtime dependencies.
#[derive(Debug, Clone)]
pub struct AppRuntimeRef {
    pub name: String,
    pub mode: String,
}

fn enforce_label(e: Enforce) -> &'static str {
    match e {
        Enforce::Network => "network",
        Enforce::FsWrite => "fs_write",
        Enforce::FsRead => "fs_read",
        Enforce::Spawn => "spawn",
    }
}

/// Find apps whose runtime `mode` is provided by `manifest`.
pub fn dependent_apps_for_manifest(manifest: &Manifest, apps: &[AppRuntimeRef]) -> Vec<String> {
    if manifest.provides.runtimes.is_empty() {
        return Vec::new();
    }
    let mut deps: Vec<String> = apps
        .iter()
        .filter(|app| manifest.provides.runtimes.iter().any(|rt| rt == &app.mode))
        .map(|app| app.name.clone())
        .collect();
    deps.sort();
    deps.dedup();
    deps
}

/// Parse `manifest_json` into a typed `Manifest` if valid.
pub fn parse_manifest(raw: &str) -> Option<Manifest> {
    Manifest::parse(raw.as_bytes()).ok()
}

/// Parse `grant_json` into `Permissions` if valid.
pub fn parse_grant(raw: Option<&str>) -> Option<Permissions> {
    raw.and_then(|s| serde_json::from_str::<Permissions>(s).ok())
}

/// Parse `enforced_json` into `EnforcedSummary` if valid.
pub fn parse_enforced(raw: Option<&str>) -> Option<EnforcedSummary> {
    raw.and_then(|s| serde_json::from_str::<EnforcedSummary>(s).ok())
}

/// Build a structured manifest summary for `oxidepm_adapter_list`.
pub fn summarize_manifest(raw: &str) -> Value {
    match parse_manifest(raw) {
        Some(m) => {
            let verbs: Vec<Value> = m
                .provides
                .verbs
                .iter()
                .map(|v| {
                    json!({
                        "name": v.name,
                        "tier": v.tier,
                        "mode": v.mode,
                        "writes": v.writes,
                    })
                })
                .collect();
            json!({
                "kind": m.kind,
                "ai_driven": m.ai_driven,
                "verbs": verbs,
                "runtimes": m.provides.runtimes,
                "permissions": {
                    "host": {
                        "level": m.permissions.host.level,
                        "scope": m.permissions.host.scope,
                        "admission": m.permissions.host.admission,
                    },
                    "network": m.permissions.network.mode,
                    "fs_read": m.permissions.fs.read,
                    "fs_write": m.permissions.fs.write,
                    "spawn": m.permissions.spawn.mode,
                    "events": m.permissions.events,
                    "requires_enforcement": m.permissions.requires_enforcement,
                    "pure_class": m.permissions.is_pure_class(),
                },
            })
        }
        None => Value::Null,
    }
}

/// Run the deterministic security and health audit on one installed adapter.
pub fn audit_adapter(record: &AdapterRecord, apps: &[AppRuntimeRef]) -> AdapterAudit {
    let mut findings: Vec<Finding> = Vec::new();
    let mut recs: BTreeSet<String> = BTreeSet::new();
    let name = &record.name;

    let mut push =
        |severity: FindingSeverity, code: &str, message: String, suggestion: Option<String>| {
            findings.push(Finding {
                severity,
                code: code.to_string(),
                message,
                suggestion,
            });
        };

    // 1. State health
    match record.state.as_str() {
        "failed" => {
            let suggestion = if record.prev_version.is_some() {
                format!("oxidepm adapter rollback {name}")
            } else {
                format!("oxidepm adapter info {name}")
            };
            push(
                FindingSeverity::Fail,
                "adapter_state_failed",
                format!("adapter '{name}' is in failed state"),
                Some(suggestion),
            );
            recs.insert(format!("oxidepm adapter info {name}"));
        }
        "needs_reinstall" => {
            push(
                FindingSeverity::Fail,
                "adapter_needs_reinstall",
                format!("adapter '{name}' requires reinstallation"),
                Some(format!("oxidepm adapter info {name}")),
            );
        }
        "degraded" => {
            push(
                FindingSeverity::Warn,
                "adapter_state_degraded",
                format!("adapter '{name}' is degraded"),
                Some(format!("oxidepm adapter info {name}")),
            );
        }
        "backoff" => {
            push(
                FindingSeverity::Warn,
                "adapter_state_backoff",
                format!("adapter '{name}' is in restart backoff"),
                Some(format!("oxidepm adapter info {name}")),
            );
        }
        _ => {}
    }

    if let Some(note) = record
        .note
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        push(
            FindingSeverity::Warn,
            "adapter_note_present",
            format!("adapter note: {}", clean_line(note, 200)),
            Some(format!("oxidepm adapter info {name}")),
        );
    }

    // 2. Supply-chain and trust
    if let Some(reason) = record.yanked.as_deref().filter(|r| !r.is_empty()) {
        let suggestion = if record.prev_version.is_some() {
            format!("oxidepm adapter rollback {name}")
        } else {
            format!("oxidepm adapter update {name}")
        };
        push(
            FindingSeverity::Fail,
            "adapter_yanked",
            format!(
                "installed version {} is yanked: {}",
                record.version,
                clean_line(reason, 200)
            ),
            Some(suggestion),
        );
        recs.insert(format!("oxidepm adapter disable {name}"));
    }

    if record.trust == "pinned" {
        push(
            FindingSeverity::Info,
            "adapter_trust_pinned",
            format!(
                "adapter '{name}' is pinned by archive hash rather than signed by a catalog key"
            ),
            None,
        );
    } else if !record.trust.starts_with("signed:") {
        push(
            FindingSeverity::Warn,
            "adapter_trust_unknown",
            format!(
                "adapter '{name}' has unrecognized trust value '{}'",
                clean_line(&record.trust, 64)
            ),
            Some(format!("oxidepm adapter info {name}")),
        );
    }

    if let Some(prev) = record.prev_version.as_deref().filter(|p| !p.is_empty()) {
        push(
            FindingSeverity::Info,
            "adapter_rollback_available",
            format!(
                "previous version {} is available for rollback",
                clean_line(prev, 64)
            ),
            Some(format!("oxidepm adapter rollback {name}")),
        );
    }

    // 3. Reliability
    if record.crashes > 0 {
        push(
            FindingSeverity::Warn,
            "adapter_crashes",
            format!("adapter '{name}' recorded {} crash(es)", record.crashes),
            Some(format!("oxidepm adapter info {name}")),
        );
    }
    if record.strikes > 0 {
        push(
            FindingSeverity::Warn,
            "adapter_protocol_strikes",
            format!(
                "adapter '{name}' recorded {} protocol strike(s)",
                record.strikes
            ),
            Some(format!("oxidepm adapter info {name}")),
        );
    }

    // 4. Manifest, grant, and sandbox audit
    let manifest = parse_manifest(&record.manifest_json);
    let grant = parse_grant(record.grant_json.as_deref());
    let enforced = parse_enforced(record.enforced_json.as_deref());

    let ai_driven = manifest.as_ref().is_some_and(|m| m.ai_driven);
    let dependent_apps = manifest
        .as_ref()
        .map(|m| dependent_apps_for_manifest(m, apps))
        .unwrap_or_default();

    if manifest.is_none() {
        push(
            FindingSeverity::Fail,
            "manifest_unparsable",
            format!("adapter '{name}' manifest_json could not be parsed"),
            Some(format!("oxidepm adapter info {name}")),
        );
    }

    let effective_perms = grant
        .as_ref()
        .or_else(|| manifest.as_ref().map(|m| &m.permissions));

    if let Some(perms) = effective_perms {
        // Check sandbox enforcement when enabled
        if record.enabled {
            let required = manifest
                .as_ref()
                .map(|m| m.permissions.requires_enforcement.as_slice())
                .unwrap_or(&perms.requires_enforcement);

            if let Some(ref enf) = enforced {
                if enf.allow_unenforced {
                    push(
                        FindingSeverity::Warn,
                        "sandbox_allow_unenforced",
                        format!("adapter '{name}' was enabled with --allow-unenforced"),
                        Some(format!("oxidepm adapter disable {name}")),
                    );
                }
                for req in required {
                    if !enf.enforced.contains(req) {
                        push(
                            FindingSeverity::Fail,
                            "sandbox_enforcement_missing",
                            format!(
                                "required sandbox restriction '{}' is not enforced for '{name}'",
                                enforce_label(*req)
                            ),
                            Some(format!("oxidepm adapter disable {name}")),
                        );
                    }
                }
                if !enf.unix_reachable.is_empty() {
                    push(
                        FindingSeverity::Info,
                        "sandbox_unix_reachable",
                        format!(
                            "AF_UNIX services reachable during self-test: {}",
                            enf.unix_reachable.join(", ")
                        ),
                        None,
                    );
                }
            } else if !required.is_empty() {
                push(
                    FindingSeverity::Fail,
                    "sandbox_enforcement_unrecorded",
                    format!(
                        "adapter '{name}' requires OS enforcement but has no recorded enforcement report"
                    ),
                    Some(format!("oxidepm adapter disable {name}")),
                );
            }
        }

        // High-privilege grants
        if perms.host.level == HostLevel::Admin {
            push(
                FindingSeverity::Warn,
                "privilege_host_admin",
                format!("adapter '{name}' holds admin host access"),
                Some(format!("oxidepm adapter info {name}")),
            );
        }
        if perms.host.admission {
            push(
                FindingSeverity::Warn,
                "privilege_host_admission",
                format!("adapter '{name}' holds host admission control (set/clear holds)"),
                Some(format!("oxidepm adapter info {name}")),
            );
        }
        if perms.network.mode == NetworkMode::Outbound {
            push(
                FindingSeverity::Warn,
                "privilege_network_outbound",
                format!("adapter '{name}' allows outbound network access"),
                Some(format!("oxidepm adapter info {name}")),
            );
        }
        if perms.spawn.mode == SpawnMode::Any {
            push(
                FindingSeverity::Warn,
                "privilege_spawn_any",
                format!("adapter '{name}' may spawn arbitrary programs (spawn.mode = any)"),
                Some(format!("oxidepm adapter info {name}")),
            );
        }
        let extra_writes: Vec<&str> = perms
            .fs
            .write
            .iter()
            .map(String::as_str)
            .filter(|p| *p != "$STATE")
            .collect();
        if !extra_writes.is_empty() {
            push(
                FindingSeverity::Warn,
                "privilege_fs_write_outside_state",
                format!(
                    "adapter '{name}' can write outside $STATE: {}",
                    extra_writes.join(", ")
                ),
                Some(format!("oxidepm adapter info {name}")),
            );
        }
        if perms.requests_live_logs() {
            push(
                FindingSeverity::Warn,
                "privilege_live_log_events",
                format!("adapter '{name}' subscribes to live app log events"),
                Some(format!("oxidepm adapter info {name}")),
            );
        }

        // ai_driven paired with write host access
        if ai_driven && (perms.host.level != HostLevel::Read || perms.host.admission) {
            push(
                FindingSeverity::Fail,
                "ai_driven_write_host",
                format!(
                    "ai_driven adapter '{name}' has write host access (level={:?}, admission={})",
                    perms.host.level, perms.host.admission
                ),
                Some(format!("oxidepm adapter disable {name}")),
            );
        }
    }

    // 5. Runtime dependency impact
    if !dependent_apps.is_empty()
        && (!record.enabled || matches!(record.state.as_str(), "failed" | "needs_reinstall"))
    {
        push(
            FindingSeverity::Warn,
            "runtime_adapter_unavailable",
            format!(
                "registered app(s) depend on runtimes from '{name}' while it is {}: {}",
                record.state,
                dependent_apps.join(", ")
            ),
            Some(format!("oxidepm adapter info {name}")),
        );
    }

    for finding in &findings {
        if let Some(ref s) = finding.suggestion {
            recs.insert(s.clone());
        }
    }

    let status = if findings.iter().any(|f| f.severity == FindingSeverity::Fail) {
        "fail"
    } else if findings.iter().any(|f| f.severity == FindingSeverity::Warn) {
        "warn"
    } else {
        "ok"
    };

    AdapterAudit {
        name: record.name.clone(),
        version: record.version.clone(),
        enabled: record.enabled,
        state: record.state.clone(),
        status: status.to_string(),
        ai_driven,
        trust: record.trust.clone(),
        source: record.source.clone(),
        dependent_apps,
        findings,
        recommendations: recs.into_iter().collect(),
    }
}

/// Whether `name` is a known security/guardrail adapter whose removal deserves a warning.
pub fn is_security_adapter(name: &str) -> bool {
    matches!(name, "sentinel" | "guard")
}

/// Validate an adapter name (`^[a-z][a-z0-9-]{0,31}$`).
pub fn is_valid_adapter_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=32).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// Validate a source string (catalog name, `"bundled"`, local archive path, or `https://` URL)
/// so it never starts with `-` or contains control characters or shell metacharacters.
pub fn is_safe_source_token(source: &str) -> bool {
    !source.is_empty()
        && source.len() <= 256
        && !source.starts_with('-')
        && !source.chars().any(|c| {
            c.is_control()
                || c.is_whitespace()
                || matches!(
                    c,
                    ';' | '&'
                        | '|'
                        | '$'
                        | '`'
                        | '<'
                        | '>'
                        | '\''
                        | '"'
                        | '\\'
                        | '('
                        | ')'
                        | '*'
                        | '?'
                        | '['
                        | ']'
                        | '~'
                        | '#'
                        | '{'
                        | '}'
                        | '!'
                )
        })
}
