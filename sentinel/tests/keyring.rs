use chrono::{TimeZone, Utc};
use oxidepm_adapter_proto::messages::EventParams;
use oxidepm_adapter_sentinel::config::Config;
use oxidepm_adapter_sentinel::rules::logpat::LogRules;
use oxidepm_adapter_sentinel::store::Store;
use serde_json::json;

#[test]
fn keyring_prompt_pack_rule_is_off_by_default_and_matches_when_on() {
    let disabled = Config::parse("[log_pack.keyring_prompt]\napps = ['forge']\n");
    let enabled = Config::parse("[log_pack.keyring_prompt]\nenabled = true\napps = ['forge']\n")
        .expect("configure the keyring prompt rule");
    let mut disabled = LogRules::new(&disabled.unwrap()).unwrap();
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path()).unwrap();
    let now = 1_800_000_000_000;
    for (index, phrase) in [
        "unlock the keyring",
        "Failed to unlock",
        "locked keyring",
        "Cannot autolaunch D-Bus",
    ]
    .into_iter()
    .enumerate()
    {
        let seq = index + 1;
        let event = || -> EventParams {
            let at = Utc.timestamp_millis_opt(now as i64).unwrap();
            serde_json::from_value(json!({
                "seq": seq, "at": at, "family": "log", "kind": "lines",
                "app": {"id": 7, "name": "forge"},
                "data": {"lines": [{
                    "seq": seq, "ts": at, "line": format!("{phrase}: private text"),
                    "stream": "stdout", "level": "unknown", "untrusted": true
                }]}
            }))
            .unwrap()
        };
        assert!(disabled.batch(event(), now).is_empty());
        let hits = LogRules::new(&enabled).unwrap().batch(event(), now);
        assert_eq!(hits.len(), 1, "{phrase}");
        assert_eq!(hits[0].key.kind, "log_pattern:keyring-prompt");
        store.write_log_evidence(&hits[0].evidence).unwrap();
        let evidence = serde_json::to_value(&hits[0].evidence[0]).unwrap();
        assert_eq!(evidence["snippet"], "Keyring prompt [redacted]");
    }
}
