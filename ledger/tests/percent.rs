mod common;

use common::row;
use oxidepm_adapter_ledger::{percent, RowState::*};

#[test]
fn empty_and_completed_roads() {
    assert_eq!(percent(0, &[]), 0);
    assert_eq!(percent(u64::MAX, &[]), 100);
    assert_eq!(percent(0, &[row("done", u32::MAX, 10, Done)]), 100);
}

#[test]
fn redraw_adds_work_and_lowers_progress() {
    let mut rows = vec![row("current", 4, 5, Running)];
    assert_eq!(percent(3, &rows), 71);
    rows.push(row("additional-work", 5, 0, Open));
    rows.push(row("partially-complete", 2, 5, Running));
    assert_eq!(percent(3, &rows), 43);
}

#[test]
fn finished_rows_count_once_regardless_of_weight() {
    let rows = [row("done", 80, 10, Done), row("open", 3, 0, Open)];
    assert_eq!(percent(0, &rows), 25);
}

#[test]
fn percent_stays_in_range_for_random_rows() {
    // Keep the sequence reproducible without an external seed.
    let mut seed = 0xb2a9_f120_7df2_6739_u64;
    let mut random = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..2_000 {
        let finished = random() % 2_000;
        let rows: Vec<_> = (0..random() % 40)
            .map(|id| {
                let state = [Open, Running, Done][(random() % 3) as usize];
                let weight = (random() as u32).max(1);
                let steps = (random() % 11) as u8;
                row(&format!("row-{id}"), weight, steps, state)
            })
            .collect();
        let progress = percent(finished, &rows);
        assert!(progress <= 100, "{progress}%");
        if finished != 0 {
            assert!(percent(finished, &rows) >= percent(finished - 1, &rows));
        }
    }
}
