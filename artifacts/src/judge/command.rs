use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use oxidepm_adapter_ledger::check_id;
use oxidepm_adapter_ledger::journal::hash;
use oxidepm_adapter_proto::messages::ActorView;
use serde_json::json;

use crate::manifest::{hash_file, required_entries_match, Arguments, ResultPage};
use crate::protect::{require_human, usage, Reply};
use crate::store::now_ms;

use super::history::{Entry, History};
use super::rules::MAX_RULES_BYTES;
use super::{
    evaluate, normalize_path, token, FileFacts, FileProblem, InputError, JudgeRules, Judgement,
    ManifestCheck, ReasonCode, RunResult, Verdict, MAX_RESULT_BYTES,
};

const HELP: &str =
    "Usage: oxidepm artifacts judge RESULT.json --rules judge.toml [--root NAME] [--dry-run]\n\
    oxidepm artifacts judge history [--suite S] [--after N]\n\
    oxidepm artifacts judge verify\n";

pub(crate) fn execute(
    state: &Path,
    cwd: &Path,
    actor: &ActorView,
    dry_run: bool,
    args: &[&str],
) -> io::Result<Reply> {
    match args {
        [] | ["help" | "-h" | "--help"] => Ok(Reply::ok(HELP.into(), json!({"usage": HELP}))),
        ["history", rest @ ..] => history(state, rest),
        ["verify"] => {
            let history = History::open(state, false, None, |_| Ok(()))?;
            let (sequence, sha256) = history.head();
            Ok(Reply::ok(
                format!("Verified {sequence} judgements.\n"),
                json!({"verified": true, "records": sequence, "judgement_sha256": sha256}),
            ))
        }
        ["verify", ..] => Err(usage("judge verify takes no arguments")),
        _ => {
            let args = Arguments::parse(args, &["--rules"], &["--dry-run"])?;
            let [result_path] = args.paths.as_slice() else {
                return Err(usage(HELP));
            };
            let result_path = normalize_path(result_path)?;
            let rules_path = normalize_path(args.value("--rules").ok_or_else(|| usage(HELP))?)?;
            let root = args.value("--root");
            if let Some(root) = root {
                check_id(root)?;
            }
            if !cwd.is_absolute() {
                return Err(usage("the working directory must be absolute"));
            }
            let dry_run = dry_run || args.flag("--dry-run");
            if !dry_run {
                require_human(actor, "record a judgement")?;
            }
            Ok(judge(
                state,
                cwd,
                root,
                dry_run,
                Inputs {
                    result_path,
                    rules_path,
                },
                now_ms,
            ))
        }
    }
}

struct Inputs {
    result_path: String,
    rules_path: String,
}

fn judge(
    state: &Path,
    cwd: &Path,
    root: Option<&str>,
    dry_run: bool,
    inputs: Inputs,
    clock: impl FnOnce() -> u64,
) -> Reply {
    let working_dir = cwd
        .canonicalize()
        .and_then(|cwd| hash_file::open_root(&cwd));
    let working_dir = working_dir.as_ref().ok();
    let (result, result_sha256) = load(
        working_dir,
        &inputs.result_path,
        MAX_RESULT_BYTES,
        RunResult::parse,
        InputReasons {
            unreadable: ReasonCode::UnreadableResult,
            too_large: ReasonCode::ResultTooLarge,
            invalid: ReasonCode::InvalidResult,
        },
    );
    let (rules, rules_sha256) = load(
        working_dir,
        &inputs.rules_path,
        MAX_RULES_BYTES,
        JudgeRules::parse,
        InputReasons {
            unreadable: ReasonCode::UnreadableRules,
            too_large: ReasonCode::RulesTooLarge,
            invalid: ReasonCode::InvalidRules,
        },
    );
    let suite = result
        .as_ref()
        .ok()
        .map(|result| result.suite.as_str())
        .or_else(|| rules.as_ref().ok().map(|rules| rules.suite.as_str()));
    let history = match History::open(state, !dry_run, suite, |_| Ok(())) {
        Ok(history) => history,
        Err(_) => return unavailable(),
    };
    let mut facts = LocalFacts {
        state,
        cwd,
        working_dir,
        root,
    };
    let judgement = match (&result, &rules) {
        (Ok(result), Ok(rules)) => evaluate(result, rules, history.last_pass, &mut facts),
        (Err(reason), _) | (_, Err(reason)) => {
            Judgement::stop(Verdict::Inconclusive, *reason, None)
        }
    };
    let record = if dry_run {
        None
    } else {
        match history.append(|sequence, previous_sha256| Entry {
            sequence,
            previous_sha256,
            suite: suite.map(str::to_owned),
            result_sha256,
            rules_sha256,
            verdict: judgement.verdict,
            reasons: judgement.reasons.clone(),
            proof_class: judgement.proof_class,
            tests: result.as_ref().ok().map(|result| (&result.tests).into()),
            at: clock(),
        }) {
            Ok(record) => Some((record.entry.sequence, record.sha256)),
            Err(_) => return unavailable(),
        }
    };
    judgement_reply(judgement, record)
}

fn unavailable() -> Reply {
    judgement_reply(
        Judgement::stop(
            Verdict::Inconclusive,
            ReasonCode::JudgementHistoryUnavailable,
            None,
        ),
        None,
    )
}

