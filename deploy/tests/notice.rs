use oxidepm_runtime_testkit::{Adapter, Env};
use serde_json::{json, Value};

const NOTICE: &str = "deploy and diff are replaced by `oxidepm runs-remote deploy` and `oxidepm runs-remote diff`; this alias is removed in 0.7.0";

#[test]
fn both_aliases_report_the_notice_and_keep_their_stdout() {
    let adapter = Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-deploy"),
    );
    let env = Env::new(&adapter);
    for (verb, options, commands) in [
        (
            "deploy",
            &["--branch", "main"][..],
            &["git pull origin -- 'main'", "'oxidepm' restart 'all'"][..],
        ),
        (
            "diff",
            &[][..],
            &[
                "git log --oneline --no-decorate -n 5",
                "git status --short",
                "git diff --stat HEAD",
            ][..],
        ),
    ] {
        let args = [&["--dry-run", verb, "alias-test.invalid"][..], options].concat();
        let run = env.cli(&args);
        assert_eq!(run.code, 0, "{}", run.all());
        let expected: String = commands
            .iter()
            .map(|command| {
                format!(
                    "{}\n",
                    json!([
                        "-o",
                        "BatchMode=yes",
                        "-o",
                        "ConnectTimeout=10",
                        "-o",
                        "StrictHostKeyChecking=yes",
                        "-a",
                        "--",
                        "alias-test.invalid",
                        command
                    ])
                )
            })
            .collect();
        assert_eq!(run.stdout, expected);
        assert_eq!(run.stderr, format!("{NOTICE}\n"));

        let run = env.cli(&[&["--json"][..], &args].concat());
        assert_eq!(run.code, 0, "{}", run.all());
        let reply: Value = serde_json::from_str(&run.stdout).unwrap();
        assert_eq!(reply["result"]["notice"], NOTICE);
    }
}
