mod support;

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};

use oxidepm_adapter_runs::line_judge::FailureCode;
use oxidepm_adapter_runs::summary::{Summary, SummaryRowVerdict, SummaryVerdict};
use oxidepm_adapter_runs_matrix::{CellVerdict, Cleanup, Execution, StepExit};
use sha2::{Digest, Sha256};
use support::{add_third_cell, Fault, Fixture, Project, SPEC};

#[test]
fn two_cells_overlap_and_the_grid_and_evidence_keep_spec_order() {
    let fixture = Fixture {
        rendezvous: 2,
        ..Fixture::default()
    };
    let project = Project::new(&add_third_cell(SPEC));
    let report = project.run(Some(&fixture)).unwrap();
    assert_eq!(report.verdict, SummaryVerdict::Pass);
    let ids: Vec<_> = report.cells.iter().map(|cell| cell.id.as_str()).collect();
    assert_eq!(ids, ["linux-x86", "linux-arm", "linux-extra"]);
    assert_eq!(report.cells[0].execution, Some(Execution::Native));
    assert_eq!(report.cells[1].execution, Some(Execution::Emulated));
    let state = fixture.state.lock().unwrap();
    assert_eq!(state.peak, 2);
    assert_eq!(state.events[0].action, "probe");
    for cell in &report.cells {
        let events: Vec<_> = state
            .events
            .iter()
            .filter(|event| event.cell == cell.id)
            .collect();
        assert_eq!(
            events.iter().map(|event| event.action).collect::<Vec<_>>(),
            [
                "create",
                "start-container",
                "install",
                "start",
                "health",
                "update",
                "uninstall",
                "remove",
            ]
        );
        assert_eq!(cell.verdict, CellVerdict::Pass);
        assert_eq!(cell.cleanup, Cleanup::Removed);
        for step in &cell.steps {
            let outcome = step.outcome.as_ref().unwrap();
            assert_eq!(outcome.exit, StepExit::Exited { code: 0 });
            let file = report.evidence_dir.join(&outcome.evidence.log);
            let actual = format!("{:x}", Sha256::digest(fs::read(&file).unwrap()));
            assert_eq!(outcome.evidence.log_sha256, actual);
            assert_eq!(fs::metadata(file).unwrap().permissions().mode() & 0o077, 0);
        }
    }
    drop(state);
    for cell in &report.cells {
        assert_removed_created_id(&fixture, &cell.id);
    }
    assert_only_unrelated_remains(&fixture);
    let grid: serde_json::Value =
        serde_json::from_slice(&fs::read(report.evidence_dir.join("grid.json")).unwrap()).unwrap();
    assert_eq!(grid["verdict"], "PASS");
    assert_eq!(grid["cells"][1]["execution"], "emulated");
    let bytes = fs::read(report.evidence_dir.join(&report.summary.file)).unwrap();
    assert_eq!(
        report.summary.sha256,
        format!("{:x}", Sha256::digest(&bytes))
    );
    let summary: Summary = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(summary.verdict, SummaryVerdict::Pass);
    assert_eq!(summary.areas_covered, ids);
    assert_eq!(summary.rows.len(), 15);
    assert!(report
        .table()
        .contains("linux-arm\taarch64\temulated\tPASS\tPASS"));
}

#[test]
fn a_single_worker_finishes_each_cell_before_creating_the_next() {
    let fixture = Fixture::default();
    let project = Project::new(&SPEC.replace("parallel = 2", "parallel = 1"));
    assert_eq!(
        project.run(Some(&fixture)).unwrap().verdict,
        SummaryVerdict::Pass
    );
    let state = fixture.state.lock().unwrap();
    assert_eq!(state.peak, 1);
    assert_eq!(state.events[8].action, "remove");
    assert_eq!(state.events[8].cell, "linux-x86");
    assert_eq!(state.events[9].action, "create");
    assert_eq!(state.events[9].cell, "linux-arm");
}

