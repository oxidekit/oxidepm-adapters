#[test]
fn manifest_declares_only_the_upgrade_grant() {
    use oxidepm_adapter_proto::manifest::{Kind, ValidateCtx, VerbMode, VerbTier};
    use oxidepm_adapter_proto::permissions::{
        Enforce, HostLevel, HostScope, NetworkMode, SpawnMode,
    };
    use oxidepm_adapter_proto::Manifest;

    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("manifest.json");
    let manifest = Manifest::parse(&std::fs::read(path).unwrap()).unwrap();
    let version = env!("CARGO_PKG_VERSION").parse().unwrap();
    manifest.validate(&ValidateCtx::new(version)).unwrap();
    assert_eq!(manifest.name, "runs-upgrade");
    assert_eq!(manifest.exec, "oxidepm-runs-upgrade");
    assert_eq!(manifest.kind, Kind::Tool);
    assert_eq!(manifest.tags, ["runs-upgrade"]);
    let [verb] = manifest.provides.verbs.as_slice() else {
        panic!("expected one verb");
    };
    assert_eq!(verb.name, "runs-upgrade");
    assert_eq!(verb.mode, VerbMode::Relayed);
    assert_eq!(verb.tier, VerbTier::Dangerous);
    assert!(verb.writes && verb.dry_run);
    assert_eq!(verb.max_runtime_secs, 3600);
    assert_eq!(
        verb.args_summary,
        "rolling SPEC [--request | --approval ID] | resume SPEC [--request | --approval ID] | status NAME"
    );
    let grants = manifest.permissions;
    assert_eq!(grants.host.level, HostLevel::Lifecycle);
    assert_eq!(grants.host.scope, HostScope::OptedIn);
    assert!(grants.events.is_empty());
    assert!(grants.env_pass.is_empty());
    assert_eq!(grants.fs.read, ["any"]);
    assert_eq!(grants.fs.write, ["$STATE", "$CWD"]);
    assert!(!grants.host.admission);
    assert!(grants.connect_env_socket.is_empty());
    assert_eq!(grants.network.mode, NetworkMode::None);
    assert_eq!(grants.spawn.mode, SpawnMode::None);
    assert_eq!(grants.memory_mb, 64);
    assert_eq!(
        grants.requires_enforcement,
        [Enforce::Network, Enforce::FsWrite]
    );
}
