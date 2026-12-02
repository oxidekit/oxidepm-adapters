use oxidepm_adapter_guard::config::Config;
use serde_json::{json, Value};

#[test]
fn usage_config_accepts_percentages_and_names_errors() {
    Config::parse(
        "[usage.writer]\nnotify_levels = [50, 75, 90]\nstop_writers_level = 95.5\n\
         stop_writers_tag = 'agent:writer'\nreset_hour_utc = 0",
    )
    .unwrap();
    for config in [
        "usage = 1",
        "[usage.'bad name']",
        "[usage.writer]\nnotify_levels = [50, 50]",
        "[usage.writer]\nnotify_levels = [50.01]",
        "[usage.writer]\nnotify_levels = [-1]",
        "[usage.writer]\ncritical_level = 100.1",
        "[usage.writer]\ncritical_level = nan",
        "[usage.writer]\ncritical_level = '97'",
        "[usage.writer]\nstop_writers_level = 90",
        "[usage.writer]\nstop_writers_tag = 'bad tag'",
        "[usage.writer]\nstop_writers_level = 90\nstop_writers_tag = 'agent:-writer'",
        "[usage.writer]\nmargin_points = -1",
        "[usage.writer]\nstale_after_minutes = 0",
        "[usage.writer]\nreset_hour_utc = 24",
        "[usage.writer]\nreset_hour_utc = -1",
        "[usage.writer]\nunknown = true",
    ] {
        let error = Config::parse(config).unwrap_err().to_string();
        assert!(
            error.starts_with("E_GUARD_CONFIG_USAGE:"),
            "{config}: {error}"
        );
    }
}

#[test]
fn usage_needs_no_manifest_permissions() {
    let manifest: Value = serde_json::from_str(include_str!("../manifest.json")).unwrap();
    let permissions = &manifest["permissions"];
    assert_eq!(permissions["network"], json!({"mode":"none"}));
    assert_eq!(permissions["spawn"], json!({"mode":"none"}));
    assert_eq!(
        permissions["fs"],
        json!({
            "read": [
                "$STATE", "/proc/loadavg", "/proc/meminfo", "/proc/pressure/cpu",
                "/proc/pressure/memory", "/proc/pressure/io", "/sys/fs/btrfs", "/sys/devices"
            ],
            "write": ["$STATE"]
        })
    );
}
