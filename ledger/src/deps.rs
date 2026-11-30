//! Dependencies between rows: cycle detection and the stage-close check.

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use crate::files::invalid;
use crate::{Row, RowState, Snapshot};

/// Reject a row set whose `depends_on` links form a cycle. `replacing` is a row about to
/// replace (or join) the stored row with the same ID. Dependencies on unknown rows are not
/// edges here because a row may be added before the row it depends on.
pub(crate) fn check_acyclic(
    rows: &BTreeMap<String, Row>,
    replacing: Option<&Row>,
) -> io::Result<()> {
    let mut graph: BTreeMap<&str, &Vec<String>> = rows
        .iter()
        .map(|(id, row)| (id.as_str(), &row.depends_on))
        .collect();
    if let Some(row) = replacing {
        graph.insert(row.id.as_str(), &row.depends_on);
    }
    find_cycle(&graph)
}

pub(crate) fn find_cycle(graph: &BTreeMap<&str, &Vec<String>>) -> io::Result<()> {
    let mut waiting: BTreeMap<&str, usize> = graph
        .iter()
        .map(|(id, deps)| {
            let known: BTreeSet<&str> = deps
                .iter()
                .map(String::as_str)
                .filter(|dep| graph.contains_key(dep))
                .collect();
            (*id, known.len())
        })
        .collect();
    let mut ready: Vec<&str> = waiting
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(id, _)| *id)
        .collect();
    while let Some(done) = ready.pop() {
        waiting.remove(done);
        for (id, deps) in graph {
            if deps.iter().any(|dep| dep == done) {
                if let Some(count) = waiting.get_mut(id) {
                    *count -= 1;
                    if *count == 0 {
                        ready.push(id);
                    }
                }
            }
        }
    }
    match waiting.keys().next() {
        Some(id) => Err(invalid(format!("dependency cycle involving row {id:?}"))),
        None => Ok(()),
    }
}

/// A stage cannot close while a row in it depends on a row that is not done.
pub(crate) fn check_stage_closable(snapshot: &Snapshot, stage: &str) -> io::Result<()> {
    for row in snapshot.rows.values().filter(|row| row.stage == stage) {
        for dependency in &row.depends_on {
            match snapshot.rows.get(dependency) {
                Some(found) if found.state == RowState::Done => {}
                Some(_) => {
                    return Err(invalid(format!(
                        "the stage cannot close: row {:?} depends on open row {dependency:?}",
                        row.id
                    )))
                }
                None => {
                    return Err(invalid(format!(
                        "the stage cannot close: row {:?} depends on unknown row {dependency:?}",
                        row.id
                    )))
                }
            }
        }
    }
    Ok(())
}
