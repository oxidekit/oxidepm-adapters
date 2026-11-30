//! Sentinel watches opted-in apps through the daemon's adapter protocol.

mod config;
mod rules;
mod service;
mod verbs;

use oxidepm_adapter_sdk::Exit;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Exit::Refused(error) = oxidepm_adapter_sdk::run_with_host(
        "sentinel",
        env!("CARGO_PKG_VERSION"),
        service::Sentinel::new,
    )
    .await
    {
        eprintln!("sentinel: {error}");
        std::process::exit(1);
    }
}
