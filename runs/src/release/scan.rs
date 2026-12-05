use std::fmt::Write;
use std::io;

use regex::RegexSet;
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::checks::Check;
use super::git::{Entry, Git, Kind, Tree};
use super::spec::{PatternError, Scan};
use super::{check_time, CheckId};

const MAX_FILE: u64 = 2 * 1024 * 1024;
const MAX_PASS_BYTES: u64 = 64 * 1024 * 1024;
const MAX_HITS: usize = 200;
const MAX_PATH: usize = 180;

#[derive(Default, Serialize)]
struct Coverage {
    paths: usize,
    scanned: usize,
    bytes_read: u64,
    binary: usize,
    oversize: usize,
    non_regular: usize,
    submodules: usize,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
enum Source {
    Tree,
    Diff,
}

#[derive(Serialize)]
struct Hit {
    source: Source,
    path: String,
    line: usize,
    pattern_index: usize,
}

#[derive(Default, Serialize)]
pub(super) struct Report {
    tree: Coverage,
    diff: Option<Coverage>,
    hits: Vec<Hit>,
    hits_truncated: bool,
    complete: bool,
}

impl Report {
    pub fn note(&self, text: &mut String) {
        let coverage = |text: &mut String, label, coverage: &Coverage| {
            let _ = writeln!(
                text,
                "{label} coverage: {} of {} paths scanned, {} binary, {} oversized, {} non-regular, {} submodules",
                coverage.scanned, coverage.paths, coverage.binary, coverage.oversize,
                coverage.non_regular, coverage.submodules,
            );
        };
        coverage(text, "tree", &self.tree);
        if let Some(diff) = &self.diff {
            coverage(text, "diff", diff);
        }
        for hit in &self.hits {
            let prefix = match hit.source {
                Source::Tree => "",
                Source::Diff => "diff:",
            };
            let _ = writeln!(
                text,
                "{prefix}{}:{}:{}",
                hit.path, hit.line, hit.pattern_index
            );
        }
        if self.hits_truncated {
            text.push_str("additional scan hits were omitted\n");
        }
        if !self.complete {
            text.push_str("mandatory scan coverage is incomplete\n");
        }
    }
}

pub(super) fn check(git: &Git<'_>, scan: &Scan, tree: Option<&Tree>) -> (Check, Report) {
    let mut report = Report {
        diff: scan.since_tag.as_ref().map(|_| Coverage::default()),
        ..Report::default()
    };
    let patterns = match &scan.patterns {
        Ok(patterns) => patterns,
        Err(error) => {
            let reason = match error {
                PatternError::Missing => "the required scan pattern file is missing or empty",
                PatternError::Invalid => "the required scan pattern file is invalid",
            };
            return (Check::fail(CheckId::Scan, error.code(), reason), report);
        }
    };
    let mut scanner = Scanner {
        git,
        patterns,
        hits: &mut report.hits,
        truncated: &mut report.hits_truncated,
    };
    let scanned = (|| {
        let tree = tree.ok_or_else(|| io::Error::other("no Git tree to scan"))?;
        scanner.tree(tree, &mut report.tree)?;
        if let (Some(tag), Some(coverage)) = (&scan.since_tag, &mut report.diff) {
            let base = git.tag_entries(tag)?;
            scanner.diff(&base, tree, coverage)?;
        }
        Ok::<_, io::Error>(())
    })();
    report.complete = scanned.is_ok() && report.tree.submodules == 0;
    let check = if !report.complete {
        Check::fail(
            CheckId::Scan,
            "scan_incomplete",
            "could not complete the mandatory scan within its coverage limits",
        )
    } else if !report.hits.is_empty() {
        Check::fail(CheckId::Scan, "scan_hits", "the scan found matching lines")
    } else {
        Check::pass(CheckId::Scan, "the scan found no matches in eligible text")
    };
    (check, report)
}

struct Scanner<'a, 'g> {
    git: &'a Git<'g>,
    patterns: &'a RegexSet,
    hits: &'a mut Vec<Hit>,
    truncated: &'a mut bool,
}

impl Scanner<'_, '_> {
    fn tree(&mut self, tree: &Tree, coverage: &mut Coverage) -> io::Result<()> {
        coverage.paths = tree.len();
        for (path, entry) in tree {
            check_time(self.git.started)?;
            if let Some(text) = self.read(entry, coverage)? {
                coverage.scanned += 1;
                self.scan_lines(Source::Tree, path, &text)?;
            }
        }
        Ok(())
    }

    fn diff(&mut self, base: &Tree, tree: &Tree, coverage: &mut Coverage) -> io::Result<()> {
        let changes = tree.iter().filter_map(|(path, entry)| {
            let old = base.get(path);
            let same = old.is_some_and(|old| old.oid == entry.oid && old.kind == entry.kind);
            (!same).then_some((path, entry, old))
        });
        coverage.paths = changes.clone().count();
        for (path, entry, old) in changes {
            check_time(self.git.started)?;
            let Some(text) = self.read(entry, coverage)? else {
                continue;
            };
            if let Some(old) = old.filter(|entry| entry.kind == Kind::File) {
                if self.read(old, coverage)?.is_none() {
                    continue;
                }
                let patch = self.git.diff(&old.oid, &entry.oid)?;
                charge(coverage, patch.len() as u64)?;
                let patch = std::str::from_utf8(&patch).map_err(io::Error::other)?;
                let location = safe_path(path, self.patterns);
                added_lines(patch, |line, content| {
                    self.line(Source::Diff, &location, line, content)
                })?;
            } else {
                self.scan_lines(Source::Diff, path, &text)?;
            }
            coverage.scanned += 1;
        }
        Ok(())
    }

