//! The remote request is built without a network: exact method, URL, headers and body, and the
//! key only in its one header. Nothing here connects anywhere.

use std::time::Duration;

use oxidepm_adapter_explainer::{
    AnthropicClient, Effort, HttpRequest, ModelRequest, ProviderError, RemoteEndpoint,
    ANTHROPIC_VERSION,
};
use serde_json::json;

const CANARY: &str = "canary-key-8d1f3b6a92ce";

fn request() -> ModelRequest {
    ModelRequest {
        system: "system text",
        user: "{\"bundle\":true}".to_owned(),
        max_output_tokens: 123,
        timeout: Duration::from_secs(5),
    }
}

fn endpoint() -> RemoteEndpoint {
    RemoteEndpoint::parse("https://api.anthropic.com/v1/messages").unwrap()
}

fn build(effort: Effort) -> HttpRequest {
    AnthropicClient::build_request(&endpoint(), "claude-haiku-5-5", effort, &request(), CANARY)
}

#[test]
fn the_request_is_exactly_as_planned() {
    let built = build(Effort::Low);
    assert_eq!(built.method, "POST");
    assert_eq!(built.url.as_str(), "https://api.anthropic.com/v1/messages");
    assert_eq!(
        built.headers,
        vec![
            ("x-api-key", CANARY.to_owned()),
            ("anthropic-version", "2026-10-21".to_owned()),
            ("content-type", "application/json".to_owned()),
        ]
    );
    assert_eq!(ANTHROPIC_VERSION, "2026-10-21");
    assert_eq!(
        built.body,
        json!({
            "model": "claude-haiku-5-5",
            "max_tokens": 123,
            "system": "system text",
            "messages": [{"role": "user", "content": "{\"bundle\":true}"}],
            "output_config": {"effort": "low"},
        })
    );
    let keys: Vec<&String> = built.body.as_object().unwrap().keys().collect();
    assert_eq!(
        keys.len(),
        5,
        "no sampling, thinking, tools or streaming fields"
    );
}

#[test]
fn the_request_names_the_chosen_effort() {
    for (effort, name) in [
        (Effort::Low, "low"),
        (Effort::Medium, "medium"),
        (Effort::High, "high"),
    ] {
        assert_eq!(build(effort).body["output_config"], json!({"effort": name}));
    }
}

#[test]
fn the_key_appears_only_in_its_header_value() {
    let built = build(Effort::Low);
    assert!(!built.url.as_str().contains(CANARY));
    assert!(!built.body.to_string().contains(CANARY));
    let holding: Vec<&str> = built
        .headers
        .iter()
        .filter(|(name, value)| name.contains(CANARY) || value.contains(CANARY))
        .map(|(name, _)| *name)
        .collect();
    assert_eq!(holding, ["x-api-key"]);
    let shown = format!("{built:?}");
    assert!(!shown.contains(CANARY), "{shown}");
    assert!(shown.contains("x-api-key"), "{shown}");
}

#[test]
fn the_preview_body_holds_no_key() {
    let body = AnthropicClient::request_body("claude-haiku-5-5", Effort::Low, &request());
    let built = build(Effort::Low);
    assert_eq!(body, built.body);
}

#[test]
fn no_provider_error_text_names_a_key_or_the_variable_value() {
    for err in [
        ProviderError::Timeout,
        ProviderError::Refused,
        ProviderError::BadStatus(401),
        ProviderError::TooLarge,
        ProviderError::BadBody,
        ProviderError::NotAllowed,
        ProviderError::NoKey,
        ProviderError::ModelRefused,
        ProviderError::OutputLimit,
    ] {
        let text = err.to_string();
        assert!(!text.contains(CANARY), "{text}");
        assert!(!text.contains("api.anthropic.com"), "{text}");
        assert!(!err.label().is_empty());
    }
    assert!(ProviderError::NoKey
        .to_string()
        .contains("OXIDEPM_EXPLAINER_API_KEY"));
    assert_eq!(ProviderError::NoKey.label(), "no_key");
    assert_eq!(ProviderError::ModelRefused.label(), "model_refused");
    assert_eq!(ProviderError::OutputLimit.label(), "output_limit");
}

#[test]
fn a_client_for_the_remote_host_is_built_without_connecting() {
    let client = AnthropicClient::new(
        &endpoint(),
        "claude-haiku-5-5",
        Effort::Low,
        Duration::from_secs(5),
    );
    assert!(client.is_ok());
}
