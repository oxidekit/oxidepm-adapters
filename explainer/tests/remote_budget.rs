//! The monthly money cap for remote calls. No test here opens a connection: the provider is
//! scripted.

use std::fs;
use std::sync::Arc;

use oxidepm_adapter_explainer::{
    build_request, explain, utc_month, worst_case_input_tokens, Budget, BudgetConfig, Builder,
    BundleStore, Config, Cost, Denied, ExplanationStore, ModelReply, Outcome, Price, ProviderError,
    RawItem, ScriptedProvider, Severity, SkipReason, Stats, Transition,
};
use serde_json::json;

const DAY: u64 = 86_400_000;
// 2026-11-30 12:00:00 UTC
const NOON: u64 = 1_796_040_000_000;
// 2026-12-01 00:00:00 UTC
const DECEMBER: u64 = 1_796_083_200_000;
const HAIKU: Price = Price {
    in_per_mtok: 100_000,
    out_per_mtok: 500_000,
};
const OPUS: Price = Price {
    in_per_mtok: 4_000_000,
    out_per_mtok: 20_000_000,
};

fn state() -> tempfile::TempDir {
    tempfile::tempdir_in(std::env::var("TMPDIR").unwrap_or_else(|_| "/var/tmp".into())).unwrap()
}

fn limits(monthly_micro_usd: u64) -> BudgetConfig {
    BudgetConfig {
        daily_calls: 1000,
        daily_tokens: 10_000_000,
        per_item_cooldown_secs: 0,
        monthly_micro_usd,
    }
}

fn cost(worst_micro_usd: u64) -> Cost {
    Cost {
        price: HAIKU,
        worst_micro_usd,
    }
}

#[test]
fn cost_is_rounded_up_to_the_next_millionth_of_a_dollar() {
    assert_eq!(HAIKU.cost(1000, 400), 300);
    assert_eq!(HAIKU.cost(0, 0), 0);
    assert_eq!(HAIKU.cost(1, 0), 1);
    assert_eq!(HAIKU.cost(10, 0), 1);
    assert_eq!(HAIKU.cost(11, 0), 2);
    assert_eq!(HAIKU.cost(0, 3), 2);
    assert_eq!(HAIKU.cost(1_000_000, 1_000_000), 600_000);
    assert_eq!(OPUS.cost(10_000, 1000), 60_000);
    assert_eq!(OPUS.cost(1, 1), 24);
    let most = Price {
        in_per_mtok: u64::MAX,
        out_per_mtok: u64::MAX,
    };
    assert_eq!(most.cost(u64::MAX, u64::MAX), u64::MAX);
}

#[test]
fn the_worst_case_counts_a_token_for_every_byte_plus_framing() {
    assert_eq!(worst_case_input_tokens(0), 64);
    assert_eq!(worst_case_input_tokens(32 * 1024), 32 * 1024 + 64);
}

#[test]
fn the_month_is_the_utc_calendar_month() {
    assert_eq!(utc_month(NOON), "2026-11");
    assert_eq!(utc_month(DECEMBER - 1), "2026-11");
    assert_eq!(utc_month(DECEMBER), "2026-12");
    assert_eq!(utc_month(0), "1970-01");
}

#[test]
fn a_reservation_that_would_pass_the_monthly_cap_is_denied() {
    let dir = state();
    let budget = Budget::open(dir.path(), limits(1000)).unwrap();
    assert!(budget.reserve_paid(NOON, "a", 10, cost(600)).is_ok());
    assert_eq!(
        budget.reserve_paid(NOON, "b", 10, cost(401)).unwrap_err(),
        Denied::SpendCap
    );
    assert!(budget.reserve_paid(NOON, "b", 10, cost(400)).is_ok());
    assert_eq!(
        budget
            .reserve_paid_retry(NOON, "b", 10, cost(1))
            .unwrap_err(),
        Denied::SpendCap
    );
    let usage = budget.usage(NOON).unwrap();
    assert_eq!((usage.calls, usage.micro_usd), (2, 1000));
    assert_eq!(usage.month, "2026-11");
    assert_eq!(Denied::SpendCap.label(), "spend_cap");
    assert!(Denied::SpendCap
        .to_string()
        .contains("monthly spending cap"));
}

