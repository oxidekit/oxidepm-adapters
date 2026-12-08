use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use oxidepm_adapter_explainer::{estimate_tokens, utc_day, Budget, BudgetConfig, Denied};

const DAY: u64 = 86_400_000;
// 2026-11-30 12:00:00 UTC
const NOON: u64 = 1_796_040_000_000;

fn state() -> tempfile::TempDir {
    tempfile::tempdir_in(std::env::var("TMPDIR").unwrap_or_else(|_| "/var/tmp".into())).unwrap()
}

fn limits(calls: u32, tokens: u64, cooldown: u64) -> BudgetConfig {
    BudgetConfig {
        daily_calls: calls,
        daily_tokens: tokens,
        per_item_cooldown_secs: cooldown,
        ..BudgetConfig::default()
    }
}

#[test]
fn the_utc_day_is_computed_from_milliseconds() {
    assert_eq!(utc_day(0), "1970-01-01");
    assert_eq!(utc_day(DAY - 1), "1970-01-01");
    assert_eq!(utc_day(DAY), "1970-01-02");
    assert_eq!(utc_day(951_782_400_000), "2000-02-29");
    assert_eq!(utc_day(1_709_164_800_000), "2024-02-29");
    assert_eq!(utc_day(1_709_251_200_000), "2024-03-01");
    assert_eq!(utc_day(1_798_675_199_000), "2026-12-30");
    assert_eq!(utc_day(1_798_675_200_000), "2026-12-31");
    assert_eq!(utc_day(NOON), "2026-11-30");
}

#[test]
fn the_estimate_is_a_third_of_the_message_plus_the_output_limit() {
    assert_eq!(estimate_tokens(3000, 400), 1400);
    assert_eq!(estimate_tokens(0, 16), 16);
}

#[test]
fn the_call_cap_denies_the_next_reservation() {
    let dir = state();
    let budget = Budget::open(dir.path(), limits(2, 1_000_000, 0)).unwrap();
    assert!(budget.reserve(NOON, "a", 10).is_ok());
    assert!(budget.reserve(NOON, "b", 10).is_ok());
    assert_eq!(
        budget.reserve(NOON, "c", 10).unwrap_err(),
        Denied::CallsExhausted
    );
    let other = state();
    let none = Budget::open(other.path(), limits(0, 1_000_000, 0)).unwrap();
    assert_eq!(
        none.reserve(NOON, "a", 1).unwrap_err(),
        Denied::CallsExhausted
    );
}

#[test]
fn the_token_cap_denies_a_reservation_that_would_pass_it() {
    let dir = state();
    let budget = Budget::open(dir.path(), limits(100, 1000, 0)).unwrap();
    assert!(budget.reserve(NOON, "a", 600).is_ok());
    assert_eq!(
        budget.reserve(NOON, "b", 401).unwrap_err(),
        Denied::TokensExhausted
    );
    assert!(budget.reserve(NOON, "b", 400).is_ok());
    assert_eq!(
        budget.reserve(NOON, "c", 1).unwrap_err(),
        Denied::TokensExhausted
    );
    // a denied reservation counts nothing
    assert_eq!(budget.usage(NOON).unwrap().calls, 2);
    assert_eq!(budget.usage(NOON).unwrap().tokens, 1000);
}

#[test]
fn an_item_waits_for_its_cooldown() {
    let dir = state();
    let budget = Budget::open(dir.path(), limits(100, 1_000_000, 600)).unwrap();
    budget.reserve(NOON, "a", 10).unwrap();
    assert_eq!(
        budget.reserve(NOON + 1_000, "a", 10).unwrap_err(),
        Denied::Cooldown(599)
    );
    assert_eq!(
        budget.reserve(NOON + 599_001, "a", 10).unwrap_err(),
        Denied::Cooldown(1)
    );
    // another item is not held back
    assert!(budget.reserve(NOON + 1_000, "b", 10).is_ok());
    assert!(budget.reserve(NOON + 600_000, "a", 10).is_ok());
    // the retry path ignores the cooldown but not the caps
    assert!(budget.reserve_retry(NOON + 600_001, "a", 10).is_ok());
    let other = state();
    let tight = Budget::open(other.path(), limits(1, 1_000_000, 600)).unwrap();
    tight.reserve(NOON, "a", 10).unwrap();
    assert_eq!(
        tight.reserve_retry(NOON, "a", 10).unwrap_err(),
        Denied::CallsExhausted
    );
}

#[test]
fn a_new_utc_day_resets_the_counters() {
    let dir = state();
    let budget = Budget::open(dir.path(), limits(1, 1000, 3600)).unwrap();
    let late = NOON - NOON % DAY + DAY - 1000;
    budget.reserve(late, "a", 900).unwrap();
    assert_eq!(
        budget.reserve(late + 500, "a", 1).unwrap_err(),
        Denied::CallsExhausted
    );
    let next = late + 1000;
    assert_eq!(utc_day(next), utc_day(late + 1000));
    assert_ne!(utc_day(next), utc_day(late));
    // new day: counters are zero (the item cooldown still applies by time)
    assert!(budget.reserve(next, "b", 900).is_ok());
    let usage = budget.usage(next).unwrap();
    assert_eq!(
        (usage.calls, usage.tokens, usage.day.as_str()),
        (1, 900, utc_day(next).as_str())
    );
}

