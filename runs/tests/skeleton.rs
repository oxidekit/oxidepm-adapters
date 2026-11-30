use std::io;

use oxidepm_adapter_runs::caps::{CapKind, Caps, Ended};
use oxidepm_adapter_runs::record::{Identity, State, Store};
use oxidepm_adapter_runs::skeleton::{
    execute, lock_campaign, valid_campaign, Outcome, Phases, Request, RunError, Verdict,
};
use serde_json::Value;

struct Script {
    refuse: Option<&'static str>,
    ended: Ended,
    rolls_back: bool,
    calls: Vec<&'static str>,
}

impl Script {
    fn new(ended: Ended) -> Script {
        Script {
            refuse: None,
            ended,
            rolls_back: false,
            calls: vec![],
        }
    }
}

impl Phases for Script {
    fn preflight(&mut self, _: &Identity) -> Result<(), String> {
        self.calls.push("preflight");
        self.refuse.map_or(Ok(()), |why| Err(why.into()))
    }
    fn run(&mut self, _: &Identity) -> io::Result<Outcome> {
        self.calls.push("run");
        Ok(Outcome {
            ended: self.ended,
            detail: Value::Null,
        })
    }
    fn judge(&mut self, _: &Identity, outcome: &Outcome) -> Verdict {
        self.calls.push("judge");
        match outcome.ended {
            Ended::Exited(0) => Verdict::Pass,
            _ => Verdict::Fail("bad".into()),
        }
    }
    fn rollback(&mut self, _: &Identity, _: &str) -> io::Result<bool> {
        self.calls.push("rollback");
        Ok(self.rolls_back)
    }
}

fn request(campaign: &str) -> Request {
    Request {
        verb: "noop".into(),
        campaign: campaign.into(),
        scope_hash: "0".repeat(64),
        source_id: None,
        tree_hash: None,
        caps: Caps::new(Some(5), None).unwrap(),
    }
}

fn states(store: &Store) -> Vec<State> {
    store.records().unwrap().iter().map(|r| r.state).collect()
}

#[test]
fn a_passing_run_goes_through_every_phase_and_is_recorded() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path()).unwrap();
    let mut phases = Script::new(Ended::Exited(0));
    let last = execute(&store, request("soak"), &mut phases).unwrap();
    assert_eq!(last.state, State::Passed);
    assert_eq!(phases.calls, ["preflight", "run", "judge"]);
    assert_eq!(
        states(&store),
        [
            State::Preflight,
            State::Running,
            State::Judging,
            State::Passed
        ]
    );
    assert_eq!(store.runs(None).unwrap().len(), 1);
}

#[test]
fn a_refused_preflight_starts_nothing() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path()).unwrap();
    let mut phases = Script::new(Ended::Exited(0));
    phases.refuse = Some("work tree is dirty");
    let last = execute(&store, request("soak"), &mut phases).unwrap();
    assert_eq!(last.state, State::Refused);
    assert_eq!(last.detail["reason"], "work tree is dirty");
    assert_eq!(phases.calls, ["preflight"]);
}

#[test]
fn a_failed_judgement_rolls_back_when_the_verb_can() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path()).unwrap();
    let mut phases = Script::new(Ended::Exited(1));
    let last = execute(&store, request("soak"), &mut phases).unwrap();
    assert_eq!(last.state, State::Failed);
    assert_eq!(last.detail["reason"], "bad");

    let mut phases = Script::new(Ended::Exited(1));
    phases.rolls_back = true;
    let last = execute(&store, request("soak"), &mut phases).unwrap();
    assert_eq!(last.state, State::RolledBack);
    assert_eq!(last.detail["rolled_back_from"], "failed");
}

#[test]
fn a_capped_run_skips_the_judge_and_is_recorded_as_capped() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path()).unwrap();
    let mut phases = Script::new(Ended::Capped(CapKind::Wall));
    let last = execute(&store, request("soak"), &mut phases).unwrap();
    assert_eq!(last.state, State::Capped);
    assert_eq!(last.detail["reason"], "wall cap reached");
    assert!(!phases.calls.contains(&"judge"));
}

#[test]
fn a_second_run_of_an_active_campaign_is_refused_and_recorded() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path()).unwrap();
    let held = lock_campaign(&store, "soak").unwrap().expect("free");
    let mut phases = Script::new(Ended::Exited(0));
    match execute(&store, request("soak"), &mut phases) {
        Err(RunError::Busy(record)) => assert_eq!(record.state, State::Refused),
        other => panic!("expected a busy refusal, got {other:?}"),
    }
    assert!(phases.calls.is_empty());
    // another campaign is not held up
    assert!(execute(&store, request("fuzz"), &mut Script::new(Ended::Exited(0))).is_ok());
    drop(held);
    let last = execute(&store, request("soak"), &mut Script::new(Ended::Exited(0))).unwrap();
    assert_eq!(last.state, State::Passed);
}

#[test]
fn campaign_names_are_plain() {
    for good in ["soak", "nightly-1", "a_b", "9lives"] {
        assert!(valid_campaign(good), "{good}");
    }
    for bad in ["", "-x", "../x", "Soak", "a b", "a/b", &"a".repeat(65)] {
        assert!(!valid_campaign(bad), "{bad}");
    }
}