#[test]
fn a_zero_cap_refuses_every_remote_call_but_not_a_local_one() {
    let dir = state();
    let budget = Budget::open(dir.path(), limits(0)).unwrap();
    assert_eq!(
        budget.reserve_paid(NOON, "a", 10, cost(1)).unwrap_err(),
        Denied::SpendCap
    );
    assert!(budget.reserve(NOON, "a", 10).is_ok());
    assert_eq!(budget.usage(NOON).unwrap().micro_usd, 0);
}

#[test]
fn settle_replaces_the_worst_case_with_the_real_cost() {
    let dir = state();
    let budget = Budget::open(dir.path(), limits(5_000_000)).unwrap();
    let a = budget.reserve_paid(NOON, "a", 500, cost(9_000)).unwrap();
    assert_eq!(budget.usage(NOON).unwrap().micro_usd, 9_000);
    budget.settle(a, Some(1000), Some(400));
    let usage = budget.usage(NOON).unwrap();
    assert_eq!((usage.tokens, usage.micro_usd), (1400, 300));
}

#[test]
fn a_reply_without_usage_keeps_the_reservation() {
    let dir = state();
    let budget = Budget::open(dir.path(), limits(5_000_000)).unwrap();
    let a = budget.reserve_paid(NOON, "a", 500, cost(9_000)).unwrap();
    budget.settle(a, None, None);
    let b = budget.reserve_paid(NOON, "b", 500, cost(9_000)).unwrap();
    budget.settle(b, Some(1000), None);
    assert_eq!(budget.usage(NOON).unwrap().micro_usd, 18_000);
}

#[test]
fn spend_survives_a_new_day_and_resets_with_a_new_month() {
    let dir = state();
    let budget = Budget::open(dir.path(), limits(1000)).unwrap();
    budget.reserve_paid(NOON - DAY, "a", 10, cost(700)).unwrap();
    // a new day in the same month: the day counters reset, the spend does not
    let usage = budget.usage(NOON).unwrap();
    assert_eq!((usage.calls, usage.micro_usd), (0, 700));
    assert_eq!(
        budget.reserve_paid(NOON, "b", 10, cost(301)).unwrap_err(),
        Denied::SpendCap
    );
    // a call reserved before midnight and settled after it still settles its money
    let late = budget
        .reserve_paid(DECEMBER - 1000, "c", 10, cost(300))
        .unwrap();
    budget.settle(late, Some(10), Some(10));
    assert_eq!(HAIKU.cost(10, 10), 6);
    assert_eq!(budget.usage(DECEMBER - 1).unwrap().micro_usd, 706);
    let pending = budget
        .reserve_paid(DECEMBER - 500, "d", 10, cost(294))
        .unwrap();
    // a new month starts from zero, and a settle from the old month does not touch it
    let usage = budget.usage(DECEMBER).unwrap();
    assert_eq!((usage.month.as_str(), usage.micro_usd), ("2026-12", 0));
    let fresh = budget.reserve_paid(DECEMBER, "e", 10, cost(1000)).unwrap();
    budget.settle(pending, Some(0), Some(0));
    assert_eq!(budget.usage(DECEMBER).unwrap().micro_usd, 1000);
    budget.settle(fresh, Some(0), Some(0));
    assert_eq!(budget.usage(DECEMBER).unwrap().micro_usd, 0);
}

#[test]
fn an_older_budget_file_reads_as_no_spend_in_the_current_month() {
    let dir = state();
    let old = json!({"day": "2026-11-30", "calls": 3, "tokens": 900, "per_item": {}});
    fs::write(dir.path().join("budget.json"), old.to_string()).unwrap();
    let budget = Budget::open(dir.path(), limits(1000)).unwrap();
    let usage = budget.usage(NOON).unwrap();
    assert_eq!(
        (
            usage.calls,
            usage.tokens,
            usage.micro_usd,
            usage.month.as_str()
        ),
        (3, 900, 0, "2026-11")
    );
    assert!(budget.reserve_paid(NOON, "a", 10, cost(1000)).is_ok());
}

#[test]
fn eight_threads_cannot_pass_the_money_cap() {
    let dir = state();
    let budget = Arc::new(Budget::open(dir.path(), limits(500)).unwrap());
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let budget = budget.clone();
            std::thread::spawn(move || {
                budget
                    .reserve_paid(NOON, &format!("item-{i}"), 1, cost(100))
                    .is_ok()
            })
        })
        .collect();
    let granted = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|ok| *ok)
        .count();
    assert_eq!(granted, 5);
    assert_eq!(budget.usage(NOON).unwrap().micro_usd, 500);
}

