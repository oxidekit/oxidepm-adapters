use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use oxidepm_adapter_runs_matrix::Plan;
use tempfile::TempDir;

const SPEC: &str = include_str!("fixtures/matrix.toml");

fn project() -> TempDir {
    let project = tempfile::tempdir().unwrap();
    fs::write(project.path().join("old.txt"), b"old").unwrap();
    fs::write(project.path().join("new.txt"), b"new").unwrap();
    project
}

fn load(project: &TempDir, text: &str) -> std::io::Result<Plan> {
    fs::write(project.path().join("matrix.toml"), text).unwrap();
    Plan::load(project.path(), Path::new("matrix.toml"))
}

#[test]
fn dry_run_renders_canonical_artifacts_order_and_timeouts() {
    let project = project();
    let plan = load(&project, SPEC).unwrap().dry_run();
    assert_eq!(plan["name"], "package-smoke");
    assert_eq!(plan["parallel"], 2);
    assert_eq!(plan["cells"][0]["network"], "none");
    assert_eq!(plan["cells"][1]["arch"], "aarch64");
    assert_eq!(plan["mounts"][0]["target"], "/artifact");
    assert_eq!(plan["mounts"][0]["read_only"], true);
    assert_eq!(
        plan["mounts"][0]["source"],
        project.path().join("old.txt").to_str().unwrap()
    );
    assert_eq!(plan["mounts"][1]["target"], "/artifact-new");
    let steps = plan["steps"].as_array().unwrap();
    let names: Vec<_> = steps
        .iter()
        .map(|step| step["step"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["install", "start", "health", "update", "uninstall"]);
    assert_eq!(steps[2]["timeout_secs"], 3);
    assert_eq!(steps[2]["pass_line"], "^healthy$");
    assert_eq!(steps[3]["timeout_secs"], 20);
    assert_eq!(steps[3]["argv"][2], "/artifact-new");
}

#[test]
fn old_artifact_can_be_a_directory_and_update_is_optional() {
    let project = project();
    fs::create_dir(project.path().join("package")).unwrap();
    let spec = SPEC.split("[steps.update]").next().unwrap().to_string()
        + "[steps.uninstall]\nargv = ['fixture', 'uninstall']\npass_line = '^uninstalled$'\n";
    let spec = spec
        .replace("artifact_new = \"new.txt\"\n", "")
        .replace("old.txt", "package");
    let plan = load(&project, &spec).unwrap().dry_run();
    assert_eq!(plan["mounts"].as_array().unwrap().len(), 1);
    assert_eq!(plan["steps"].as_array().unwrap().len(), 4);
    assert_eq!(plan["steps"][3]["step"], "uninstall");
}

#[test]
fn rejects_missing_artifacts_and_paths_outside_the_project() {
    let project = project();
    let outside = tempfile::tempdir().unwrap();
    let external_artifact = outside.path().join("other.txt");
    fs::write(&external_artifact, b"outside").unwrap();
    symlink(&external_artifact, project.path().join("escaped.txt")).unwrap();
    for path in [
        "missing.txt",
        "escaped.txt",
        "sub/../old.txt",
        ".",
        external_artifact.to_str().unwrap(),
    ] {
        let error = load(&project, &SPEC.replace("old.txt", path)).unwrap_err();
        assert!(error.to_string().contains("artifact"), "{path}: {error}");
    }
    assert!(load(&project, &SPEC.replace("new.txt", "missing.txt")).is_err());
    let external_spec = outside.path().join("matrix.toml");
    fs::write(&external_spec, SPEC).unwrap();
    symlink(&external_spec, project.path().join("escaped.toml")).unwrap();
    assert!(Plan::load(project.path(), Path::new("escaped.toml")).is_err());
    assert!(Plan::load(project.path(), &external_spec).is_err());
}

#[test]
fn rejects_unpinned_nonlocal_or_malformed_images_and_network_access() {
    let project = project();
    for (from, to) in [
        ("pinned = false", "pinned = true"),
        ("local/smoke:fixture", "example/smoke:fixture"),
        ("local/smoke:fixture", "local/smoke"),
        ("local/smoke:fixture", "local/smoke:"),
        ("local/smoke:fixture", "local//smoke:fixture"),
        ("0123456789abcdef", "0123456789abcdeg"),
        ("0123456789abcdef", "0123456789abcde"),
        ("linux-x86\"", "linux-x86\"\nnetwork = true"),
    ] {
        assert!(
            load(&project, &SPEC.replace(from, to)).is_err(),
            "{from:?} to {to:?}"
        );
    }
    let explicit_off = SPEC.replace("id = \"linux-x86\"", "id = \"linux-x86\"\nnetwork = false");
    assert_eq!(
        load(&project, &explicit_off).unwrap().dry_run()["cells"][0]["network"],
        "none"
    );
}

#[test]
fn rejects_invalid_grid_and_step_fields() {
    let project = project();
    for (from, to) in [
        ("linux-arm", "linux-x86"),
        ("linux-arm", "../outside"),
        ("aarch64", "sparc"),
        ("parallel = 2", "parallel = 0"),
        ("parallel = 2", "parallel = 5"),
        ("timeout_secs = 20", "timeout_secs = 1501"),
        ("timeout_secs = 3", "timeout_secs = 0"),
        ("pass_line = \"^started$\"", ""),
        ("^healthy$", ""),
        ("^healthy$", "["),
        ("[\"fixture\", \"health\"]", "[]"),
        ("[\"fixture\", \"health\"]", "[\"\", \"health\"]"),
        ("artifact_new = \"new.txt\"", ""),
        ("[steps.update]", "[steps.unknown]"),
    ] {
        assert!(
            load(&project, &SPEC.replace(from, to)).is_err(),
            "{from:?} to {to:?}"
        );
    }
    assert!(load(&project, &(SPEC.to_string() + &"#".repeat(64 * 1024))).is_err());
}

#[test]
fn follows_internal_links_and_defaults_to_two_workers() {
    let project = project();
    symlink("old.txt", project.path().join("old-link")).unwrap();
    let spec = SPEC
        .replace("parallel = 2\n", "")
        .replace("old.txt", "old-link");
    fs::write(project.path().join("original.toml"), spec).unwrap();
    symlink("original.toml", project.path().join("matrix.toml")).unwrap();
    let plan = Plan::load(project.path(), Path::new("matrix.toml"))
        .unwrap()
        .dry_run();
    assert_eq!(plan["parallel"], 2);
    assert_eq!(
        plan["mounts"][0]["source"],
        project.path().join("old.txt").to_str().unwrap()
    );
}

#[test]
fn refuses_empty_and_overlarge_cell_sets() {
    let project = project();
    let (header, rest) = SPEC.split_once("[[cells]]").unwrap();
    let (_, steps) = rest.split_once("[steps.install]").unwrap();
    assert!(load(&project, &format!("{header}[steps.install]{steps}")).is_err());
    let cells: String = (0..33).map(|index| format!("[[cells]]\nid = 'cell-{index}'\nimage = 'local/smoke:fixture'\npinned = false\narch = 'x86_64'\n\n")).collect();
    assert!(load(&project, &format!("{header}{cells}[steps.install]{steps}")).is_err());
}
