use std::fs;

use oxidepm_runtime_testkit::{Adapter, Env};
use serde_json::Value;

fn guard_env() -> Env {
    let mut env = Env::bare(&[]);
    fs::write(
        env.adapter_state_dir("guard").join("config.toml"),
        r#"
        hold_sync_interval_ms = 50
        sample_interval_seconds = 120

        [slot_rules.build]
        min_slots = 1
        max_slots = 4

        [slot_rules.agents]
        min_slots = 2
        max_slots = 2
        "#,
    )
    .unwrap();
    env.install(&Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-guard"),
    ));
    env
}

fn outputs(env: &Env) -> Vec<(String, i32, String, String)> {
    let calls: [&[&str]; 14] = [
        &["guard", "status"],
        &["guard", "status", "--json"],
        &["guard", "explain"],
        &["guard", "gate"],
        &["guard", "gate", "--json"],
        &["guard", "gate", "extra"],
        &["guard", "hold", "list"],
        &["guard", "hold", "bogus"],
        &["guard", "hold", "lift", "build"],
        &["guard", "space"],
        &["guard", "yield"],
        &["guard", "bogus"],
        &["guard"],
        &["--json", "guard", "hold", "list"],
    ];
    calls
        .iter()
        .map(|args| {
            let run = env.cli(args);
            (args.join(" "), run.code, run.stdout, run.stderr)
        })
        .collect()
}

/// Metric readings change from run to run. Keep the metric names and shape, drop the numbers.
fn normalize(args: &str, stdout: &str) -> String {
    fn mask(status: &mut Value) {
        // The shared public snapshot was added after the golden output was recorded.
        status.as_object_mut().unwrap().remove("public");
        if let Some(metrics) = status["metrics"].as_object_mut() {
            for metric in metrics.values_mut() {
                metric["value"] = Value::Null;
                metric["reason"] = Value::Null;
            }
        }
    }
    if args == "guard status" {
        let mut status: Value = serde_json::from_str(stdout).unwrap();
        mask(&mut status);
        return format!("{status}\n");
    }
    if args == "guard status --json" {
        let mut envelope: Value = serde_json::from_str(stdout).unwrap();
        mask(&mut envelope["result"]);
        return format!("{envelope:#}\n");
    }
    if args == "guard explain" {
        return stdout
            .lines()
            .map(|line| match line.split_once(": ") {
                Some((name, _)) if line.ends_with("(ok, no floor configured)") => {
                    format!("{name}: masked\n")
                }
                _ => format!("{line}\n"),
            })
            .collect();
    }
    stdout.to_owned()
}

#[test]
fn verb_output_is_unchanged() {
    let env = guard_env();
    let added = env.cli(&[
        "guard",
        "hold",
        "add",
        "build",
        "--reason",
        "Maintenance",
        "--until",
        "2099-01-01T00:00:00Z",
    ]);
    assert_eq!(added.code, 0, "{}", added.all());
    assert_eq!(
        added.stdout,
        "Added hold for tag build until 2099-01-01T00:00:00+00:00 by human:cli: Maintenance\n"
    );
    let got: Vec<_> = outputs(&env)
        .into_iter()
        .map(|(args, code, stdout, stderr)| {
            let stdout = normalize(&args, &stdout);
            (args, code, stdout, stderr)
        })
        .collect();
    let golden = golden();
    assert_eq!(got.len(), golden.len());
    for (got, want) in got.iter().zip(&golden) {
        assert_eq!(got, want);
    }
}

fn golden() -> Vec<(String, i32, String, String)> {
    GOLDEN
        .iter()
        .map(|(args, code, stdout, stderr)| {
            ((*args).into(), *code, (*stdout).into(), (*stderr).into())
        })
        .collect()
}