    fn read(&self, entry: &Entry, coverage: &mut Coverage) -> io::Result<Option<String>> {
        if entry.kind == Kind::Gitlink {
            coverage.submodules += 1;
            return Ok(None);
        }
        if entry.kind != Kind::File {
            coverage.non_regular += 1;
            return Ok(None);
        }
        if entry.size > MAX_FILE {
            coverage.oversize += 1;
            return Ok(None);
        }
        charge(coverage, entry.size)?;
        let bytes = self.git.blob(entry)?;
        match String::from_utf8(bytes) {
            Ok(text) if !text.contains('\0') => Ok(Some(text)),
            _ => {
                coverage.binary += 1;
                Ok(None)
            }
        }
    }

    fn scan_lines(&mut self, source: Source, path: &[u8], text: &str) -> io::Result<()> {
        let path = safe_path(path, self.patterns);
        for (line, content) in text.lines().enumerate() {
            self.line(source, &path, line + 1, content)?;
        }
        Ok(())
    }

    fn line(&mut self, source: Source, path: &str, line: usize, content: &str) -> io::Result<()> {
        if line % 1024 == 1 {
            check_time(self.git.started)?;
        }
        for index in self.patterns.matches(content) {
            if self.hits.len() == MAX_HITS {
                *self.truncated = true;
                break;
            }
            self.hits.push(Hit {
                source,
                path: path.into(),
                line,
                pattern_index: index + 1,
            });
        }
        Ok(())
    }
}

fn charge(coverage: &mut Coverage, bytes: u64) -> io::Result<()> {
    if coverage.bytes_read + bytes > MAX_PASS_BYTES {
        return Err(io::Error::other("scan reached its byte limit"));
    }
    coverage.bytes_read += bytes;
    Ok(())
}

fn safe_path(path: &[u8], patterns: &RegexSet) -> String {
    let text = String::from_utf8_lossy(path);
    if patterns.is_match(&text) || text.split('/').any(|part| patterns.is_match(part)) {
        return "<redacted>".into();
    }
    let mut safe = String::new();
    for byte in path {
        if byte.is_ascii_alphanumeric() || b"/._- ".contains(byte) {
            safe.push(char::from(*byte));
        } else {
            let _ = write!(safe, "%{byte:02X}");
        }
        if safe.len() >= MAX_PATH - 20 {
            let suffix = format!("{:x}", Sha256::digest(path));
            safe.push_str("...");
            safe.push_str(&suffix[..12]);
            break;
        }
    }
    safe
}

fn added_lines(patch: &str, mut add: impl FnMut(usize, &str) -> io::Result<()>) -> io::Result<()> {
    let invalid = || io::Error::other("Git returned an invalid patch");
    // An empty patch means the blob content did not change.
    if patch.is_empty() {
        return Ok(());
    }
    let mut lines = patch.lines();
    if !lines
        .next()
        .is_some_and(|line| line.starts_with("diff --git "))
        || !lines.next().is_some_and(|line| line.starts_with("index "))
        || !lines.next().is_some_and(|line| line.starts_with("--- "))
        || !lines.next().is_some_and(|line| line.starts_with("+++ "))
    {
        return Err(invalid());
    }
    let mut hunks = 0;
    let (mut old, mut new, mut line_number) = (0usize, 0usize, 0usize);
    for line in lines {
        if line.starts_with("@@ ") {
            if old != 0 || new != 0 {
                return Err(invalid());
            }
            let header: Vec<_> = line.split_ascii_whitespace().take(4).collect();
            let ["@@", before, after, "@@"] = header.as_slice() else {
                return Err(invalid());
            };
            (_, old) = range(before, '-').ok_or_else(invalid)?;
            (line_number, new) = range(after, '+').ok_or_else(invalid)?;
            hunks += 1;
        } else if line == "\\ No newline at end of file" {
            continue;
        } else if let Some(text) = line.strip_prefix('+') {
            new = new.checked_sub(1).ok_or_else(invalid)?;
            add(line_number, text)?;
            line_number += 1;
        } else if line.starts_with('-') {
            old = old.checked_sub(1).ok_or_else(invalid)?;
        } else if line.starts_with(' ') {
            old = old.checked_sub(1).ok_or_else(invalid)?;
            new = new.checked_sub(1).ok_or_else(invalid)?;
            line_number += 1;
        } else {
            return Err(invalid());
        }
    }
    if hunks == 0 || old != 0 || new != 0 {
        return Err(invalid());
    }
    Ok(())
}

fn range(value: &str, prefix: char) -> Option<(usize, usize)> {
    let value = value.strip_prefix(prefix)?;
    let (start, count) = value.split_once(',').unwrap_or((value, "1"));
    let (start, count) = (start.parse::<usize>().ok()?, count.parse::<usize>().ok()?);
    start.checked_add(count)?;
    (start != 0 || count == 0).then_some((start, count))
}
