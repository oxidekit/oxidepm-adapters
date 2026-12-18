mod common;

use std::time::{Duration, Instant};

use common::service::{config, invoke, model, refused, result, setup, write_config};
use oxidepm_adapter_explainer::{Budget, BudgetConfig, BundleStore, ExplanationStore, Stats};
use oxidepm_runtime_testkit::{wait_for, Env, Run};
use serde_json::json;

fn item(env: &Env, number: u32, options: &[&str]) -> Run {
    let id = format!("disk:{number}");
    let items = json!([{
        "id": id, "kind":"disk", "subject": number, "value": 9, "label": "worker",
        "first_seen": 1000, "last_seen": 2000, "severity":"critical", "evidence_ids":["disk:1"]
    }])
    .to_string();
    invoke(env, options, &["item", &id, "--items", &items, "--async"])
}

fn delayed(wait: Duration, summary: &str) -> common::Server {
    let answer = json!({
        "severity": "warning", "summary": summary, "evidence_ids": ["disk:1"],
        "confidence": 0.8, "suggested_next_check": "Check the disk trend.", "recipient": "operator"
    });
    let reply = common::ok_json(&common::completion(&answer.to_string()));
    common::serve(move |_| {
        std::thread::sleep(wait);
        reply.clone()
    })
}

#[test]
fn queued_item_returns_before_the_model_and_stores_the_answer_later() {
    let server = delayed(Duration::from_secs(2), "Disk space is low.");
    let env = setup(Some(&config(&server, true, 20)));
    let started = Instant::now();
    let run = item(&env, 1, &[]);
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "{}",
        run.all()
    );
    let data = result(run);
    assert_eq!(data["queued"], true);
    let id = data["bundle_id"].as_str().unwrap();
    let store = ExplanationStore::open(&env.adapter_state_dir("explainer")).unwrap();
    assert!(store.find(id).unwrap().is_none());
    write_config(&env, &config(&server, false, 20));
    assert!(wait_for(10, || store.find(id).unwrap().is_some()));
    assert_eq!(server.connections(), 1);
}

#[test]
fn a_fifth_background_explanation_is_refused() {
    let server = delayed(Duration::from_secs(4), "Disk space is low.");
    let env = setup(Some(&config(&server, true, 20)));
    for id in 1..=4 {
        assert_eq!(result(item(&env, id, &[]))["queued"], true);
    }
    refused(item(&env, 5, &[]), 1, "busy, try again");
    assert!(wait_for(8, || server.connections() == 4));
    let store = ExplanationStore::open(&env.adapter_state_dir("explainer")).unwrap();
    assert!(wait_for(10, || store.list().unwrap().len() == 4));
}

#[test]
fn a_background_retry_has_room_for_both_attempts_within_the_deadline() {
    let invalid = common::ok_json(&common::completion("unusable text"));
    let valid = common::ok_json(&common::completion(&json!({
        "severity": "warning", "summary": "Disk space is low.", "evidence_ids": ["disk:1"],
        "confidence": 0.8, "suggested_next_check": "Check the disk trend.", "recipient": "operator"
    }).to_string()));
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let server = common::serve(move |_| {
        let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if call == 0 {
            std::thread::sleep(Duration::from_secs(7));
            invalid.clone()
        } else {
            std::thread::sleep(Duration::from_secs(9));
            valid.clone()
        }
    });
    let settings = config(&server, true, 20).replace("[provider]", "[provider]\ntimeout_secs = 10");
    let env = setup(Some(&settings));
    let state = env.adapter_state_dir("explainer");
    let queued = result(item(&env, 1, &[]));
    let id = queued["bundle_id"].as_str().unwrap();
    let store = ExplanationStore::open(&state).unwrap();
    assert!(wait_for(24, || store.find(id).unwrap().is_some()));
    assert_eq!(server.connections(), 2);
    let counters = serde_json::to_value(Stats::load(&state)).unwrap();
    assert!(counters["background_errors"]
        .as_object()
        .unwrap()
        .is_empty());
    let usage = Budget::open(&state, BudgetConfig::default()).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    assert_eq!(usage.usage(now.as_millis() as u64).unwrap().calls, 2);
}

#[test]
fn queued_items_reuse_existing_spend_guards_and_dry_run_never_queues() {
    let server = model("disk:1", "Disk space is low.");
    let env = setup(Some(&config(&server, false, 1)));
    let state = env.adapter_state_dir("explainer");
    refused(item(&env, 1, &[]), 1, "explanations are off");
    assert!(BundleStore::open(&state)
        .unwrap()
        .list()
        .unwrap()
        .is_empty());
    assert_eq!(server.connections(), 0);

    write_config(&env, &config(&server, true, 1));
    let preview = result(item(&env, 2, &["--dry-run"]));
    assert_eq!(preview["dry_run"], true);
    assert!(preview.get("queued").is_none());
    assert_eq!(server.connections(), 0);

    let first = result(item(&env, 1, &[]));
    let store = ExplanationStore::open(&state).unwrap();
    assert!(wait_for(8, || store
        .find(first["bundle_id"].as_str().unwrap())
        .unwrap()
        .is_some()));
    let repeated = result(item(&env, 1, &[]));
    assert_eq!(first["bundle_id"], repeated["bundle_id"]);
    assert!(wait_for(5, || Stats::load(&state)
        .skipped
        .get("already_explained")
        == Some(&1)));

    assert_eq!(result(item(&env, 2, &[]))["queued"], true);
    assert!(wait_for(5, || Stats::load(&state)
        .skipped
        .get("calls_exhausted")
        == Some(&1)));
    assert_eq!(server.connections(), 1);
}
