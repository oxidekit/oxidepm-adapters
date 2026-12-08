//! The remote provider: Anthropic's Messages API on the hosts the manifest lists.
//!
//! The host list comes from the adapter's own manifest at build time, so the code and the
//! permission a user accepts cannot drift apart.

use std::sync::LazyLock;

/// The environment variable that holds the API key. The key is never read from a file.
pub const API_KEY_VAR: &str = "OXIDEPM_EXPLAINER_API_KEY";

/// Names in the manifest's host list that only reach this machine.
const LOOPBACK_NAMES: [&str; 3] = ["127.0.0.1", "localhost", "::1"];

static REMOTE_HOSTS: LazyLock<Vec<String>> = LazyLock::new(|| {
    let manifest: serde_json::Value = serde_json::from_str(include_str!("../manifest.json"))
        .expect("the adapter manifest is valid JSON");
    manifest["permissions"]["network"]["hosts"]
        .as_array()
        .expect("the adapter manifest lists its hosts")
        .iter()
        .map(|host| {
            host.as_str()
                .expect("every manifest host is a string")
                .to_owned()
        })
        .filter(|host| !LOOPBACK_NAMES.contains(&host.as_str()))
        .collect()
});

/// The remote hosts a provider may connect to: the manifest's hosts minus the loopback names.
pub fn remote_hosts() -> &'static [String] {
    &REMOTE_HOSTS
}