/// Recorded from the verbs before they moved out of main.rs.
const GOLDEN: &[(&str, i32, &str, &str)] = &[
    ("guard status", 0, "{\"active_holds\":[{\"expires_at\":\"2099-01-01T00:00:00Z\",\"owner\":{\"class\":\"human\",\"label\":\"cli\"},\"reason\":\"Maintenance\",\"tag\":\"build\"}],\"app_holds\":{},\"hold_issues\":{},\"hold_sync_error\":null,\"metrics\":{\"load_15m\":{\"availability\":\"available\",\"level\":\"ok\",\"reason\":null,\"sampler_stale\":false,\"value\":null},\"load_1m\":{\"availability\":\"available\",\"level\":\"ok\",\"reason\":null,\"sampler_stale\":false,\"value\":null},\"load_5m\":{\"availability\":\"available\",\"level\":\"ok\",\"reason\":null,\"sampler_stale\":false,\"value\":null},\"psi_cpu_full_avg10\":{\"availability\":\"available\",\"level\":\"ok\",\"reason\":null,\"sampler_stale\":false,\"value\":null},\"psi_cpu_some_avg10\":{\"availability\":\"available\",\"level\":\"ok\",\"reason\":null,\"sampler_stale\":false,\"value\":null},\"psi_io_full_avg10\":{\"availability\":\"available\",\"level\":\"ok\",\"reason\":null,\"sampler_stale\":false,\"value\":null},\"psi_io_some_avg10\":{\"availability\":\"available\",\"level\":\"ok\",\"reason\":null,\"sampler_stale\":false,\"value\":null},\"psi_memory_full_avg10\":{\"availability\":\"available\",\"level\":\"ok\",\"reason\":null,\"sampler_stale\":false,\"value\":null},\"psi_memory_some_avg10\":{\"availability\":\"available\",\"level\":\"ok\",\"reason\":null,\"sampler_stale\":false,\"value\":null},\"ram_available_bytes\":{\"availability\":\"available\",\"level\":\"ok\",\"reason\":null,\"sampler_stale\":false,\"value\":null},\"swap_used_bytes\":{\"availability\":\"available\",\"level\":\"ok\",\"reason\":null,\"sampler_stale\":false,\"value\":null}},\"schema_version\":2,\"slot_reasons\":[],\"slots\":{\"agents\":2,\"build\":4},\"state\":\"ok\",\"usage\":{\"events\":[],\"meters\":{}}}\n", ""),
    ("guard status --json", 0, "{\n  \"exit_code\": 0,\n  \"result\": {\n    \"active_holds\": [\n      {\n        \"expires_at\": \"2099-01-01T00:00:00Z\",\n        \"owner\": {\n          \"class\": \"human\",\n          \"label\": \"cli\"\n        },\n        \"reason\": \"Maintenance\",\n        \"tag\": \"build\"\n      }\n    ],\n    \"app_holds\": {},\n    \"hold_issues\": {},\n    \"hold_sync_error\": null,\n    \"metrics\": {\n      \"load_15m\": {\n        \"availability\": \"available\",\n        \"level\": \"ok\",\n        \"reason\": null,\n        \"sampler_stale\": false,\n        \"value\": null\n      },\n      \"load_1m\": {\n        \"availability\": \"available\",\n        \"level\": \"ok\",\n        \"reason\": null,\n        \"sampler_stale\": false,\n        \"value\": null\n      },\n      \"load_5m\": {\n        \"availability\": \"available\",\n        \"level\": \"ok\",\n        \"reason\": null,\n        \"sampler_stale\": false,\n        \"value\": null\n      },\n      \"psi_cpu_full_avg10\": {\n        \"availability\": \"available\",\n        \"level\": \"ok\",\n        \"reason\": null,\n        \"sampler_stale\": false,\n        \"value\": null\n      },\n      \"psi_cpu_some_avg10\": {\n        \"availability\": \"available\",\n        \"level\": \"ok\",\n        \"reason\": null,\n        \"sampler_stale\": false,\n        \"value\": null\n      },\n      \"psi_io_full_avg10\": {\n        \"availability\": \"available\",\n        \"level\": \"ok\",\n        \"reason\": null,\n        \"sampler_stale\": false,\n        \"value\": null\n      },\n      \"psi_io_some_avg10\": {\n        \"availability\": \"available\",\n        \"level\": \"ok\",\n        \"reason\": null,\n        \"sampler_stale\": false,\n        \"value\": null\n      },\n      \"psi_memory_full_avg10\": {\n        \"availability\": \"available\",\n        \"level\": \"ok\",\n        \"reason\": null,\n        \"sampler_stale\": false,\n        \"value\": null\n      },\n      \"psi_memory_some_avg10\": {\n        \"availability\": \"available\",\n        \"level\": \"ok\",\n        \"reason\": null,\n        \"sampler_stale\": false,\n        \"value\": null\n      },\n      \"ram_available_bytes\": {\n        \"availability\": \"available\",\n        \"level\": \"ok\",\n        \"reason\": null,\n        \"sampler_stale\": false,\n        \"value\": null\n      },\n      \"swap_used_bytes\": {\n        \"availability\": \"available\",\n        \"level\": \"ok\",\n        \"reason\": null,\n        \"sampler_stale\": false,\n        \"value\": null\n      }\n    },\n    \"schema_version\": 2,\n    \"slot_reasons\": [],\n    \"slots\": {\n      \"agents\": 2,\n      \"build\": 4\n    },\n    \"state\": \"ok\",\n    \"usage\": {\n      \"events\": [],\n      \"meters\": {}\n    }\n  }\n}\n", ""),
    ("guard explain", 0, "load_15m: masked\nload_1m: masked\nload_5m: masked\npsi_cpu_full_avg10: masked\npsi_cpu_some_avg10: masked\npsi_io_full_avg10: masked\npsi_io_some_avg10: masked\npsi_memory_full_avg10: masked\npsi_memory_some_avg10: masked\nram_available_bytes: masked\nswap_used_bytes: masked\nhold for tag build until 2099-01-01T00:00:00+00:00 by human:cli: Maintenance\n", ""),
    ("guard gate", 0, "agents 2\nbuild 4\n", ""),
    ("guard gate --json", 0, "{\n  \"exit_code\": 0,\n  \"result\": {\n    \"queue\": [],\n    \"slots\": {\n      \"agents\": 2,\n      \"build\": 4\n    }\n  }\n}\n", ""),
    ("guard gate extra", 2, "", "Usage: oxidepm guard status [--json] | explain | gate [--json] | hold add|list|lift | ledger [--lane NAME] [--json] | ledger --grant | space [--json|--discover] | yield start|off|list | usage set|show | override request|apply|list|cancel\n"),
    ("guard hold list", 0, "hold for tag build until 2099-01-01T00:00:00+00:00 by human:cli: Maintenance\n", ""),
    ("guard hold bogus", 2, "", "Usage: oxidepm guard hold add TAG --reason REASON --until RFC3339 | list | lift TAG\n"),
    ("guard hold lift build", 0, "Lifted 1 hold rule(s) for build.\n", ""),
    ("guard space", 0, "No btrfs space checks configured.\n", ""),
    ("guard yield", 2, "", "Usage: oxidepm guard yield start PROJECT --slots N [--until done|RFC3339]\n       oxidepm guard yield off [PROJECT]\n       oxidepm guard yield list\n"),
    ("guard bogus", 2, "", "Usage: oxidepm guard status [--json] | explain | gate [--json] | hold add|list|lift | ledger [--lane NAME] [--json] | ledger --grant | space [--json|--discover] | yield start|off|list | usage set|show | override request|apply|list|cancel\n"),
    ("guard", 2, "", "Usage: oxidepm guard status [--json] | explain | gate [--json] | hold add|list|lift | ledger [--lane NAME] [--json] | ledger --grant | space [--json|--discover] | yield start|off|list | usage set|show | override request|apply|list|cancel\n"),
    ("--json guard hold list", 0, "{\n  \"exit_code\": 0,\n  \"result\": {\n    \"active_holds\": []\n  }\n}\n", ""),
];
