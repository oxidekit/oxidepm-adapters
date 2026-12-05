//! Shared SSH deploy and inspection commands.

mod device;
mod docs_publish;
pub mod legacy;
mod remote;
mod remote_deploy;

pub use docs_publish::process::{run_curl, CurlOutput, PublishRunner};
pub use legacy::{Emit, SshOutput, SshRunner};
pub use remote::{invoke, invoke_with_publish, Tools, NAME};

#[cfg(test)]
mod manifest_tests {
    #[test]
    fn manifest_passes_protocol_validation() {
        let manifest =
            oxidepm_adapter_proto::Manifest::parse(include_bytes!("../manifest.json")).unwrap();
        let version = env!("CARGO_PKG_VERSION").parse().unwrap();
        manifest
            .validate(&oxidepm_adapter_proto::manifest::ValidateCtx::new(version))
            .unwrap();
    }

    #[test]
    fn docs_publish_declares_its_subcommand_and_named_programs() {
        let manifest: serde_json::Value =
            serde_json::from_str(include_str!("../manifest.json")).unwrap();
        assert_eq!(
            manifest["permissions"]["spawn"],
            serde_json::json!({"mode": "named", "names": ["ssh", "rsync", "curl"]})
        );
        assert!(manifest["provides"]["verbs"][0]["args_summary"]
            .as_str()
            .unwrap()
            .contains("docs-publish SPEC"));
    }
}