struct Rig {
    _dir: tempfile::TempDir,
    bundles: BundleStore,
    store: ExplanationStore,
    config: Config,
    provider: ScriptedProvider,
}

fn rig(monthly_micro_usd: u64) -> Rig {
    let dir = state();
    let text = format!(
        "[provider]\nenabled = true\nkind = \"anthropic-messages\"\n\
         endpoint = \"https://api.anthropic.com/v1/messages\"\n\
         model = \"claude-haiku-5-5\"\nconfirm_remote = \"api.anthropic.com\"\n\
         price_in_micro_usd_per_mtok = 100000\nprice_out_micro_usd_per_mtok = 500000\n\
         [budget]\nmonthly_micro_usd = {monthly_micro_usd}\n"
    );
    Rig {
        bundles: BundleStore::open(dir.path()).unwrap(),
        store: ExplanationStore::open(dir.path()).unwrap(),
        config: Config::parse(&text).unwrap(),
        provider: ScriptedProvider::new(),
        _dir: dir,
    }
}

fn put(rig: &Rig) -> String {
    let mut builder = Builder::new();
    builder.item(RawItem {
        id: "crash".to_owned(),
        kind: "crash_loop".to_owned(),
        app: "app:1".to_owned(),
        severity: Severity::Critical,
        transition: Some(Transition::New),
        first_seen: 1_000,
        last_seen: 2_000,
        numbers: vec![],
        enums: vec![],
        ages: vec![],
        evidence_ids: vec!["status:crash".to_owned()],
    });
    let bundle = builder.build(5);
    rig.bundles.write(&bundle).unwrap();
    bundle.bundle_id
}

fn answer() -> String {
    json!({
        "severity": "critical", "summary": "The app keeps restarting.",
        "evidence_ids": ["status:crash"], "confidence": 0.7,
        "suggested_next_check": "Check the last deploy.", "recipient": "operator",
    })
    .to_string()
}

/// The worst case the explainer reserves for the rig's one bundle.
fn worst(rig: &Rig, id: &str) -> u64 {
    let bundle = rig.bundles.read(id).unwrap();
    let request = build_request(
        &bundle,
        rig.config.provider.max_output_tokens,
        rig.config.timeout(),
    );
    HAIKU.cost(
        worst_case_input_tokens(request.system.len() + request.user.len()),
        u64::from(request.max_output_tokens),
    )
}

async fn run(rig: &Rig, id: &str) -> Outcome {
    explain(
        &rig.config,
        &rig.provider,
        &rig.bundles,
        &rig.store,
        NOON,
        id,
    )
    .await
}

fn spend(rig: &Rig) -> u64 {
    Budget::open(rig.store.state(), rig.config.budget.clone())
        .unwrap()
        .usage(NOON)
        .unwrap()
        .micro_usd
}

#[tokio::test]
async fn the_cap_denies_before_the_provider_is_called() {
    let probe = rig(5_000_000);
    let id = put(&probe);
    let need = worst(&probe, &id);
    assert!(need > 0);

    let tight = rig(need - 1);
    let id = put(&tight);
    tight.provider.push_text(&answer());
    assert_eq!(
        run(&tight, &id).await,
        Outcome::Skipped(SkipReason::Denied(Denied::SpendCap), None)
    );
    assert_eq!(tight.provider.calls(), 0);
    assert_eq!(spend(&tight), 0);

    let zero = rig(0);
    let id = put(&zero);
    zero.provider.push_text(&answer());
    assert_eq!(
        run(&zero, &id).await,
        Outcome::Skipped(SkipReason::Denied(Denied::SpendCap), None)
    );
    assert_eq!(zero.provider.calls(), 0);
    assert_eq!(Stats::load(zero.store.state()).skipped["spend_cap"], 1);

    let exact = rig(need);
    let id = put(&exact);
    exact
        .provider
        .push(Ok(ModelReply::new(answer()).with_usage(1000, 400)));
    assert!(matches!(run(&exact, &id).await, Outcome::Stored(_)));
    assert_eq!(exact.provider.calls(), 1);
}

