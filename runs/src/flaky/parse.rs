//! Bound the bytes and test names read from one test command.

use std::collections::{btree_map::Entry, BTreeMap};
use std::io::{self, BufRead, BufReader, Read};

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::line_judge::{bounded_pattern, MAX_LINE_BYTES, MAX_SCAN_BYTES};
use crate::summary::clean_text;
use crate::verbs::usage;

pub(super) const MAX_TESTS: usize = 20_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestResult {
    Ignored,
    Pass,
    Fail,
}

#[derive(Debug)]
pub enum Parser {
    Cargo,
    Tap,
    Regex(Regex),
}

#[derive(Debug, Default)]
pub struct Parsed {
    pub tests: BTreeMap<String, TestResult>,
    pub limited: bool,
}

impl Parser {
    pub fn new(format: &str, pattern: Option<&str>) -> io::Result<Self> {
        match (format, pattern) {
            ("cargo", None) => Ok(Self::Cargo),
            ("tap", None) => Ok(Self::Tap),
            ("regex", Some(pattern)) => {
                let regex = bounded_pattern(pattern)?;
                let names: Vec<_> = regex.capture_names().flatten().collect();
                if !names.contains(&"name") || !names.contains(&"status") {
                    return Err(usage("--line-regex needs named groups 'name' and 'status'"));
                }
                Ok(Self::Regex(regex))
            }
            _ => Err(usage(
                "--format must be cargo, tap or regex and regex requires --line-regex",
            )),
        }
    }

    pub fn read(&self, input: impl Read) -> io::Result<Parsed> {
        let mut reader = BufReader::new(input.take(MAX_SCAN_BYTES + 1));
        let mut result = Parsed::default();
        let mut line = Vec::new();
        loop {
            line.clear();
            let len = (&mut reader)
                .take(MAX_LINE_BYTES + 1)
                .read_until(b'\n', &mut line)? as u64;
            if len == 0 {
                break;
            }
            if len > MAX_LINE_BYTES {
                if line.last() != Some(&b'\n') {
                    reader.skip_until(b'\n')?;
                }
                continue;
            }
            let text = String::from_utf8_lossy(&line);
            if let Some((name, state)) = self.parse(text.trim_end_matches(['\r', '\n'])) {
                let at_limit = result.tests.len() == MAX_TESTS;
                match result.tests.entry(name) {
                    Entry::Vacant(entry) if !at_limit => {
                        entry.insert(state);
                    }
                    Entry::Vacant(_) => result.limited = true,
                    Entry::Occupied(mut entry) => *entry.get_mut() = (*entry.get()).max(state),
                }
            }
        }
        result.limited |= reader.into_inner().limit() == 0;
        Ok(result)
    }

    fn parse(&self, line: &str) -> Option<(String, TestResult)> {
        let (name, state) = match self {
            Self::Cargo => cargo(line)?,
            Self::Tap => tap(line)?,
            Self::Regex(regex) => {
                let captures = regex.captures(line)?;
                let status = captures.name("status")?.as_str();
                let passed = ["ok", "pass", "passed"]
                    .iter()
                    .any(|word| status.eq_ignore_ascii_case(word));
                (
                    captures.name("name")?.as_str(),
                    if passed {
                        TestResult::Pass
                    } else {
                        TestResult::Fail
                    },
                )
            }
        };
        let name = clean_text(name.trim());
        let name = name.trim();
        (!name.is_empty()).then(|| (name.to_string(), state))
    }
}

fn cargo(line: &str) -> Option<(&str, TestResult)> {
    let (name, status) = line.strip_prefix("test ")?.rsplit_once(" ... ")?;
    let state = match status {
        "ok" => TestResult::Pass,
        "FAILED" => TestResult::Fail,
        "ignored" => TestResult::Ignored,
        _ => return None,
    };
    Some((name, state))
}

fn tap(line: &str) -> Option<(&str, TestResult)> {
    let (rest, result) = if let Some(rest) = line.strip_prefix("ok ") {
        (rest, TestResult::Pass)
    } else {
        (line.strip_prefix("not ok ")?, TestResult::Fail)
    };
    let (number, name) = rest.split_once(" - ")?;
    (!number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some((name, result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{repeat, Cursor};

    #[test]
    fn cargo_tap_and_regex_extract_clean_names_and_verdicts() {
        let odd = "x\u{0085}y";
        let long = "ü".repeat(240);
        let cases = [
            (
                Parser::Cargo,
                format!("test {odd} ... ok\r\ntest {long} ... FAILED\ntest omitted ... ignored\n"),
            ),
            (
                Parser::Tap,
                format!("TAP version 13\nok 2 - {odd}\nnot ok 3 - {long}\nnot ok - bogus\n"),
            ),
            (
                Parser::new("regex", Some(r"^(?P<name>.*)=(?P<status>[a-zA-Z]+)$")).unwrap(),
                format!("{odd}=pAsSeD\n{long}=broke\nbogus\n"),
            ),
        ];
        for (parser, lines) in cases {
            let results = parser.read(lines.as_bytes()).unwrap();
            assert_eq!(results.tests.get("xy"), Some(&TestResult::Pass));
            assert_eq!(results.tests.get(&"ü".repeat(200)), Some(&TestResult::Fail));
            assert!(!results.tests.contains_key("bogus"));
            if matches!(parser, Parser::Cargo) {
                assert_eq!(results.tests.get("omitted"), Some(&TestResult::Ignored));
            }
        }
        assert!(Parser::new("regex", Some(r"(?P<name>x)=(.*)")).is_err());
    }

    #[test]
    fn skips_oversize_lines_and_uses_linear_regex_matching_on_large_output() {
        let parser = Parser::new("regex", Some(r"^(?P<name>item):(?P<status>OK|(a+)+b)$")).unwrap();
        let input = repeat(b'x')
            .take(50 * 1024 * 1024)
            .chain(Cursor::new(b"\nitem:"))
            .chain(repeat(b'a').take(60 * 1024))
            .chain(Cursor::new(b"\nitem:OK\n"));
        let results = parser.read(input).unwrap();
        assert!(!results.limited);
        assert_eq!(results.tests.len(), 1);
        assert_eq!(results.tests["item"], TestResult::Pass);
    }

    #[test]
    fn bounds_test_names_and_keeps_a_duplicate_failure() {
        let mut lines = String::new();
        use std::fmt::Write;
        for n in 0..MAX_TESTS + 1 {
            writeln!(lines, "test name{n} ... ok").unwrap();
        }
        lines.push_str("test name0 ... FAILED\n");
        let results = Parser::Cargo.read(lines.as_bytes()).unwrap();
        assert_eq!(results.tests.len(), MAX_TESTS);
        assert!(results.limited);
        assert_eq!(results.tests["name0"], TestResult::Fail);
    }
}
