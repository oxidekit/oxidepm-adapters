//! Shared SSH deploy and inspection commands.

pub mod legacy;

#[cfg(test)]
mod manifest_tests {
    #[test]
    fn manifest_passes_protocol_validation() {
        oxidepm_adapter_proto::Manifest::parse(include_bytes!("../manifest.json")).unwrap();
    }
}