#[tokio::test]
async fn a_stored_answer_costs_its_real_usage() {
    let rig = rig(5_000_000);
    let id = put(&rig);
    rig.provider
        .push(Ok(ModelReply::new(answer()).with_usage(1000, 400)));
    assert!(matches!(run(&rig, &id).await, Outcome::Stored(_)));
    assert_eq!(spend(&rig), 300);
}

#[tokio::test]
async fn an_answer_without_usage_keeps_the_worst_case() {
    let rig = rig(5_000_000);
    let id = put(&rig);
    rig.provider.push_text(&answer());
    assert!(matches!(run(&rig, &id).await, Outcome::Stored(_)));
    assert_eq!(spend(&rig), worst(&rig, &id));
}

#[tokio::test]
async fn a_failed_call_keeps_its_reservation() {
    let rig = rig(5_000_000);
    let id = put(&rig);
    rig.provider.push(Err(ProviderError::ModelRefused));
    assert_eq!(
        run(&rig, &id).await,
        Outcome::Failed(oxidepm_adapter_explainer::Failure::Provider(
            ProviderError::ModelRefused
        ))
    );
    assert_eq!(spend(&rig), worst(&rig, &id));
}

#[tokio::test]
async fn a_provider_that_is_not_ready_spends_nothing_and_is_not_called() {
    let rig = rig(5_000_000);
    let id = put(&rig);
    let provider = ScriptedProvider::new().with_ready_error(ProviderError::NoKey);
    provider.push_text(&answer());
    let outcome = explain(&rig.config, &provider, &rig.bundles, &rig.store, NOON, &id).await;
    assert_eq!(
        outcome,
        Outcome::Failed(oxidepm_adapter_explainer::Failure::Provider(
            ProviderError::NoKey
        ))
    );
    assert_eq!(provider.calls(), 0);
    let usage = Budget::open(rig.store.state(), rig.config.budget.clone())
        .unwrap()
        .usage(NOON)
        .unwrap();
    assert_eq!((usage.calls, usage.tokens, usage.micro_usd), (0, 0, 0));
    let stats = Stats::load(rig.store.state());
    assert_eq!(stats.calls, 0);
    assert_eq!(stats.provider_errors["no_key"], 1);
}

#[tokio::test]
async fn the_loopback_kind_spends_no_money() {
    let dir = state();
    let mut config = Config::default();
    config.provider.enabled = true;
    config.budget.monthly_micro_usd = 0;
    let rig = Rig {
        bundles: BundleStore::open(dir.path()).unwrap(),
        store: ExplanationStore::open(dir.path()).unwrap(),
        config,
        provider: ScriptedProvider::new(),
        _dir: dir,
    };
    let id = put(&rig);
    rig.provider
        .push(Ok(ModelReply::new(answer()).with_usage(1000, 400)));
    assert!(matches!(run(&rig, &id).await, Outcome::Stored(_)));
    assert_eq!(spend(&rig), 0);
}

#[tokio::test]
async fn the_longest_reply_reserves_its_whole_output_at_the_output_price() {
    // 4000 output tokens at 20 USD per million are 0.08 USD, before any input.
    assert_eq!(OPUS.cost(0, 4000), 80_000);
    assert_eq!(OPUS.cost(10_000, 4000), 120_000);

    let mut rig = rig(5_000_000);
    rig.config.provider.model = "claude-opus-5-5".to_owned();
    rig.config.provider.price_in_micro_usd_per_mtok = OPUS.in_per_mtok;
    rig.config.provider.price_out_micro_usd_per_mtok = OPUS.out_per_mtok;
    rig.config.provider.max_output_tokens = 4000;
    rig.config.validate().unwrap();
    let id = put(&rig);
    let request = build_request(&rig.bundles.read(&id).unwrap(), 4000, rig.config.timeout());
    let input_bytes = (request.system.len() + request.user.len()) as u64;
    rig.provider.push(Err(ProviderError::OutputLimit));
    assert!(matches!(run(&rig, &id).await, Outcome::Failed(_)));
    // A failed call keeps the reservation: 4 millionths for each input byte and the framing,
    // plus the 80000 for the output.
    assert_eq!(spend(&rig), (input_bytes + 64) * 4 + 80_000);
}
