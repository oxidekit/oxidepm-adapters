//! Run Unreal Engine build tools, commandlets and packaged games.
//!
//! Two parts: the `unreal` runtime (the daemon runs what this program describes) and the
//! `unreal` verb (this program runs one engine program in a sandbox and reports the result).

mod checksum;
mod compare;
mod fixtures;
mod flags;
mod gate;
mod mutex;
mod package;
mod result;
mod retention;
mod run;
mod runtime;
mod service;
mod spec;
mod swap;
mod validate;

use oxidepm_adapter_sdk::Exit;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Exit::Refused(why) =
        oxidepm_adapter_sdk::run_with_host("unreal", env!("CARGO_PKG_VERSION"), |init, host| {
            service::Adapter::new(init.paths.state.clone().into(), host)
        })
        .await
    {
        eprintln!("unreal: {why}");
        std::process::exit(2);
    }
}
