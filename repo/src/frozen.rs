use serde::Serialize;

use crate::config::Repo;
use crate::git::{nul_fields, Repository};
use crate::glob_matches;

#[derive(Serialize)]
pub(crate) struct Verdict<'a> {
    schema: u8,
    pub ok: bool,
    violations: Vec<Violation<'a>>,
    checked: usize,
    range: &'a str,
}

#[derive(Serialize)]
struct Violation<'a> {
    path: String,
    rule: &'a str,
}

pub(crate) fn split_range(range: &str) -> Result<(&str, &str), String> {
    let (start, end) = range
        .split_once("..")
        .ok_or("range must have the form A..B")?;
    if start.is_empty()
        || end.is_empty()
        || start.ends_with('.')
        || end.starts_with('.')
        || end.contains("..")
    {
        return Err("range must have two endpoints in the form A..B".into());
    }
    Ok((start, end))
}

pub(crate) fn check<'a>(
    repository: &Repository<'_>,
    config: &'a Repo,
    range: &'a str,
) -> Result<Verdict<'a>, String> {
    let (start, end) = split_range(range)?;
    let start = repository.commit(start)?;
    let end = repository.commit(end)?;
    let output = repository.run(
        "diff",
        [
            "--name-only",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=none",
            &start,
            &end,
            "--",
        ],
        &[],
    )?;
    let mut checked = 0;
    let mut violations = Vec::new();
    for path in nul_fields(&output)? {
        checked += 1;
        if let Some(rule) = config.frozen.iter().find(|rule| glob_matches(rule, path)) {
            violations.push(Violation {
                path: path.into(),
                rule,
            });
        }
    }
    Ok(Verdict {
        schema: 1,
        ok: violations.is_empty(),
        violations,
        checked,
        range,
    })
}
