#![forbid(unsafe_code)]

//! `oxidepm-mcp`: read-only Model Context Protocol (MCP) stdio server adapter (`oxidepm mcp`).

use oxidepm_adapter_mcp::service::McpService;
use oxidepm_adapter_mcp::MANIFEST_JSON;
use oxidepm_adapter_sdk::Exit;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let manifest: serde_json::Value =
        serde_json::from_str(MANIFEST_JSON).expect("manifest.json is valid JSON");
    let name = manifest["name"]
        .as_str()
        .expect("manifest name")
        .to_string();
    let version = manifest["version"]
        .as_str()
        .expect("manifest version")
        .to_string();

    // When started for `oxidepm mcp`, the daemon provides a session socket so stdio stays
    // dedicated to MCP JSON-RPC. During enable-time probing, OXIDEPM_SESSION_SOCKET is unset
    // and the adapter protocol runs directly over stdio.
    let exit = if std::env::var_os("OXIDEPM_SESSION_SOCKET").is_some() {
        oxidepm_adapter_sdk::run_session(&name, &version, |_, host| McpService::new(host, true))
            .await
    } else {
        oxidepm_adapter_sdk::run_with_host(&name, &version, |_, host| McpService::new(host, false))
            .await
    };

    match exit {
        Exit::Clean => {}
        Exit::Refused(why) => {
            eprintln!("mcp: {why}");
            std::process::exit(1);
        }
    }
}