#[test]
fn a_missing_pass_line_fails_with_exit_zero_and_skips_later_commands() {
    let mut fixture = Fixture::default();
    fixture.faults.insert("linux-x86", Fault::MissingPass);
    let project = Project::new(SPEC);
    let report = project.run(Some(&fixture)).unwrap();
    assert_eq!(report.verdict, SummaryVerdict::Fail);
    let cell = &report.cells[0];
    assert_eq!(cell.verdict, CellVerdict::Fail);
    let install = cell.steps[0].outcome.as_ref().unwrap();
    assert_eq!(install.exit, StepExit::Exited { code: 0 });
    assert_eq!(install.evidence.verdict, SummaryRowVerdict::Fail);
    assert_eq!(install.evidence.code, Some(FailureCode::PassLineMissing));
    assert!(cell.steps[1..].iter().all(|step| step.outcome.is_none()));
    assert_eq!(report.cells[1].verdict, CellVerdict::Pass);
    let state = fixture.state.lock().unwrap();
    let actions: Vec<_> = state
        .events
        .iter()
        .filter(|event| event.cell == cell.id)
        .map(|event| event.action)
        .collect();
    assert_eq!(actions, ["create", "start-container", "install", "remove"]);
    drop(state);
    assert_removed_created_id(&fixture, &cell.id);
    assert_only_unrelated_remains(&fixture);
}

#[test]
fn a_pass_line_cannot_override_a_nonzero_exit() {
    let mut fixture = Fixture::default();
    fixture.faults.insert("linux-arm", Fault::NonzeroExit);
    let project = Project::new(SPEC);
    let report = project.run(Some(&fixture)).unwrap();
    let outcome = report.cells[1].steps[0].outcome.as_ref().unwrap();
    assert_eq!(report.verdict, SummaryVerdict::Fail);
    assert_eq!(outcome.exit, StepExit::Exited { code: 17 });
    assert_eq!(outcome.evidence.code, Some(FailureCode::NonzeroExit));
}

#[test]
fn a_missing_or_unavailable_backend_leaves_no_passing_cells() {
    let absent = Project::new(SPEC);
    let fixture = Fixture {
        unavailable: true,
        ..Fixture::default()
    };
    let refused = Project::new(SPEC);
    for (project, backend) in [
        (&absent, None),
        (
            &refused,
            Some(&fixture as &dyn oxidepm_adapter_runs_matrix::Backend),
        ),
    ] {
        let report = project.run(backend).unwrap();
        assert_eq!(report.verdict, SummaryVerdict::Fail);
        assert!(report
            .cells
            .iter()
            .all(|cell| cell.verdict == CellVerdict::NotRun
                && cell.execution.is_none()
                && cell.steps.iter().all(|step| step.outcome.is_none())));
    }
    assert_eq!(fixture.state.lock().unwrap().events.len(), 1);
}

#[test]
fn an_unverified_architecture_is_not_run_and_coverage_is_partial() {
    let mut fixture = Fixture::default();
    fixture.capabilities.aarch64 = None;
    let project = Project::new(SPEC);
    let report = project.run(Some(&fixture)).unwrap();
    assert_eq!(report.verdict, SummaryVerdict::PartialPass);
    assert_eq!(report.cells[0].verdict, CellVerdict::Pass);
    assert_eq!(report.cells[1].verdict, CellVerdict::NotRun);
    assert_eq!(report.cells[1].execution, None);
    assert!(fixture
        .state
        .lock()
        .unwrap()
        .events
        .iter()
        .all(|event| event.cell != "linux-arm"));

    fixture.capabilities.x86_64 = None;
    let project = Project::new(SPEC);
    let report = project.run(Some(&fixture)).unwrap();
    assert_eq!(report.verdict, SummaryVerdict::Fail);
    assert!(report
        .cells
        .iter()
        .all(|cell| cell.verdict == CellVerdict::NotRun));
}

