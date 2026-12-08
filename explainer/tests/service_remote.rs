//! The remote provider through a real daemon. No test here reaches a remote host: one run is
//! stopped by the missing key and the other by a zero spending cap, both before any request.
mod common;

use std::fs;
use std::path::Path;

use common::service::{invoke, refused, result, setup_with_env};
use oxidepm_adapter_explainer::{Builder, Bundle, RawItem, Severity};
use oxidepm_runtime_testkit::Env;

const CANARY: &str = "canary-key-61b7d02e9f3a";

fn remote_config(monthly_micro_usd: u64) -> String {
    format!(
        "[provider]\nenabled = true\nkind = \"anthropic-messages\"\n\
         endpoint = \"https://api.anthropic.com/v1/messages\"\n\
         model = \"claude-haiku-5-5\"\nconfirm_remote = \"api.anthropic.com\"\n\
         price_in_micro_usd_per_mtok = 100000\nprice_out_micro_usd_per_mtok = 500000\n\
         [budget]\nmonthly_micro_usd = {monthly_micro_usd}\n"
    )
}

fn add_bundle(env: &Env) -> String {
    let bundle: Bundle = Builder::new()
        .item(RawItem {
            id: "disk".into(),
            kind: "disk".into(),
            app: "worker".into(),
            severity: Severity::Warning,
            transition: None,
            first_seen: 1,
            last_seen: 2,
            numbers: vec![],
            enums: vec![],
            ages: vec![],
            evidence_ids: vec!["disk:1".into()],
        })
        .build(1);
    let added = result(invoke(
        env,
        &[],
        &["bundle", "add", &serde_json::to_string(&bundle).unwrap()],
    ));
    assert_eq!(added["bundle_id"], bundle.bundle_id);
    bundle.bundle_id
}

/// Every regular file under `dir` that holds `needle`.
fn files_holding(dir: &Path, needle: &[u8], out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            files_holding(&path, needle, out);
        } else if kind.is_file() {
            if let Ok(bytes) = fs::read(&path) {
                if bytes.windows(needle.len()).any(|w| w == needle) {
                    out.push(path.display().to_string());
                }
            }
        }
    }
}

#[test]
fn the_key_reaches_the_adapter_and_never_its_replies_files_or_logs() {
    let env = setup_with_env(
        Some(&remote_config(0)),
        &[("OXIDEPM_EXPLAINER_API_KEY", CANARY)],
    );
    let status = env.cli_raw(&["explain", "status"]);
    assert_eq!(status.code, 0, "{}", status.all());
    for text in [
        "Provider: enabled",
        "Kind: anthropic-messages",
        "Endpoint: api.anthropic.com:443",
        "Model: claude-haiku-5-5",
        "API key: set in OXIDEPM_EXPLAINER_API_KEY",
        "Spend on remote calls",
        "0.000000 / 0.000000 USD",
    ] {
        assert!(status.stdout.contains(text), "{text}\n{}", status.all());
    }
    let data = result(invoke(&env, &[], &["status"]));
    assert_eq!(data["provider"]["key_set"], true);
    assert_eq!(data["provider"]["kind"], "anthropic-messages");
    assert_eq!(data["budget"]["monthly_micro_usd"], 0);
    assert_eq!(data["budget"]["micro_usd"], 0);
    assert_eq!(data["budget"]["month"].as_str().unwrap().len(), 7);

    let id = add_bundle(&env);
    let preview = invoke(&env, &["--dry-run"], &["run", &id]);
    let preview = result(preview);
    assert_eq!(preview["endpoint"], "api.anthropic.com:443");
    assert!(preview["bytes"].as_u64().unwrap() > 0);

    // The cap is zero, so the run stops before any request.
    let run = env.cli_raw(&["explain", "run", &id]);
    assert!(!run.all().contains(CANARY));
    refused(run, 1, "monthly spending cap");
    let data = result(invoke(&env, &[], &["status"]));
    assert_eq!(data["stats"]["calls"], 0);
    assert_eq!(data["stats"]["skipped"]["spend_cap"], 1);
    assert_eq!(data["budget"]["calls"], 0);

    assert!(!env.daemon_stderr().contains(CANARY));
    let mut leaks = Vec::new();
    files_holding(env.dir.path(), CANARY.as_bytes(), &mut leaks);
    assert!(leaks.is_empty(), "{leaks:?}");
}

#[test]
fn without_the_key_a_run_fails_before_any_reservation_or_call() {
    let env = setup_with_env(Some(&remote_config(5_000_000)), &[]);
    let status = env.cli_raw(&["explain", "status"]);
    assert_eq!(status.code, 0, "{}", status.all());
    assert!(
        status
            .stdout
            .contains("API key: not set (start the daemon with OXIDEPM_EXPLAINER_API_KEY set)"),
        "{}",
        status.all()
    );
    assert!(
        status.stdout.contains("0.000000 / 5.000000 USD"),
        "{}",
        status.all()
    );
    assert_eq!(
        result(invoke(&env, &[], &["status"]))["provider"]["key_set"],
        false
    );

    let id = add_bundle(&env);
    refused(
        env.cli_raw(&["explain", "run", &id]),
        1,
        "no usable API key",
    );
    let data = result(invoke(&env, &[], &["status"]));
    assert_eq!(data["stats"]["calls"], 0);
    assert_eq!(data["stats"]["provider_errors"]["no_key"], 1);
    assert_eq!(data["budget"]["calls"], 0);
    assert_eq!(data["budget"]["tokens"], 0);
    assert_eq!(data["budget"]["micro_usd"], 0);
}
