//! Settings for the remote provider. Nothing here opens a connection.

use oxidepm_adapter_explainer::{Config, Effort, Kind};

const CANARY: &str = "canary-key-5f0c2e9d7a41";

fn remote(extra: &str) -> String {
    format!(
        "[provider]\nenabled = true\nkind = \"anthropic-messages\"\n\
         endpoint = \"https://api.anthropic.com/v1/messages\"\n\
         model = \"claude-haiku-5-5\"\nconfirm_remote = \"api.anthropic.com\"\n\
         price_in_micro_usd_per_mtok = 100000\nprice_out_micro_usd_per_mtok = 500000\n{extra}"
    )
}

fn without(text: &str, line: &str) -> String {
    assert!(text.contains(line), "{line}");
    text.replace(line, "")
}

fn refused(text: &str) -> String {
    match Config::parse(text) {
        Ok(_) => panic!("accepted:\n{text}"),
        Err(err) => err.to_string(),
    }
}

#[test]
fn a_complete_remote_setting_is_accepted() {
    let config = Config::parse(&remote("")).unwrap();
    assert_eq!(config.provider.kind, Kind::AnthropicMessages);
    assert_eq!(config.provider.model, "claude-haiku-5-5");
    assert_eq!(config.provider.confirm_remote, "api.anthropic.com");
    assert_eq!(config.provider.price_in_micro_usd_per_mtok, 100_000);
    assert_eq!(config.provider.price_out_micro_usd_per_mtok, 500_000);
    assert_eq!(config.budget.monthly_micro_usd, 5_000_000);
    assert_eq!(config.destination().unwrap(), "api.anthropic.com:443");
    let explicit_port = remote("").replace(
        "https://api.anthropic.com/v1/messages",
        "https://api.anthropic.com:443/v1/messages",
    );
    assert!(Config::parse(&explicit_port).is_ok());
}

#[test]
fn the_defaults_stay_on_this_machine_with_a_five_dollar_monthly_cap() {
    let config = Config::default();
    assert_eq!(config.provider.kind, Kind::ChatCompletions);
    assert!(!config.provider.enabled);
    assert_eq!(config.provider.confirm_remote, "");
    assert_eq!(config.provider.price_in_micro_usd_per_mtok, 0);
    assert_eq!(config.provider.price_out_micro_usd_per_mtok, 0);
    assert_eq!(config.budget.monthly_micro_usd, 5_000_000);
    assert_eq!(config.destination().unwrap(), "127.0.0.1:8091");
}

#[test]
fn plain_http_is_refused_for_the_remote_kind() {
    let text = remote("").replace("https://api.anthropic.com", "http://api.anthropic.com");
    assert!(refused(&text).contains("must use https"));
}

#[test]
fn a_host_outside_the_manifest_list_is_refused() {
    for host in [
        "api.example.com",
        "api.anthropic.com.evil.test",
        "127.0.0.1",
        "localhost",
        "[::1]",
    ] {
        let text = remote("")
            .replace("https://api.anthropic.com/", &format!("https://{host}/"))
            .replace(
                "confirm_remote = \"api.anthropic.com\"",
                &format!("confirm_remote = \"{host}\""),
            );
        let err = refused(&text);
        assert!(
            err.contains("not in the adapter's host list"),
            "{host}: {err}"
        );
        assert!(!err.contains("example") && !err.contains("evil"), "{err}");
    }
}

#[test]
fn the_endpoint_shape_is_fixed() {
    for (from, to, why) in [
        (
            "/v1/messages",
            "/v1/chat/completions",
            "path must be /v1/messages",
        ),
        (
            "/v1/messages",
            "/v1/messages?beta=true",
            "query or a fragment",
        ),
        (
            "https://api",
            "https://user:pw@api",
            "user name or password",
        ),
        (
            "api.anthropic.com/",
            "api.anthropic.com:8443/",
            "default https port",
        ),
    ] {
        let err = refused(&remote("").replace(from, to));
        assert!(err.contains(why), "{to}: {err}");
    }
}

#[test]
fn the_typed_confirmation_must_name_the_exact_host() {
    let missing = without(&remote(""), "confirm_remote = \"api.anthropic.com\"\n");
    assert!(refused(&missing).contains("confirm_remote"));
    for other in [
        "yes",
        "API.ANTHROPIC.COM",
        "api.anthropic.com.",
        "anthropic.com",
    ] {
        let text = remote("").replace(
            "confirm_remote = \"api.anthropic.com\"",
            &format!("confirm_remote = \"{other}\""),
        );
        assert!(refused(&text).contains("confirm_remote"), "{other}");
    }
}