#[test]
fn dry_run_and_rejected_artifact_paths_make_no_backend_calls() {
    let fixture = Fixture::default();
    let project = Project::new(SPEC);
    assert_eq!(project.plan.dry_run()["cells"][0]["network"], "none");
    let outside = tempfile::tempdir().unwrap();
    let external = outside.path().join("external.txt");
    fs::write(&external, b"outside").unwrap();
    fs::remove_file(project.path().join("old.txt")).unwrap();
    symlink(external, project.path().join("old.txt")).unwrap();
    assert!(project.run(Some(&fixture)).is_err());
    assert!(fixture.state.lock().unwrap().events.is_empty());
    assert!(!project.path().join("fixture-run").exists());
}

#[test]
fn a_step_deadline_caps_a_held_command_and_short_circuits() {
    let mut fixture = Fixture::default();
    fixture.faults.insert("linux-x86", Fault::Hold);
    let spec = SPEC.replace("[steps.install]", "[steps.install]\ntimeout_secs = 1");
    let project = Project::new(&spec);
    let report = project.run(Some(&fixture)).unwrap();
    assert_eq!(report.verdict, SummaryVerdict::Fail);
    let cell = &report.cells[0];
    let outcome = cell.steps[0].outcome.as_ref().unwrap();
    assert_eq!(outcome.exit, StepExit::Capped { cap: "wall" });
    assert_eq!(outcome.evidence.code, Some(FailureCode::Capped));
    assert!(cell.steps[1..].iter().all(|step| step.outcome.is_none()));
    assert_eq!(cell.cleanup, Cleanup::Removed);
}

#[test]
fn an_oversize_step_log_cannot_pass_and_is_kept_bounded() {
    let mut fixture = Fixture::default();
    fixture.faults.insert("linux-x86", Fault::Flood);
    let project = Project::new(SPEC);
    let report = project.run(Some(&fixture)).unwrap();
    let outcome = report.cells[0].steps[0].outcome.as_ref().unwrap();
    assert_eq!(report.verdict, SummaryVerdict::Fail);
    assert_eq!(outcome.evidence.verdict, SummaryRowVerdict::Fail);
    assert_eq!(
        fs::metadata(report.evidence_dir.join(&outcome.evidence.log))
            .unwrap()
            .len(),
        1024 * 1024
    );
}

#[test]
fn stopped_workers_clean_owned_ids_before_returning() {
    use std::sync::atomic::Ordering;

    let mut fixture = Fixture {
        rendezvous: 2,
        ..Fixture::default()
    };
    fixture.faults.insert("linux-x86", Fault::Hold);
    fixture.faults.insert("linux-arm", Fault::Hold);
    let project = Project::new(&add_third_cell(SPEC));
    let report = std::thread::scope(|scope| {
        let running = scope.spawn(|| project.run(Some(&fixture)));
        fixture.barrier.wait_until(2).unwrap();
        project.stop.store(true, Ordering::Relaxed);
        running.join().unwrap().unwrap()
    });
    assert_eq!(report.verdict, SummaryVerdict::Fail);
    for cell in &report.cells[..2] {
        let outcome = cell.steps[0].outcome.as_ref().unwrap();
        assert_eq!(outcome.exit, StepExit::Aborted);
        assert_eq!(outcome.evidence.code, Some(FailureCode::Aborted));
        assert!(cell.steps[1..].iter().all(|step| step.outcome.is_none()));
        assert_eq!(cell.cleanup, Cleanup::Removed);
        assert_removed_created_id(&fixture, &cell.id);
    }
    assert_eq!(report.cells[2].verdict, CellVerdict::NotRun);
    assert_eq!(report.cells[2].cleanup, Cleanup::NotCreated);
    assert!(fixture
        .state
        .lock()
        .unwrap()
        .events
        .iter()
        .all(|event| event.cell != "linux-extra"));
    assert_only_unrelated_remains(&fixture);
}