#[test]
fn settle_replaces_the_estimate_with_the_reported_usage() {
    let dir = state();
    let budget = Budget::open(dir.path(), limits(100, 1_000_000, 0)).unwrap();
    let a = budget.reserve(NOON, "a", 500).unwrap();
    budget.settle(a, Some(100), Some(50));
    assert_eq!(budget.usage(NOON).unwrap().tokens, 150);
    let b = budget.reserve(NOON, "b", 500).unwrap();
    budget.settle(b, Some(900), Some(400));
    assert_eq!(budget.usage(NOON).unwrap().tokens, 150 + 1300);
}

#[test]
fn settle_without_a_report_keeps_the_estimate() {
    let dir = state();
    let budget = Budget::open(dir.path(), limits(100, 1_000_000, 0)).unwrap();
    let a = budget.reserve(NOON, "a", 500).unwrap();
    budget.settle(a, None, None);
    assert_eq!(budget.usage(NOON).unwrap().tokens, 500);
    let b = budget.reserve(NOON, "b", 500).unwrap();
    budget.settle(b, Some(10), None);
    assert_eq!(budget.usage(NOON).unwrap().tokens, 1000);
}

#[test]
fn settle_after_midnight_does_not_touch_the_new_day() {
    let dir = state();
    let budget = Budget::open(dir.path(), limits(100, 1_000_000, 0)).unwrap();
    let late = NOON - NOON % DAY + DAY - 1000;
    let a = budget.reserve(late, "a", 500).unwrap();
    budget.reserve(late + 2000, "b", 700).unwrap();
    budget.settle(a, Some(1), Some(1));
    assert_eq!(budget.usage(late + 2000).unwrap().tokens, 700);
}

#[test]
fn a_crash_between_reserve_and_settle_keeps_the_reservation() {
    let dir = state();
    {
        let budget = Budget::open(dir.path(), limits(100, 1_000_000, 0)).unwrap();
        let _lost = budget.reserve(NOON, "a", 500).unwrap();
        // the process ends here: no settle
    }
    let again = Budget::open(dir.path(), limits(100, 1_000_000, 0)).unwrap();
    let usage = again.usage(NOON).unwrap();
    assert_eq!((usage.calls, usage.tokens), (1, 500));
}

#[test]
fn eight_threads_cannot_pass_the_cap() {
    let dir = state();
    let path = Arc::new(dir.path().to_path_buf());
    let granted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handles: Vec<_> = (0..8)
        .map(|t| {
            let (path, granted) = (path.clone(), granted.clone());
            std::thread::spawn(move || {
                // each thread has its own handle, as separate processes would
                let budget = Budget::open(&path, limits(10, 1_000_000, 0)).unwrap();
                for n in 0..10 {
                    if budget.reserve(NOON, &format!("t{t}-{n}"), 10).is_ok() {
                        granted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(granted.load(std::sync::atomic::Ordering::SeqCst), 10);
    let usage = Budget::open(&path, limits(10, 1_000_000, 0))
        .unwrap()
        .usage(NOON)
        .unwrap();
    assert_eq!((usage.calls, usage.tokens), (10, 100));
}

#[test]
fn eight_threads_cannot_pass_the_token_cap() {
    let dir = state();
    let path = Arc::new(dir.path().to_path_buf());
    let granted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handles: Vec<_> = (0..8)
        .map(|t| {
            let (path, granted) = (path.clone(), granted.clone());
            std::thread::spawn(move || {
                let budget = Budget::open(&path, limits(1000, 1000, 0)).unwrap();
                for n in 0..10 {
                    if budget.reserve(NOON, &format!("t{t}-{n}"), 100).is_ok() {
                        granted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(granted.load(std::sync::atomic::Ordering::SeqCst), 10);
}

#[test]
fn the_files_are_owner_only_and_a_bad_file_fails_closed() {
    let dir = state();
    let budget = Budget::open(dir.path(), limits(5, 1000, 0)).unwrap();
    budget.reserve(NOON, "a", 1).unwrap();
    for name in ["budget.json", "budget.lock"] {
        let mode = fs::metadata(dir.path().join(name))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{name}");
    }
    fs::write(dir.path().join("budget.json"), "garbage").unwrap();
    assert_eq!(
        budget.reserve(NOON, "b", 1).unwrap_err(),
        Denied::Unavailable
    );
    // a link in place of the file is refused as well
    fs::remove_file(dir.path().join("budget.json")).unwrap();
    std::os::unix::fs::symlink("/dev/null", dir.path().join("budget.json")).unwrap();
    assert_eq!(
        budget.reserve(NOON, "b", 1).unwrap_err(),
        Denied::Unavailable
    );
}

#[test]
fn the_item_list_stays_bounded() {
    let dir = state();
    let budget = Budget::open(dir.path(), limits(2000, 100_000_000, 600)).unwrap();
    for n in 0..1100u64 {
        // distinct days would reset; stay inside one day
        budget.reserve(NOON + n, &format!("item-{n}"), 1).unwrap();
    }
    let usage = budget.usage(NOON + 2000).unwrap();
    assert_eq!(usage.calls, 1100);
    assert_eq!(usage.per_item.len(), 1024);
    // the oldest items were the ones dropped
    assert!(!usage.per_item.contains_key("item-0"));
    assert!(usage.per_item.contains_key("item-1099"));
}