#[test]
fn both_prices_are_required_and_above_zero() {
    for (line, zero) in [
        (
            "price_in_micro_usd_per_mtok = 100000\n",
            "price_in_micro_usd_per_mtok = 0\n",
        ),
        (
            "price_out_micro_usd_per_mtok = 500000\n",
            "price_out_micro_usd_per_mtok = 0\n",
        ),
    ] {
        assert!(refused(&without(&remote(""), line)).contains("price"));
        assert!(refused(&remote("").replace(line, zero)).contains("price"));
    }
}

#[test]
fn the_model_must_be_named_for_the_remote_kind() {
    let text = without(&remote(""), "model = \"claude-haiku-5-5\"\n");
    assert!(refused(&text).contains("model"));
    let local = remote("").replace("model = \"claude-haiku-5-5\"", "model = \"local\"");
    assert!(refused(&local).contains("model must be set"));
}

#[test]
fn the_monthly_cap_is_bounded_and_zero_is_a_valid_setting() {
    let zero = Config::parse(&remote("[budget]\nmonthly_micro_usd = 0\n")).unwrap();
    assert_eq!(zero.budget.monthly_micro_usd, 0);
    assert!(Config::parse(&remote("[budget]\nmonthly_micro_usd = 50000000\n")).is_ok());
    assert!(
        refused(&remote("[budget]\nmonthly_micro_usd = 50000001\n")).contains("monthly_micro_usd")
    );
    assert!(Config::parse("[budget]\nmonthly_micro_usd = 50000001\n").is_err());
}

#[test]
fn a_key_in_the_settings_file_is_refused_without_repeating_it() {
    for text in [
        remote("").replace("[provider]\n", &format!("[provider]\nkey = \"{CANARY}\"\n")),
        remote("").replace(
            "[provider]\n",
            &format!("[provider]\napi_key = \"{CANARY}\"\n"),
        ),
        format!("key = \"{CANARY}\"\n"),
    ] {
        let err = refused(&text);
        assert!(!err.contains(CANARY), "{err}");
    }
}

#[test]
fn only_the_remote_kind_allows_up_to_4000_output_tokens() {
    let line = |tokens: u32| format!("max_output_tokens = {tokens}\n");
    for tokens in [16, 1000, 1001, 4000] {
        let config = Config::parse(&remote(&line(tokens))).unwrap();
        assert_eq!(config.provider.max_output_tokens, tokens);
    }
    for tokens in [15, 4001] {
        let err = refused(&remote(&line(tokens)));
        assert!(
            err.contains("max_output_tokens must be 16 to 4000"),
            "{err}"
        );
    }
    let local = |tokens: u32| format!("[provider]\n{}", line(tokens));
    assert!(Config::parse(&local(1000)).is_ok());
    for tokens in [15, 1001, 4000] {
        let err = refused(&local(tokens));
        assert!(
            err.contains("max_output_tokens must be 16 to 1000"),
            "{err}"
        );
    }
}

#[test]
fn effort_is_low_unless_set_to_medium_or_high() {
    let effort = |extra: &str| Config::parse(&remote(extra)).unwrap().provider.effort;
    assert_eq!(effort(""), Effort::Low);
    assert_eq!(effort("effort = \"low\"\n"), Effort::Low);
    assert_eq!(effort("effort = \"medium\"\n"), Effort::Medium);
    assert_eq!(effort("effort = \"high\"\n"), Effort::High);
}

#[test]
fn an_unknown_effort_is_refused() {
    for value in ["\"xhigh\"", "\"max\"", "\"Low\"", "\"\"", "1"] {
        let line = format!("effort = {value}\n");
        refused(&remote(&line));
        refused(&format!("[provider]\n{line}"));
    }
    let err = refused(&remote("effort = \"max\"\n"));
    assert!(err.contains("`low`, `medium`, `high`"), "{err}");
}

#[test]
fn the_loopback_kind_accepts_effort_and_does_not_use_it() {
    let config = Config::parse("[provider]\neffort = \"high\"\n").unwrap();
    assert_eq!(config.provider.kind, Kind::ChatCompletions);
}

#[test]
fn the_loopback_kind_keeps_its_own_rules() {
    let config = Config::parse("[provider]\nkind = \"chat-completions\"\n").unwrap();
    assert_eq!(config.provider.kind, Kind::ChatCompletions);
    let err = refused(
        "[provider]\nkind = \"chat-completions\"\nendpoint = \"https://api.anthropic.com/v1/messages\"\n",
    );
    assert!(
        err.contains("remote model endpoints use the anthropic-messages kind"),
        "{err}"
    );
}