fn assert_removed_created_id(fixture: &Fixture, cell_id: &str) {
    let state = fixture.state.lock().unwrap();
    let events: Vec<_> = state
        .events
        .iter()
        .filter(|event| event.cell == cell_id)
        .collect();
    let created = events.first().unwrap();
    let removed = events.last().unwrap();
    assert_eq!(created.action, "create");
    assert_eq!(removed.action, "remove");
    assert_eq!(created.id, removed.id);
    assert_ne!(created.id, support::UNRELATED_ID);
    assert!(events.iter().all(|event| event.id == created.id));
}

fn assert_only_unrelated_remains(fixture: &Fixture) {
    let state = fixture.state.lock().unwrap();
    assert_eq!(
        state.active.keys().map(String::as_str).collect::<Vec<_>>(),
        [support::UNRELATED_ID]
    );
}

#[test]
fn a_run_deadline_shortens_a_step_and_stops_queued_cells() {
    use std::time::Duration;

    let mut fixture = Fixture::default();
    fixture.faults.insert("linux-x86", Fault::Hold);
    let project = Project::new(&SPEC.replace("parallel = 2", "parallel = 1"));
    let report = project
        .run_with_timeout(Some(&fixture), Duration::from_secs(2))
        .unwrap();
    assert_eq!(report.verdict, SummaryVerdict::Fail);
    assert_eq!(
        report.cells[0].steps[0].outcome.as_ref().unwrap().exit,
        StepExit::Capped { cap: "wall" }
    );
    assert_eq!(report.cells[1].verdict, CellVerdict::NotRun);
    assert_removed_created_id(&fixture, "linux-x86");
    assert_only_unrelated_remains(&fixture);
}

#[test]
fn an_install_only_matrix_uses_one_mount_and_skips_update() {
    let fixture = Fixture {
        update: false,
        ..Fixture::default()
    };
    let spec = SPEC.replace("artifact_new = \"new.txt\"\n", "");
    let (head, with_update) = spec.split_once("[steps.update]").unwrap();
    let (_, tail) = with_update.split_once("[steps.uninstall]").unwrap();
    let project = Project::new(&format!("{head}[steps.uninstall]{tail}"));
    let report = project.run(Some(&fixture)).unwrap();
    assert_eq!(report.verdict, SummaryVerdict::Pass);
    assert!(report.cells.iter().all(|cell| cell.steps.len() == 4));
    assert!(fixture
        .state
        .lock()
        .unwrap()
        .events
        .iter()
        .all(|event| event.action != "update"));
}

#[test]
fn refuses_malformed_ids_before_start_or_removal() {
    for bad in ["abc", "FFff00FFff00", "123456789abc\n", "--fixture-bad"] {
        let mut fixture = Fixture::default();
        fixture.faults.insert("linux-x86", Fault::ReturnId(bad));
        let project = Project::new(SPEC);
        let report = project.run(Some(&fixture)).unwrap();
        assert_eq!(report.verdict, SummaryVerdict::Fail);
        assert_eq!(report.cells[0].cleanup, Cleanup::NotCreated);
        let state = fixture.state.lock().unwrap();
        let calls: Vec<_> = state
            .events
            .iter()
            .filter(|event| event.cell == "linux-x86")
            .map(|event| event.action)
            .collect();
        assert_eq!(calls, ["create"]);
        drop(state);
        assert_only_unrelated_remains(&fixture);
    }
}

#[test]
fn refuses_a_full_or_short_id_already_claimed_in_the_run() {
    let spec = SPEC.replace("parallel = 2", "parallel = 1");
    for alias in [support::FIRST_ID, &support::FIRST_ID[..12]] {
        let mut fixture = Fixture::default();
        fixture.faults.insert("linux-arm", Fault::ReturnId(alias));
        let project = Project::new(&spec);
        let report = project.run(Some(&fixture)).unwrap();
        assert_eq!(report.verdict, SummaryVerdict::Fail);
        assert_eq!(report.cells[1].cleanup, Cleanup::NotCreated);
        assert!(report.cells[1]
            .reason
            .as_ref()
            .unwrap()
            .contains("already claimed"));
        assert_removed_created_id(&fixture, "linux-x86");
        let state = fixture.state.lock().unwrap();
        let arm_calls: Vec<_> = state
            .events
            .iter()
            .filter(|event| event.cell == "linux-arm")
            .map(|event| event.action)
            .collect();
        assert_eq!(arm_calls, ["create"]);
        drop(state);
        assert_only_unrelated_remains(&fixture);
    }
}

