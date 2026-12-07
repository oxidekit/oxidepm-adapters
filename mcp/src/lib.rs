#![forbid(unsafe_code)]

//! Read-only Model Context Protocol (MCP) stdio adapter for OxidePM.

pub mod check;
pub mod daemon;
pub mod protocol;
pub mod resources;
pub mod server;
pub mod service;
pub mod tools;

#[cfg(test)]
mod tests;

pub const MANIFEST_JSON: &str = include_str!("../manifest.json");

#[cfg(test)]
mod manifest_tests {
    use oxidepm_adapter_proto::manifest::{Kind, Manifest, ValidateCtx, VerbMode, VerbTier};
    use oxidepm_adapter_proto::permissions::{
        Enforce, HostLevel, HostScope, NetworkMode, SpawnMode,
    };

    use super::MANIFEST_JSON;

    #[test]
    fn manifest_is_valid_pure_class_and_ai_driven() {
        let manifest = Manifest::parse(MANIFEST_JSON.as_bytes()).expect("parse manifest.json");
        let ctx = ValidateCtx::new(semver::Version::new(0, 5, 0));
        manifest.validate(&ctx).expect("validate manifest.json");

        assert_eq!(manifest.schema, 1);
        assert_eq!(manifest.name, "mcp");
        assert_eq!(manifest.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(manifest.kind, Kind::Tool);
        assert!(manifest.ai_driven, "mcp adapter must declare ai_driven");
        assert_eq!(manifest.exec, "oxidepm-mcp");
        assert_eq!(manifest.provides.verbs.len(), 1);
        let verb = &manifest.provides.verbs[0];
        assert_eq!(verb.name, "mcp");
        assert_eq!(verb.tier, VerbTier::Safe);
        assert_eq!(verb.mode, VerbMode::Session);
        assert!(!verb.writes);
        assert!(!verb.dry_run);

        let perms = &manifest.permissions;
        assert!(perms.is_pure_class(), "mcp manifest must stay pure class");
        assert_eq!(perms.host.level, HostLevel::Read);
        assert_eq!(perms.host.scope, HostScope::All);
        assert!(!perms.host.admission);
        assert_eq!(perms.network.mode, NetworkMode::None);
        assert!(perms.network.hosts.is_empty());
        assert!(perms.network.listen.is_empty());
        assert_eq!(perms.spawn.mode, SpawnMode::None);
        assert!(perms.spawn.names.is_empty());
        assert!(perms.fs.read.is_empty());
        assert!(perms.fs.write.is_empty());
        assert!(perms.env_pass.is_empty());
        assert!(perms.events.is_empty());

        for required in [
            Enforce::FsRead,
            Enforce::FsWrite,
            Enforce::Network,
            Enforce::Spawn,
        ] {
            assert!(
                perms.requires_enforcement.contains(&required),
                "missing required enforcement {required:?}"
            );
        }
    }
}
