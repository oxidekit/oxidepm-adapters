use serde::Serialize;

use crate::config::Repo;
use crate::git::{as_text, is_oid, nul_fields, Repository, OUTPUT_CAP};
use crate::glob_matches;

const BLOB_CAP: usize = 2 * 1024 * 1024;

#[derive(Serialize)]
pub(crate) struct Verdict<'a> {
    schema: u8,
    pub ok: bool,
    rules: Vec<Rule<'a>>,
    total_lines: u64,
    total_max_lines: Option<u64>,
    total_over: bool,
    binary_files: Vec<&'a str>,
    oversized_files: Vec<&'a str>,
}

#[derive(Serialize)]
struct Rule<'a> {
    glob: &'a str,
    max_lines: u64,
    lines: u64,
    over: bool,
}

struct Blob<'a> {
    oid: &'a str,
    size: usize,
    path: &'a str,
}

pub(crate) fn check(
    repository: &Repository<'_>,
    config: &Repo,
    revision: &str,
) -> Result<serde_json::Value, String> {
    let revision = repository.commit(revision)?;
    let listing = repository.run("ls-tree", ["-r", "-l", "-z", &revision], &[])?;
    let mut blobs = Vec::new();
    let mut report = Verdict {
        schema: 1,
        ok: true,
        rules: config
            .ceilings
            .iter()
            .map(|rule| Rule {
                glob: &rule.glob,
                max_lines: rule.max_lines,
                lines: 0,
                over: false,
            })
            .collect(),
        total_lines: 0,
        total_max_lines: config.total_max_lines,
        total_over: false,
        binary_files: Vec::new(),
        oversized_files: Vec::new(),
    };
    for entry in nul_fields(&listing)? {
        if let Some(blob) = parse_entry(entry)? {
            if blob.size > BLOB_CAP {
                report.oversized_files.push(blob.path);
            } else {
                blobs.push(blob);
            }
        }
    }

    let mut remaining = blobs.as_slice();
    while !remaining.is_empty() {
        let mut available = OUTPUT_CAP - 8192;
        let count = remaining
            .iter()
            .take_while(|blob| {
                // Leave space for the object ID, type, size, and framing newlines.
                available.checked_sub(blob.size + 100).is_some_and(|left| {
                    available = left;
                    true
                })
            })
            .count();
        let (batch, rest) = remaining.split_at(count);
        count_batch(repository, batch, &mut report)?;
        remaining = rest;
    }
    for rule in &mut report.rules {
        rule.over = rule.lines > rule.max_lines;
    }
    report.total_over = report
        .total_max_lines
        .is_some_and(|max| report.total_lines > max);
    report.ok = report.oversized_files.is_empty()
        && !report.total_over
        && report.rules.iter().all(|r| !r.over);
    serde_json::to_value(report).map_err(|e| e.to_string())
}

fn parse_entry(entry: &str) -> Result<Option<Blob<'_>>, String> {
    let (header, path) = entry.split_once('\t').ok_or("invalid Git tree entry")?;
    let mut fields = header.split_ascii_whitespace();
    let (_, kind, oid, size) = (fields.next(), fields.next(), fields.next(), fields.next());
    match (kind, oid, size) {
        (Some("blob"), Some(oid), Some(size)) if is_oid(oid) => {
            let size = size.parse().map_err(|_| "invalid Git blob size")?;
            Ok(Some(Blob { oid, size, path }))
        }
        (Some("commit"), Some(oid), Some("-")) if is_oid(oid) => Ok(None),
        _ => Err("invalid Git tree entry".into()),
    }
}

fn count_batch<'a>(
    repository: &Repository<'_>,
    batch: &[Blob<'a>],
    report: &mut Verdict<'a>,
) -> Result<(), String> {
    let mut input = Vec::new();
    for blob in batch {
        input.extend_from_slice(blob.oid.as_bytes());
        input.push(b'\n');
    }
    let output = repository.run("cat-file", ["--batch"], &input)?;
    let mut rest = output.as_slice();
    for blob in batch {
        let header_len = rest
            .iter()
            .position(|b| *b == b'\n')
            .ok_or("invalid Git blob header")?;
        let (header, body) = rest.split_at(header_len);
        let expected = format!("{} blob {}", blob.oid, blob.size);
        if as_text(header)? != expected {
            return Err("Git blob differs from its tree entry".into());
        }
        let (data, tail) = body[1..]
            .split_at_checked(blob.size)
            .ok_or("truncated Git blob")?;
        rest = tail.strip_prefix(b"\n").ok_or("unterminated Git blob")?;
        if data.contains(&0) {
            report.binary_files.push(blob.path);
            continue;
        }
        let lines = data.iter().filter(|b| **b == b'\n').count() as u64
            + u64::from(data.last().is_some_and(|b| *b != b'\n'));
        report.total_lines += lines;
        if let Some(rule) = report
            .rules
            .iter_mut()
            .find(|rule| glob_matches(rule.glob, blob.path))
        {
            rule.lines += lines;
        }
    }
    if !rest.is_empty() {
        return Err("unexpected data after Git blob batch".into());
    }
    Ok(())
}
