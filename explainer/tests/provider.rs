mod common;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use common::{completion, http, ok_json, serve};
use oxidepm_adapter_explainer::{
    Endpoint, ModelReply, ModelRequest, OpenAiCompat, Provider, ProviderError, ScriptedProvider,
    MAX_REPLY_CONTENT,
};
use serde_json::{json, Value};

fn request() -> ModelRequest {
    ModelRequest {
        system: "system text",
        user: "{\"bundle\":true}".to_owned(),
        max_output_tokens: 123,
        timeout: Duration::from_secs(5),
    }
}

fn client(endpoint: &str, timeout: Duration) -> OpenAiCompat {
    OpenAiCompat::new(&Endpoint::parse(endpoint).unwrap(), "local-model", timeout).unwrap()
}

#[tokio::test]
async fn a_valid_reply_is_parsed_with_its_usage() {
    let server = serve(|_| ok_json(&completion("hello")));
    let reply = client(&server.endpoint(), Duration::from_secs(5))
        .complete(&request())
        .await
        .unwrap();
    assert_eq!(reply.content, "hello");
    assert!(!reply.truncated);
    assert_eq!(reply.tokens_in, Some(120));
    assert_eq!(reply.tokens_out, Some(33));
}

#[tokio::test]
async fn a_reply_without_usage_has_none() {
    let body = json!({"choices": [{"message": {"content": "x"}}]}).to_string();
    let server = serve(move |_| ok_json(&body));
    let reply = client(&server.endpoint(), Duration::from_secs(5))
        .complete(&request())
        .await
        .unwrap();
    assert_eq!((reply.tokens_in, reply.tokens_out), (None, None));
}

#[tokio::test]
async fn the_request_body_and_headers_are_exactly_as_planned() {
    let server = serve(|_| ok_json(&completion("hello")));
    client(&server.endpoint(), Duration::from_secs(5))
        .complete(&request())
        .await
        .unwrap();
    let raw = server.first_request();
    let text = String::from_utf8(raw).unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("POST /v1/chat/completions HTTP/1.1"));
    let names: BTreeSet<String> = head
        .lines()
        .skip(1)
        .map(|l| l.split(':').next().unwrap().to_ascii_lowercase())
        .collect();
    let allowed: BTreeSet<String> = [
        "host",
        "content-length",
        "content-type",
        "accept",
        "user-agent",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(names, allowed, "headers: {head}");
    let agent = head
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("user-agent:"))
        .unwrap();
    assert!(agent.contains("oxidepm-explainer/"));
    let sent: Value = serde_json::from_str(body).unwrap();
    assert_eq!(
        sent,
        json!({
            "model": "local-model",
            "messages": [
                {"role": "system", "content": "system text"},
                {"role": "user", "content": "{\"bundle\":true}"},
            ],
            "max_tokens": 123,
            "temperature": 0,
            "stream": false,
        })
    );
}

#[tokio::test]
async fn an_error_status_is_an_error_without_the_body() {
    let server = serve(|_| http("500 Internal Server Error", "", "secret-details"));
    let err = client(&server.endpoint(), Duration::from_secs(5))
        .complete(&request())
        .await
        .unwrap_err();
    assert_eq!(err, ProviderError::BadStatus(500));
    let shown = err.to_string();
    assert!(!shown.contains("secret") && !shown.contains("127.0.0.1") && !shown.contains("http"));
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let target = serve(|_| ok_json(&completion("elsewhere")));
    let to = format!("http://127.0.0.1:{}/v1/chat/completions", target.port());
    let first = serve(move |_| http("302 Found", &format!("Location: {to}\r\n"), ""));
    let err = client(&first.endpoint(), Duration::from_secs(5))
        .complete(&request())
        .await
        .unwrap_err();
    assert_eq!(err, ProviderError::BadStatus(302));
    assert_eq!(first.connections(), 1);
    assert_eq!(target.connections(), 0);
}

#[tokio::test]
async fn a_redirect_to_another_host_name_is_not_followed() {
    let first = serve(|_| {
        http(
            "307 Temporary Redirect",
            "Location: http://example.invalid/v1/x\r\n",
            "",
        )
    });
    let err = client(&first.endpoint(), Duration::from_secs(5))
        .complete(&request())
        .await
        .unwrap_err();
    assert_eq!(err, ProviderError::BadStatus(307));
}

#[tokio::test]
async fn a_body_over_64_kib_is_refused() {
    let big = "x".repeat(70 * 1024);
    let server = serve(move |_| ok_json(&completion(&big)));
    let err = client(&server.endpoint(), Duration::from_secs(5))
        .complete(&request())
        .await
        .unwrap_err();
    assert_eq!(err, ProviderError::TooLarge);
}

