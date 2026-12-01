use std::fs;
use std::os::unix::fs::symlink;

use oxidepm_adapter_explainer::{Config, ConfigError, Endpoint};

fn state() -> tempfile::TempDir {
    tempfile::tempdir_in(std::env::var("TMPDIR").unwrap_or_else(|_| "/var/tmp".into())).unwrap()
}

fn load(text: &str) -> Result<Config, ConfigError> {
    let dir = state();
    fs::write(dir.path().join("config.toml"), text).unwrap();
    Config::load(dir.path())
}

#[test]
fn a_missing_file_gives_the_defaults_with_the_provider_off() {
    let dir = state();
    let config = Config::load(dir.path()).unwrap();
    assert!(!config.provider.enabled);
    assert_eq!(
        config.provider.endpoint,
        "http://127.0.0.1:8091/v1/chat/completions"
    );
    assert_eq!(config.provider.model, "local");
    assert_eq!(config.provider.timeout_secs, 30);
    assert_eq!(config.provider.max_output_tokens, 400);
    assert_eq!(config.budget.daily_calls, 20);
    assert_eq!(config.budget.daily_tokens, 100_000);
    assert_eq!(config.budget.per_item_cooldown_secs, 600);
    assert!(config.endpoint().is_ok());
}

#[test]
fn settings_are_read_and_unknown_keys_are_denied() {
    let config = load("[provider]\nenabled = true\nmodel = \"qwen-small\"\ntimeout_secs = 5\n[budget]\ndaily_calls = 3\n").unwrap();
    assert!(config.provider.enabled);
    assert_eq!(config.provider.model, "qwen-small");
    assert_eq!(config.budget.daily_calls, 3);
    assert!(load("[provider]\napi_key = \"x\"\n").is_err());
    assert!(load("[budget]\nmoney = 5\n").is_err());
    assert!(load("surprise = 1\n").is_err());
    assert!(load("[provider]\nkind = \"other\"\n").is_err());
}

#[test]
fn limits_are_enforced() {
    for bad in [
        "[provider]\ntimeout_secs = 0\n",
        "[provider]\ntimeout_secs = 121\n",
        "[provider]\nmax_output_tokens = 15\n",
        "[provider]\nmax_output_tokens = 1001\n",
        "[provider]\nmodel = \"has space\"\n",
        "[provider]\nmodel = \"\"\n",
        "[budget]\ndaily_calls = 1001\n",
        "[budget]\ndaily_tokens = 10000001\n",
        "[budget]\nper_item_cooldown_secs = 86401\n",
    ] {
        assert!(load(bad).is_err(), "{bad}");
    }
    assert!(load("[budget]\ndaily_calls = 1000\ndaily_tokens = 10000000\nper_item_cooldown_secs = 86400\n[provider]\ntimeout_secs = 120\nmax_output_tokens = 1000\n").is_ok());
    assert!(load("[budget]\nper_item_cooldown_secs = 0\ndaily_calls = 0\n").is_ok());
}

#[test]
fn a_remote_endpoint_is_refused_with_a_clear_message() {
    let err = load("[provider]\nendpoint = \"https://api.example.com/v1/chat/completions\"\n")
        .unwrap_err();
    assert!(err
        .to_string()
        .contains("remote model endpoints are not enabled in this release"));
    assert!(!err.to_string().contains("example.com"));
}

#[test]
fn the_file_must_be_small_regular_and_not_a_link() {
    assert!(matches!(
        load(&format!("# {}\n", "x".repeat(17 * 1024))),
        Err(ConfigError::TooLarge)
    ));
    let dir = state();
    let real = dir.path().join("real.toml");
    fs::write(&real, "").unwrap();
    symlink(&real, dir.path().join("config.toml")).unwrap();
    assert!(matches!(
        Config::load(dir.path()),
        Err(ConfigError::NotRegular)
    ));
    let dir = state();
    fs::create_dir(dir.path().join("config.toml")).unwrap();
    assert!(Config::load(dir.path()).is_err());
}

#[test]
fn loopback_https_is_allowed_and_names_are_not_resolved() {
    assert!(Endpoint::parse("https://127.0.0.1:8443/v1/chat/completions").is_ok());
    assert!(Endpoint::parse("http://localhost:8091/v1/chat/completions").is_ok());
    assert!(Endpoint::parse("http://localhost.evil.test/v1/chat/completions").is_err());
}
