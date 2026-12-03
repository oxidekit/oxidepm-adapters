//! Shared assertions for adapter manifest tests.

use std::fs;
use std::net::IpAddr;
use std::path::Path;

use oxidepm_adapter_proto::manifest::{Manifest, VerbTier};
use oxidepm_adapter_proto::permissions::{Enforce, HostLevel, NetworkMode};

/// Permission exceptions and sandbox enforcement requirements for an adapter's test.
pub struct Allowances<'a> {
    /// Highest host access this adapter is expected to declare.
    pub host_level: HostLevel,
    /// Additional exact write paths.
    pub fs_write: &'a [&'a str],
    /// Exact environment variable names that may be passed through.
    pub env_pass: &'a [&'a str],
    /// Restrictions that must be enforced for this adapter to run.
    pub required_enforcement: &'a [Enforce],
}

impl Default for Allowances<'_> {
    fn default() -> Self {
        Self {
            host_level: HostLevel::Read,
            fs_write: &[],
            env_pass: &[],
            required_enforcement: &[
                Enforce::FsRead,
                Enforce::FsWrite,
                Enforce::Network,
                Enforce::Spawn,
            ],
        }
    }
}

/// Parse a manifest and assert the common grant requirements for a human-only adapter.
pub fn assert_guarded_manifest(path: impl AsRef<Path>, allowances: Allowances<'_>) {
    let path = path.as_ref();
    let bytes =
        fs::read(path).unwrap_or_else(|error| panic!("could not read {}: {error}", path.display()));
    let manifest = Manifest::parse(&bytes)
        .unwrap_or_else(|error| panic!("could not parse {}: {error}", path.display()));
    let name = &manifest.name;
    let permissions = &manifest.permissions;
    assert!(!manifest.ai_driven, "{name}: ai_driven must be false");
    for verb in &manifest.provides.verbs {
        assert_ne!(verb.tier, VerbTier::Safe, "{name}: safe verb {}", verb.name);
    }
    assert!(
        permissions.host.level <= allowances.host_level,
        "{name}: host.level exceeds the allowed level"
    );
    assert!(
        !permissions.host.admission,
        "{name}: host.admission must be false"
    );
    let network = &permissions.network;
    match network.mode {
        NetworkMode::None => assert!(
            network.hosts.is_empty() && network.listen.is_empty(),
            "{name}: network mode none must have empty host and listen lists"
        ),
        NetworkMode::Outbound => assert!(
            !network.hosts.is_empty() && network.hosts.iter().all(|host| explicit_host(host)),
            "{name}: outbound network requires explicit host names or addresses"
        ),
    }
    for path in &permissions.fs.write {
        assert!(
            path == "$STATE" || (path != "any" && allowances.fs_write.contains(&path.as_str())),
            "{name}: unexpected fs.write path {path:?}"
        );
    }
    for restriction in allowances.required_enforcement {
        assert!(
            permissions.requires_enforcement.contains(restriction),
            "{name}: requires_enforcement must include {restriction:?}"
        );
    }
    for variable in &permissions.env_pass {
        assert!(
            allowances.env_pass.contains(&variable.as_str()),
            "{name}: unexpected env_pass name {variable:?}"
        );
    }
}

fn explicit_host(host: &str) -> bool {
    if host.parse::<IpAddr>().is_ok() {
        return true;
    }
    let name = host.strip_suffix('.').unwrap_or(host);
    name.len() <= 253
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

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;

    const FIXTURE: &str = include_str!("../tests/support/manifest.json");

    #[test]
    fn manifest_check_accepts_explicit_allowances() {
        let mut manifest: Value = serde_json::from_str(FIXTURE).unwrap();
        manifest["permissions"]["host"]["level"] = json!("lifecycle");
        manifest["permissions"]["network"] =
            json!({"mode": "outbound", "hosts": ["repo.example", "::1"]});
        manifest["permissions"]["fs"]["write"] = json!(["$STATE", "$CWD"]);
        manifest["permissions"]["env_pass"] = json!(["REPO_SOCKET"]);
        manifest["permissions"]["requires_enforcement"] =
            json!(["fs_read", "fs_write", "network", "spawn"]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest.json");
        fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        assert_guarded_manifest(
            path,
            Allowances {
                host_level: HostLevel::Lifecycle,
                fs_write: &["$CWD"],
                env_pass: &["REPO_SOCKET"],
                ..Allowances::default()
            },
        );
    }

    #[test]
    #[should_panic(expected = "outbound network requires explicit")]
    fn manifest_check_rejects_an_unrestricted_host_list() {
        let mut manifest: Value = serde_json::from_str(FIXTURE).unwrap();
        manifest["permissions"]["network"] = json!({"mode": "outbound", "hosts": ["any"]});
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest.json");
        fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        assert_guarded_manifest(path, Allowances::default());
    }

    #[test]
    #[should_panic(expected = "safe verb")]
    fn manifest_check_rejects_a_safe_verb_on_a_spawning_adapter() {
        let mut manifest: Value = serde_json::from_str(FIXTURE).unwrap();
        manifest["provides"]["verbs"][0]["tier"] = json!("safe");
        manifest["provides"]["verbs"][0]["writes"] = json!(false);
        manifest["permissions"]["spawn"] = json!({"mode": "named", "names": ["reader"]});
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest.json");
        fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        assert_guarded_manifest(path, Allowances::default());
    }
}