#[test]
fn a_start_error_cleans_the_created_id_and_keeps_the_other_cell() {
    let mut fixture = Fixture::default();
    fixture.faults.insert("linux-x86", Fault::Start);
    let project = Project::new(SPEC);
    let report = project.run(Some(&fixture)).unwrap();
    assert_eq!(report.verdict, SummaryVerdict::Fail);
    assert!(report.cells[0]
        .steps
        .iter()
        .all(|step| step.outcome.is_none()));
    assert_eq!(report.cells[0].cleanup, Cleanup::Removed);
    assert_eq!(report.cells[1].verdict, CellVerdict::Pass);
    assert_removed_created_id(&fixture, "linux-x86");
    assert_only_unrelated_remains(&fixture);
}

#[test]
fn a_cleanup_error_fails_an_otherwise_passing_cell_and_records_its_id() {
    let mut fixture = Fixture::default();
    fixture.faults.insert("linux-x86", Fault::Remove);
    let project = Project::new(SPEC);
    let report = project.run(Some(&fixture)).unwrap();
    assert_eq!(report.verdict, SummaryVerdict::Fail);
    assert_eq!(report.cells[0].verdict, CellVerdict::Fail);
    assert_eq!(
        report.cells[0].cleanup,
        Cleanup::Failed {
            reason: "fixture cleanup refused".into()
        }
    );
    assert!(report.cells[0].steps.iter().all(|step| step
        .outcome
        .as_ref()
        .unwrap()
        .evidence
        .verdict
        == SummaryRowVerdict::Pass));
    let grid: serde_json::Value =
        serde_json::from_slice(&fs::read(report.evidence_dir.join("grid.json")).unwrap()).unwrap();
    let state = fixture.state.lock().unwrap();
    let expected = state
        .events
        .iter()
        .find(|event| event.cell == "linux-x86" && event.action == "create")
        .unwrap();
    assert_eq!(grid["cells"][0]["container_id"], expected.id);
    assert!(state.active.contains_key(&expected.id));
    assert!(state.active.contains_key(support::UNRELATED_ID));
    assert_eq!(state.active.len(), 2);
}

#[test]
fn workers_clean_up_when_writing_step_evidence_fails() {
    use std::sync::atomic::Ordering;

    let mut fixture = Fixture {
        rendezvous: 2,
        ..Fixture::default()
    };
    fixture.faults.insert("linux-x86", Fault::Hold);
    fixture.faults.insert("linux-arm", Fault::Hold);
    let project = Project::new(SPEC);
    let existing_log = project.path().join("fixture-run/linux-x86.install.log");
    let error = std::thread::scope(|scope| {
        let running = scope.spawn(|| project.run(Some(&fixture)));
        fixture.barrier.wait_until(2).unwrap();
        fs::write(&existing_log, b"existing evidence").unwrap();
        project.stop.store(true, Ordering::Relaxed);
        running.join().unwrap().unwrap_err()
    });
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(existing_log).unwrap(), b"existing evidence");
    assert_removed_created_id(&fixture, "linux-x86");
    assert_removed_created_id(&fixture, "linux-arm");
    assert_only_unrelated_remains(&fixture);
}

#[test]
fn a_run_id_cannot_reuse_an_existing_evidence_directory() {
    let fixture = Fixture::default();
    let project = Project::new(SPEC);
    let report = project.run(None).unwrap();
    let path = report.evidence_dir.join("grid.json");
    let before = fs::read(&path).unwrap();
    assert_eq!(
        project.run(Some(&fixture)).unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert!(fixture.state.lock().unwrap().events.is_empty());
    assert_eq!(fs::read(path).unwrap(), before);
}
