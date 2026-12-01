use oxidepm_adapter_unreal::parse::{
    parse_bytes, parse_text, LogReport, ResultCode, ShaderStage, Stage,
};

fn sample(text: &str) -> LogReport {
    let report = parse_text(text);
    assert_eq!(report, parse_bytes(text.as_bytes()));
    assert_eq!(report.lines, text.lines().count());
    assert_eq!(report.lines_skipped, 0);
    report
}

#[test]
fn ubt_success() {
    let report = sample(include_str!("fixtures/samples/ubt-success.log"));
    assert_eq!(report.result_code, ResultCode::Succeeded);
    assert_eq!(report.build_time_s, Some(45.02));
    assert_eq!((report.errors, report.warnings), (0, 0));
    assert!(!report.truncated);
}

#[test]
fn ubt_compile_error() {
    let report = sample(include_str!("fixtures/samples/ubt-compile-error.log"));
    assert_eq!(report.result_code, ResultCode::Failed);
    assert_eq!(
        report.result_reason.as_deref(),
        Some("OtherCompilationError")
    );
    assert_eq!(report.build_time_s, Some(4.05));
    assert_eq!((report.errors, report.warnings), (1, 0));
    let first = report.first_error.unwrap();
    assert!(first
        .line
        .contains("error: no member named 'MissingMethod'"));
    assert_eq!(
        first.before,
        [
            "Building SampleGame...",
            "[1/3] Compile Module.SampleGame.1.cpp"
        ]
    );
    assert_eq!(
        first.after,
        [
            "Total time in Unreal Build Accelerator local executor: 3.12 seconds",
            "Result: Failed (OtherCompilationError)"
        ]
    );
    assert!(!report.truncated);
}

#[test]
fn ubt_conflict() {
    let report = sample(include_str!("fixtures/samples/ubt-conflict.log"));
    assert!(report.conflicting_instance);
    assert_eq!(
        report.mutex_hash.as_deref(),
        Some("0123456789abcdef0123456789abcdef01234567")
    );
    assert_eq!(report.result_code, ResultCode::Unknown);
    assert!(report.truncated);
}

#[test]
fn ubt_timeout() {
    let report = sample(include_str!("fixtures/samples/ubt-timeout.log"));
    assert_eq!(report.result_code, ResultCode::Unknown);
    assert_eq!(report.build_time_s, None);
    assert!(report.truncated);
}

#[test]
fn uat_package_success() {
    let report = sample(include_str!("fixtures/samples/uat-package-success.log"));
    assert_eq!(report.result_code, ResultCode::Succeeded);
    assert_eq!(report.result_reason.as_deref(), Some("Success"));
    assert_eq!(report.exit_code, Some(0));
    assert_eq!(report.cook_time_s, Some(14.2));
    assert_eq!(report.build_time_s, Some(18.45));
    assert_eq!(report.stage, Some(Stage::Archive));
    assert_eq!(report.stage_complete, Some(true));
    assert_eq!(report.shader_stage, ShaderStage::Done);
    assert_eq!(report.shaders_compiled, Some(128));
    assert!(!report.truncated);
}

#[test]
fn uat_cook_error() {
    let report = sample(include_str!("fixtures/samples/uat-cook-error.log"));
    assert_eq!(report.result_code, ResultCode::Failed);
    assert_eq!(
        report.result_reason.as_deref(),
        Some("Error_UnknownCookFailure")
    );
    assert_eq!(report.exit_code, Some(25));
    assert_eq!(report.cook_time_s, Some(3.1));
    assert_eq!((report.errors, report.warnings), (1, 2));
    let first = report.first_error.unwrap();
    assert_eq!(
        first.line,
        "LogCook: Error: Failed to load asset /Game/Maps/BrokenMap"
    );
    assert_eq!(report.stage, Some(Stage::Cook));
    assert_eq!(report.stage_complete, Some(false));
    assert!(!report.truncated);
}

#[test]
fn uat_truncated() {
    let report = sample(include_str!("fixtures/samples/uat-truncated.log"));
    assert_eq!(report.result_code, ResultCode::Unknown);
    assert_eq!(report.stage, Some(Stage::Cook));
    assert_eq!(report.stage_complete, Some(false));
    assert_eq!(report.shader_stage, ShaderStage::Compiling);
    assert_eq!(report.shaders_compiled, None);
    assert!(report.truncated);
}

#[test]
fn uat_nonzero_exit() {
    let report = sample(include_str!("fixtures/samples/uat-nonzero-exit.log"));
    assert_eq!(report.result_code, ResultCode::Failed);
    assert_eq!(report.exit_code, Some(103));
    assert_eq!(report.result_reason.as_deref(), Some("Error_FailedToStage"));
    assert_eq!(report.stage, Some(Stage::Stage));
    assert_eq!((report.errors, report.warnings), (1, 1));
    assert!(!report.truncated);
}

#[test]
fn editor_commandlet_success() {
    let report = sample(include_str!("fixtures/samples/editor-cmd-success.log"));
    assert_eq!(report.result_code, ResultCode::Succeeded);
    assert_eq!(report.cook_time_s, Some(0.43));
    assert_eq!((report.errors, report.warnings), (0, 0));
    assert_eq!(report.markers, ["PASS"]);
    assert!(!report.truncated);
}

#[test]
fn packaged_game_marker() {
    let text = include_str!("fixtures/samples/packaged-game-success.log");
    assert!(text.contains("enginereleaseversion=\"5.5.0\""));
    let report = sample(text);
    assert_eq!(report.markers, ["PASS"]);
    assert_eq!(report.result_code, ResultCode::Unknown);
    assert!(report.truncated);
}
