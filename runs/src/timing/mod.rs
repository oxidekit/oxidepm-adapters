//! Compare commands by timing alternating baseline and candidate runs.

pub mod load;
mod local;
mod measure;
mod spec;
pub mod stats;
mod store;
mod verdict;

pub use load::{LoadSource, Sample, SandboxLoad};
pub use measure::{Clock, MonotonicClock, Run, RunOutcome, RunRequest, Runner};
pub use spec::{CommandSpec, Spec};
pub use verdict::{pair, HostMetrics, PairResult, Verdict};

use std::fmt;
use std::io;
use std::path::Path;

use oxidepm_adapter_proto::messages::InvokeParams;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::skeleton::valid_campaign;
use crate::verbs::{usage, Reply};

const USAGE: &str = "usage: runs-timing pair SPEC [--rounds N] | show NAME";

/// The side of the comparison run in a round.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Arm {
    Baseline,
    Candidate,
}

impl fmt::Display for Arm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Baseline => "baseline",
            Self::Candidate => "candidate",
        })
    }
}

pub(crate) fn invoke(state: &Path, call: &InvokeParams) -> io::Result<Reply> {
    let [sub, path, args @ ..] = call.argv.as_slice() else {
        return Err(usage(USAGE));
    };
    if sub == "show" && args.is_empty() {
        if !valid_campaign(path) {
            return Err(usage("invalid timing name"));
        }
        return reply(&store::show(state, path)?);
    }
    if sub != "pair" {
        return Err(usage(USAGE));
    }
    let spec = Spec::load(path, Path::new(&call.cwd))?;
    let spec = match args {
        [] => spec,
        [flag, rounds] if flag == "--rounds" => spec.with_rounds(
            rounds
                .parse()
                .map_err(|_| usage("--rounds needs a whole number"))?,
        )?,
        _ => return Err(usage(USAGE)),
    };
    if !call.dry_run {
        let mut runner = local::LocalRunner::new(state, &spec.name)?;
        let result = pair(
            &spec,
            &mut MonotonicClock::default(),
            &mut SandboxLoad,
            &mut runner,
        );
        store::save(state, &result)?;
        return reply(&result);
    }
    Ok(Reply {
        text: format!(
            "dry run: would alternate baseline and candidate for {} rounds\n",
            spec.rounds
        ),
        exit_code: 0,
        data: json!({
            "dry_run": true,
            "name": spec.name,
            "rounds": spec.rounds,
            "timeout_secs": spec.timeout_secs,
            "settle_secs": spec.settle_secs,
            "max_load": spec.max_load,
            "noise_pct": spec.noise_pct,
            "require_host_metrics": spec.require_host_metrics,
            "baseline": {"program": spec.baseline.argv()[0].to_string_lossy(), "dir": spec.baseline.dir().to_string_lossy()},
            "candidate": {"program": spec.candidate.argv()[0].to_string_lossy(), "dir": spec.candidate.dir().to_string_lossy()},
        }),
    })
}

fn reply(result: &PairResult) -> io::Result<Reply> {
    let mut text = format!("timing {} {}\n", result.name, result.verdict);
    for line in result.reason.iter().chain(&result.notes) {
        text.push_str(line);
        text.push('\n');
    }
    Ok(Reply {
        text,
        exit_code: result.verdict.exit_code(),
        data: serde_json::to_value(result)?,
    })
}