#[tokio::test]
async fn a_body_without_a_length_is_cut_at_the_cap() {
    let server = serve(|_| {
        let mut out = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
        out.extend(std::iter::repeat(b'a').take(200 * 1024));
        out
    });
    let err = client(&server.endpoint(), Duration::from_secs(5))
        .complete(&request())
        .await
        .unwrap_err();
    assert_eq!(err, ProviderError::TooLarge);
}

#[tokio::test]
async fn long_content_under_the_body_cap_is_cut_and_flagged() {
    let content = "é".repeat(12 * 1024);
    assert!(content.len() > MAX_REPLY_CONTENT);
    let server = serve(move |_| ok_json(&completion(&content)));
    let reply = client(&server.endpoint(), Duration::from_secs(5))
        .complete(&request())
        .await
        .unwrap();
    assert!(reply.truncated);
    assert!(reply.content.len() <= MAX_REPLY_CONTENT);
}

#[tokio::test]
async fn a_slow_reply_hits_the_timeout() {
    let server = serve(|_| {
        std::thread::sleep(Duration::from_secs(3));
        ok_json(&completion("late"))
    });
    let mut req = request();
    req.timeout = Duration::from_millis(300);
    let started = Instant::now();
    let err = client(&server.endpoint(), Duration::from_secs(10))
        .complete(&req)
        .await
        .unwrap_err();
    assert_eq!(err, ProviderError::Timeout);
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn a_closed_port_is_refused() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let err = client(
        &format!("http://127.0.0.1:{port}/v1/chat/completions"),
        Duration::from_secs(5),
    )
    .complete(&request())
    .await
    .unwrap_err();
    assert_eq!(err, ProviderError::Refused);
}

#[tokio::test]
async fn replies_in_the_wrong_shape_are_bad_bodies() {
    for body in [
        "not json".to_owned(),
        "{}".to_owned(),
        json!({"choices": []}).to_string(),
        json!({"choices": [{"message": {"content": null}}]}).to_string(),
        json!({"choices": [{"message": {"content": 5}}]}).to_string(),
        json!({"choices": [{"message": {}}]}).to_string(),
    ] {
        let shown = body.clone();
        let server = serve(move |_| ok_json(&body));
        let err = client(&server.endpoint(), Duration::from_secs(5))
            .complete(&request())
            .await
            .unwrap_err();
        assert_eq!(err, ProviderError::BadBody, "{shown}");
    }
}

#[tokio::test]
async fn the_name_localhost_reaches_the_loopback_server() {
    let server = serve(|_| ok_json(&completion("hi")));
    let url = format!("http://localhost:{}/v1/chat/completions", server.port());
    let reply = client(&url, Duration::from_secs(5))
        .complete(&request())
        .await
        .unwrap();
    assert_eq!(reply.content, "hi");
}

#[tokio::test]
async fn the_scripted_provider_counts_and_replays() {
    let provider = ScriptedProvider::new();
    provider
        .push(Ok(ModelReply::new("one").with_usage(5, 6)))
        .push(Err(ProviderError::Timeout));
    let a = provider.complete(&request()).await.unwrap();
    assert_eq!(
        (a.content.as_str(), a.tokens_in, a.tokens_out),
        ("one", Some(5), Some(6))
    );
    assert_eq!(
        provider.complete(&request()).await,
        Err(ProviderError::Timeout)
    );
    // an empty queue is a refusal, not a panic
    assert_eq!(
        provider.complete(&request()).await,
        Err(ProviderError::Refused)
    );
    assert_eq!(provider.calls(), 3);
    assert_eq!(provider.requests().len(), 3);
}

#[tokio::test]
async fn the_scripted_provider_can_delay() {
    let provider = ScriptedProvider::new().with_delay(Duration::from_millis(150));
    provider.push_text("x");
    let started = Instant::now();
    provider.complete(&request()).await.unwrap();
    assert!(started.elapsed() >= Duration::from_millis(140));
}

#[test]
fn error_text_never_holds_a_url_header_key_or_body() {
    for err in [
        ProviderError::Timeout,
        ProviderError::Refused,
        ProviderError::BadStatus(404),
        ProviderError::TooLarge,
        ProviderError::BadBody,
        ProviderError::NotAllowed,
    ] {
        let text = err.to_string().to_ascii_lowercase();
        for word in ["http", "://", "bearer", "authorization", "key", "127.0.0.1"] {
            assert!(!text.contains(word), "{text}");
        }
    }
}

#[test]
fn long_content_is_cut_on_a_character_boundary() {
    let reply = ModelReply::new("é".repeat(MAX_REPLY_CONTENT));
    assert!(reply.truncated);
    assert!(reply.content.len() <= MAX_REPLY_CONTENT);
    assert!(!ModelReply::new("short").truncated);
}