fn judgement_reply(judgement: Judgement, record: Option<(u64, String)>) -> Reply {
    let exit_code = match judgement.verdict {
        Verdict::Pass => 0,
        Verdict::Fail => 1,
        Verdict::Inconclusive => 5,
    };
    let evidence_ids: Vec<_> = record.iter().map(|(sequence, _)| *sequence).collect();
    let data = json!({
        "verdict": judgement.verdict,
        "reasons": judgement.reasons,
        "proof_class": judgement.proof_class,
        "evidence_ids": evidence_ids,
        "judgement_sha256": record.map(|(_, digest)| digest),
    });
    Reply {
        exit_code,
        text: format!("{data}\n"),
        data,
    }
}

fn history(state: &Path, args: &[&str]) -> io::Result<Reply> {
    const PAGE_SIZE: usize = 100;
    let args = Arguments::parse(args, &["--after", "--suite"], &[])?;
    args.no_paths("judge history")?;
    if args.value("--root").is_some() {
        return Err(usage("judge history does not take --root"));
    }
    let suite = args.value("--suite");
    if let Some(suite) = suite {
        token(suite, "suite", 64)?;
    }
    let after = args.value("--after").map_or(Ok(0), |value| {
        value
            .parse::<u64>()
            .map_err(|_| usage("--after must be a sequence number"))
    })?;
    let mut page = ResultPage::default();
    let mut next_after = None;
    let mut last_shown = None;
    History::open(state, false, None, |record| {
        let entry = &record.entry;
        if entry.sequence > after
            && suite.is_none_or(|suite| entry.suite.as_deref() == Some(suite))
            && next_after.is_none()
        {
            if page.items.len() < PAGE_SIZE && page.push(serde_json::to_value(record)?) {
                last_shown = Some(entry.sequence);
            } else {
                next_after = last_shown;
            }
        }
        Ok(())
    })?;
    let mut text = String::new();
    for record in &page.items {
        text.push_str(&record.to_string());
        text.push('\n');
    }
    if let Some(next) = next_after {
        text.push_str(&format!("Continue with --after {next}.\n"));
    }
    Ok(Reply::ok(
        text,
        json!({"records": page.items, "next_after": next_after}),
    ))
}

#[derive(Clone, Copy)]
struct InputReasons {
    unreadable: ReasonCode,
    too_large: ReasonCode,
    invalid: ReasonCode,
}

fn load<T>(
    root: Option<&File>,
    path: &str,
    limit: usize,
    parse: impl FnOnce(&[u8]) -> Result<T, InputError>,
    reasons: InputReasons,
) -> (Result<T, ReasonCode>, Option<String>) {
    match read_input(root, path, limit, reasons) {
        Ok(bytes) => {
            let parsed = parse(&bytes).map_err(|error| match error {
                InputError::Invalid => reasons.invalid,
                InputError::TooLarge => reasons.too_large,
            });
            (parsed, Some(hash(&bytes)))
        }
        Err(reason) => (Err(reason), None),
    }
}

fn read_input(
    root: Option<&File>,
    path: &str,
    limit: usize,
    reasons: InputReasons,
) -> Result<Vec<u8>, ReasonCode> {
    let root = root.ok_or(reasons.unreadable)?;
    let (file, before) = hash_file::open_regular(root, path).map_err(|_| reasons.unreadable)?;
    if before.len() > limit as u64 {
        return Err(reasons.too_large);
    }
    let mut bytes = Vec::new();
    (&file)
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| reasons.unreadable)?;
    if bytes.len() > limit {
        return Err(reasons.too_large);
    }
    let after = file.metadata().map_err(|_| reasons.unreadable)?;
    if before.len() != bytes.len() as u64
        || after.len() != before.len()
        || hash_file::timestamps(&before) != hash_file::timestamps(&after)
    {
        return Err(reasons.unreadable);
    }
    Ok(bytes)
}

struct LocalFacts<'a> {
    state: &'a Path,
    cwd: &'a Path,
    working_dir: Option<&'a File>,
    root: Option<&'a str>,
}

impl FileFacts for LocalFacts<'_> {
    fn results_mtime(&mut self, path: &str) -> Result<i128, FileProblem> {
        let root = self.working_dir.ok_or(FileProblem::Unreadable)?;
        let (_, metadata) =
            hash_file::open_regular(root, path).map_err(|failure| match failure {
                hash_file::Failure::Missing => FileProblem::Missing,
                hash_file::Failure::NotRegular => FileProblem::NotRegular,
                _ => FileProblem::Unreadable,
            })?;
        Ok(i128::from(metadata.mtime()) * 1000 + i128::from(metadata.mtime_nsec()) / 1_000_000)
    }

    fn manifest_entries(&mut self, paths: &[String]) -> ManifestCheck {
        let Some(root) = self.root else {
            return ManifestCheck::RootRequired;
        };
        required_entries_match(self.state, self.cwd, root, paths)
            .unwrap_or(ManifestCheck::Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::DirBuilderExt;

    #[test]
    fn records_the_time_from_the_clock() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
        let cwd = tempfile::tempdir().unwrap();
        fs::write(
            cwd.path().join("result.json"),
            include_bytes!("../../tests/fixtures/judge/run-result.json"),
        )
        .unwrap();
        fs::write(
            cwd.path().join("rules.toml"),
            include_bytes!("../../tests/fixtures/judge/judge.toml"),
        )
        .unwrap();
        fs::create_dir(cwd.path().join("out")).unwrap();
        fs::write(cwd.path().join("out/results.xml"), "").unwrap();

        let reply = judge(
            &state,
            cwd.path(),
            None,
            false,
            Inputs {
                result_path: "result.json".into(),
                rules_path: "rules.toml".into(),
            },
            || 123_456,
        );
        assert_eq!(reply.exit_code, 0, "{}", reply.text);
        let reply = history(&state, &[]).unwrap();
        assert_eq!(reply.data["records"][0]["entry"]["at"], 123_456);
    }
}
