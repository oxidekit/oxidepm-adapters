//! The remote provider: Anthropic's Messages API on the hosts the manifest lists.
//!
//! The host list comes from the adapter's own manifest at build time, so the code and the
//! permission a user accepts cannot drift apart.

use std::fmt;
use std::sync::LazyLock;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use url::Url;

use crate::config::Effort;
use crate::provider::{
    classify, ModelReply, ModelRequest, Provider, ProviderError, MAX_RESPONSE_BYTES,
};

/// The environment variable that holds the API key. The key is never read from a file.
pub const API_KEY_VAR: &str = "OXIDEPM_EXPLAINER_API_KEY";

/// Names in the manifest's host list that only reach this machine.
const LOOPBACK_NAMES: [&str; 3] = ["127.0.0.1", "localhost", "::1"];

static REMOTE_HOSTS: LazyLock<Vec<String>> = LazyLock::new(|| {
    let manifest: serde_json::Value = serde_json::from_str(include_str!("../manifest.json"))
        .expect("the adapter manifest is valid JSON");
    manifest["permissions"]["network"]["hosts"]
        .as_array()
        .expect("the adapter manifest lists its hosts")
        .iter()
        .map(|host| {
            host.as_str()
                .expect("every manifest host is a string")
                .to_owned()
        })
        .filter(|host| !LOOPBACK_NAMES.contains(&host.as_str()))
        .collect()
});

/// The remote hosts a provider may connect to: the manifest's hosts minus the loopback names.
pub fn remote_hosts() -> &'static [String] {
    &REMOTE_HOSTS
}

/// The only path the remote provider posts to.
pub const MESSAGES_PATH: &str = "/v1/messages";

/// Why a remote endpoint was refused. The text never repeats the endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteEndpointError {
    NotAUrl,
    NotHttps,
    Credentials,
    QueryOrFragment,
    Port,
    HostNotAllowed,
    Path,
}

impl fmt::Display for RemoteEndpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotAUrl => "the remote model endpoint is not a valid URL",
            Self::NotHttps => "the remote model endpoint must use https",
            Self::Credentials => {
                "the remote model endpoint must not contain a user name or password"
            }
            Self::QueryOrFragment => {
                "the remote model endpoint must not have a query or a fragment"
            }
            Self::Port => "the remote model endpoint must use the default https port",
            Self::HostNotAllowed => {
                "the remote model endpoint host is not in the adapter's host list"
            }
            Self::Path => "the remote model endpoint path must be /v1/messages",
        })
    }
}

impl std::error::Error for RemoteEndpointError {}

/// A remote endpoint that passed validation: https on the default port, a host from the
/// manifest list, and the Messages API path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteEndpoint {
    url: Url,
}

impl RemoteEndpoint {
    pub fn parse(text: &str) -> Result<Self, RemoteEndpointError> {
        let url = Url::parse(text).map_err(|_| RemoteEndpointError::NotAUrl)?;
        if url.scheme() != "https" {
            return Err(RemoteEndpointError::NotHttps);
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(RemoteEndpointError::Credentials);
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(RemoteEndpointError::QueryOrFragment);
        }
        // The URL parser drops an explicit default port, so any port left is another one.
        if url.port().is_some() {
            return Err(RemoteEndpointError::Port);
        }
        if !host_allowed(&url) {
            return Err(RemoteEndpointError::HostNotAllowed);
        }
        if url.path() != MESSAGES_PATH {
            return Err(RemoteEndpointError::Path);
        }
        Ok(Self { url })
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    /// The host name, one of `remote_hosts()`.
    pub fn host(&self) -> &str {
        self.url.host_str().unwrap_or("")
    }
}

/// True when the URL names, as a domain, exactly one of the manifest's remote hosts.
fn host_allowed(url: &Url) -> bool {
    matches!(url.host(), Some(url::Host::Domain(name)) if remote_hosts().iter().any(|h| h == name))
}

/// The API version sent with every request.
pub const ANTHROPIC_VERSION: &str = "2026-10-21";
/// The longest key accepted from the environment.
const MAX_KEY_BYTES: usize = 512;
const REMOTE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// One request, fully built and not yet sent. `Debug` hides the key.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: &'static str,
    pub url: Url,
    /// In the order they are sent. The key is only in the `x-api-key` value.
    pub headers: Vec<(&'static str, String)>,
    pub body: serde_json::Value,
}

impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(name, value)| {
                if *name == "x-api-key" {
                    (*name, "<hidden>")
                } else {
                    (*name, value.as_str())
                }
            })
            .collect();
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &self.url.as_str())
            .field("headers", &headers)
            .field("body", &self.body)
            .finish()
    }
}

/// Read the key from the environment now. Missing, empty, overlong or not a single token is
/// `NoKey`; the value itself is never part of an error.
fn api_key() -> Result<String, ProviderError> {
    let key = std::env::var(API_KEY_VAR).map_err(|_| ProviderError::NoKey)?;
    let usable =
        !key.is_empty() && key.len() <= MAX_KEY_BYTES && key.bytes().all(|b| b.is_ascii_graphic());
    if usable {
        Ok(key)
    } else {
        Err(ProviderError::NoKey)
    }
}

/// True when the key variable holds a usable key. The value is not returned.
pub fn api_key_is_set() -> bool {
    api_key().is_ok()
}

/// Client for Anthropic's Messages API on a host from the manifest list.
pub struct AnthropicClient {
    client: reqwest::Client,
    url: Url,
    model: String,
    effort: Effort,
    /// Off only for the loopback test server inside this crate's unit tests.
    check_host: bool,
}

#[derive(Deserialize)]
struct MessagesReply {
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    content: Vec<ContentBlock>,
    #[serde(default)]
    usage: Option<MessagesUsage>,
}

#[derive(Deserialize)]
struct ContentBlock {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Deserialize)]
struct MessagesUsage {
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
}

impl AnthropicClient {
    /// Takes an endpoint that already passed validation. Building the client connects nowhere.
    pub fn new(
        endpoint: &RemoteEndpoint,
        model: &str,
        effort: Effort,
        timeout: Duration,
    ) -> Result<Self, ProviderError> {
        let client = Self::builder(timeout)
            .https_only(true)
            .build()
            .map_err(|_| ProviderError::NotAllowed)?;
        Ok(Self {
            client,
            url: endpoint.url().clone(),
            model: model.to_owned(),
            effort,
            check_host: true,
        })
    }

    /// A client for a plain-http server on 127.0.0.1, for the unit tests in this crate only.
    /// It skips the host list and the https rule; everything else is the same.
    #[cfg(test)]
    pub(crate) fn for_loopback_test(
        url: Url,
        model: &str,
        effort: Effort,
        timeout: Duration,
    ) -> Self {
        let client = Self::builder(timeout)
            .build()
            .expect("a test client builds");
        Self {
            client,
            url,
            model: model.to_owned(),
            effort,
            check_host: false,
        }
    }

    /// Settings shared by every client: proxy settings in the environment are ignored, redirects
    /// are never followed, and both the connection and the whole call have a deadline.
    fn builder(timeout: Duration) -> reqwest::ClientBuilder {
        oxidepm_fetch::http_client_builder()
            .no_proxy()
            .connect_timeout(REMOTE_CONNECT_TIMEOUT.min(timeout))
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("oxidepm-explainer/", env!("CARGO_PKG_VERSION")))
    }

    /// The JSON body for a request. It holds no key, so it is safe to measure and show.
    pub fn request_body(model: &str, effort: Effort, request: &ModelRequest) -> serde_json::Value {
        serde_json::json!({
            "model": model,
            "max_tokens": request.max_output_tokens,
            "system": request.system,
            "messages": [{"role": "user", "content": request.user}],
            "output_config": {"effort": effort.as_str()},
        })
    }

    /// The exact request for an endpoint, without creating a client or connecting.
    pub fn build_request(
        endpoint: &RemoteEndpoint,
        model: &str,
        effort: Effort,
        request: &ModelRequest,
        key: &str,
    ) -> HttpRequest {
        Self::build_for(endpoint.url(), model, effort, request, key)
    }

    fn build_for(
        url: &Url,
        model: &str,
        effort: Effort,
        request: &ModelRequest,
        key: &str,
    ) -> HttpRequest {
        HttpRequest {
            method: "POST",
            url: url.clone(),
            headers: vec![
                ("x-api-key", key.to_owned()),
                ("anthropic-version", ANTHROPIC_VERSION.to_owned()),
                ("content-type", "application/json".to_owned()),
            ],
            body: Self::request_body(model, effort, request),
        }
    }

    /// Send a built request and read the reply. The host is checked against the manifest list
    /// before anything connects.
    async fn send(
        &self,
        built: HttpRequest,
        timeout: Duration,
    ) -> Result<ModelReply, ProviderError> {
        if self.check_host && !host_allowed(&built.url) {
            return Err(ProviderError::NotAllowed);
        }
        let body = serde_json::to_string(&built.body).map_err(|_| ProviderError::BadBody)?;
        if oxidepm_adapter_sentinel::shapes::contains_secret_or_canary(&body) {
            return Err(ProviderError::NotAllowed);
        }
        let body = body.into_bytes();
        let mut headers = reqwest::header::HeaderMap::new();
        for (name, value) in &built.headers {
            let mut value =
                reqwest::header::HeaderValue::from_str(value).map_err(|_| ProviderError::NoKey)?;
            if *name == "x-api-key" {
                value.set_sensitive(true);
            }
            headers.insert(*name, value);
        }
        let mut response = self
            .client
            .post(built.url)
            .timeout(timeout)
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(|e| classify(&e))?;
        let status = response.status();
        if !status.is_success() {
            return Err(ProviderError::BadStatus(status.as_u16()));
        }
        // Stream and cut: the length the server announces is not trusted.
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| classify(&e))? {
            if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(ProviderError::TooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        parse_reply(&bytes)
    }
}

/// Read a Messages reply: the stop reason first, then the text blocks and the usage.
fn parse_reply(bytes: &[u8]) -> Result<ModelReply, ProviderError> {
    let parsed: MessagesReply =
        serde_json::from_slice(bytes).map_err(|_| ProviderError::BadBody)?;
    match parsed.stop_reason.as_deref() {
        Some("end_turn" | "stop_sequence") => {}
        Some("refusal") => return Err(ProviderError::ModelRefused),
        Some("max_tokens") => return Err(ProviderError::OutputLimit),
        _ => return Err(ProviderError::BadBody),
    }
    let mut text = String::new();
    let mut found = false;
    for block in parsed.content.into_iter().filter(|b| b.kind == "text") {
        text.push_str(&block.text.ok_or(ProviderError::BadBody)?);
        found = true;
    }
    if !found {
        return Err(ProviderError::BadBody);
    }
    let mut reply = ModelReply::new(text);
    if let Some(usage) = parsed.usage {
        reply.tokens_in = usage.input_tokens;
        reply.tokens_out = usage.output_tokens;
    }
    Ok(reply)
}

#[async_trait]
impl Provider for AnthropicClient {
    fn ready(&self) -> Result<(), ProviderError> {
        api_key().map(|_| ())
    }

    async fn complete(&self, request: &ModelRequest) -> Result<ModelReply, ProviderError> {
        // The key is read now, at call time, and only ever placed in its header.
        let key = api_key()?;
        let built = Self::build_for(&self.url, &self.model, self.effort, request, &key);
        drop(key);
        self.send(built, request.timeout).await
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;

    const CANARY: &str = "canary-key-3e7a90c4b1d2";

    /// Tests that read or change the key variable take this first.
    static ENV: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn set_key(value: Option<&str>) {
        // Every test in this process that touches the variable holds `ENV`.
        match value {
            Some(value) => std::env::set_var(API_KEY_VAR, value),
            None => std::env::remove_var(API_KEY_VAR),
        }
    }

    struct Server {
        port: u16,
        connections: Arc<AtomicUsize>,
        requests: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl Server {
        fn url(&self, path: &str) -> Url {
            Url::parse(&format!("http://127.0.0.1:{}{path}", self.port)).unwrap()
        }

        fn connections(&self) -> usize {
            self.connections.load(Ordering::SeqCst)
        }

        fn first_request(&self) -> String {
            String::from_utf8(self.requests.lock().unwrap()[0].clone()).unwrap()
        }
    }

    fn read_request(stream: &mut TcpStream) -> Vec<u8> {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while let Ok(n) = stream.read(&mut chunk) {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                let len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if buf.len() >= pos + 4 + len {
                    break;
                }
            }
        }
        buf
    }

    /// A one-thread-per-connection HTTP server on 127.0.0.1 that answers with fixed bytes.
    fn serve(reply: Vec<u8>) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (c, r) = (connections.clone(), requests.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                c.fetch_add(1, Ordering::SeqCst);
                let request = read_request(&mut stream);
                r.lock().unwrap().push(request);
                let _ = stream.write_all(&reply);
                let _ = stream.flush();
            }
        });
        Server {
            port,
            connections,
            requests,
        }
    }

    fn http(status: &str, extra: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn ok_json(body: &serde_json::Value) -> Vec<u8> {
        http(
            "200 OK",
            "Content-Type: application/json\r\n",
            &body.to_string(),
        )
    }

    fn message(stop: &str, content: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "m",
            "content": content, "stop_reason": stop, "stop_details": null,
            "usage": {"input_tokens": 120, "output_tokens": 33},
        })
    }

    fn text(content: &str) -> serde_json::Value {
        message(
            "end_turn",
            serde_json::json!([{"type": "text", "text": content}]),
        )
    }

    fn request() -> ModelRequest {
        ModelRequest {
            system: "system text",
            user: "{\"bundle\":true}".to_owned(),
            max_output_tokens: 123,
            timeout: Duration::from_secs(5),
        }
    }

    fn client(server: &Server) -> AnthropicClient {
        AnthropicClient::for_loopback_test(
            server.url(MESSAGES_PATH),
            "claude-haiku-5-5",
            Effort::Medium,
            Duration::from_secs(5),
        )
    }

    #[tokio::test]
    async fn the_send_path_carries_the_key_from_the_environment_in_one_header() {
        let _env = ENV.lock().await;
        set_key(Some(CANARY));
        let proxy = serve(ok_json(&text("proxy was used")));
        let proxy_names = ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"];
        for name in proxy_names {
            // Only the tests that hold `ENV` build clients in this process.
            std::env::set_var(name, format!("http://127.0.0.1:{}", proxy.port));
        }
        let server = serve(ok_json(&text("hello")));
        let reply = client(&server).complete(&request()).await.unwrap();
        for name in proxy_names {
            std::env::remove_var(name);
        }
        set_key(None);
        assert_eq!(proxy.connections(), 0);
        assert_eq!(reply.content, "hello");
        assert_eq!((reply.tokens_in, reply.tokens_out), (Some(120), Some(33)));
        assert_eq!(server.connections(), 1);

        let raw = server.first_request();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("POST /v1/messages HTTP/1.1\r\n"), "{head}");
        let mut headers: Vec<(String, String)> = head
            .lines()
            .skip(1)
            .map(|line| {
                let (name, value) = line.split_once(':').unwrap();
                (name.to_ascii_lowercase(), value.trim().to_owned())
            })
            .collect();
        headers.sort();
        let names: Vec<&str> = headers.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            [
                "accept",
                "anthropic-version",
                "content-length",
                "content-type",
                "host",
                "user-agent",
                "x-api-key"
            ],
            "{head}"
        );
        let value = |name: &str| {
            headers
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.as_str())
                .unwrap()
        };
        assert_eq!(value("x-api-key"), CANARY);
        assert_eq!(value("anthropic-version"), "2026-10-21");
        assert_eq!(value("content-type"), "application/json");
        for (name, value) in &headers {
            assert!(name == "x-api-key" || !value.contains(CANARY), "{name}");
        }
        assert!(!body.contains(CANARY));
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(
            body["output_config"],
            serde_json::json!({"effort": "medium"})
        );
        assert_eq!(
            body,
            AnthropicClient::request_body("claude-haiku-5-5", Effort::Medium, &request())
        );
    }

    #[tokio::test]
    async fn without_a_usable_key_nothing_connects() {
        let _env = ENV.lock().await;
        let server = serve(ok_json(&text("hello")));
        let client = client(&server);
        for value in [
            None,
            Some(""),
            Some("two words"),
            Some("tab\tkey"),
            Some("line\n"),
        ] {
            set_key(value);
            assert_eq!(client.ready(), Err(ProviderError::NoKey), "{value:?}");
            assert_eq!(
                client.complete(&request()).await,
                Err(ProviderError::NoKey),
                "{value:?}"
            );
        }
        set_key(Some(&"k".repeat(MAX_KEY_BYTES + 1)));
        assert_eq!(client.ready(), Err(ProviderError::NoKey));
        set_key(None);
        assert_eq!(server.connections(), 0);
    }

    async fn outcome(reply: Vec<u8>) -> (Result<ModelReply, ProviderError>, usize) {
        let _env = ENV.lock().await;
        set_key(Some(CANARY));
        let server = serve(reply);
        let result = client(&server).complete(&request()).await;
        set_key(None);
        (result, server.connections())
    }

    #[tokio::test]
    async fn a_refusal_or_the_token_limit_is_an_error_and_never_an_answer() {
        let refusal = message(
            "refusal",
            serde_json::json!([{"type": "text", "text": "{\"severity\":\"warning\"}"}]),
        );
        assert_eq!(
            outcome(ok_json(&refusal)).await.0,
            Err(ProviderError::ModelRefused)
        );
        let cut = message(
            "max_tokens",
            serde_json::json!([{"type": "text", "text": "{\"severity\":"}]),
        );
        assert_eq!(
            outcome(ok_json(&cut)).await.0,
            Err(ProviderError::OutputLimit)
        );
        for stop in ["tool_use", "pause_turn", ""] {
            assert_eq!(
                outcome(ok_json(&message(
                    stop,
                    serde_json::json!([{"type": "text", "text": "x"}])
                )))
                .await
                .0,
                Err(ProviderError::BadBody),
                "{stop}"
            );
        }
        let mut no_stop = text("x");
        no_stop.as_object_mut().unwrap().remove("stop_reason");
        assert_eq!(
            outcome(ok_json(&no_stop)).await.0,
            Err(ProviderError::BadBody)
        );
    }

    #[tokio::test]
    async fn only_text_blocks_make_the_answer() {
        let mixed = message(
            "end_turn",
            serde_json::json!([
                {"type": "thinking", "thinking": "", "signature": "sig"},
                {"type": "text", "text": "{\"a\":"},
                {"type": "text", "text": "1}"},
            ]),
        );
        let reply = outcome(ok_json(&mixed)).await.0.unwrap();
        assert_eq!(reply.content, "{\"a\":1}");
        let none = message(
            "end_turn",
            serde_json::json!([{"type": "thinking", "thinking": "", "signature": "s"}]),
        );
        assert_eq!(outcome(ok_json(&none)).await.0, Err(ProviderError::BadBody));
    }

    #[tokio::test]
    async fn a_reply_without_usage_has_none() {
        let mut body = text("x");
        body.as_object_mut().unwrap().remove("usage");
        let reply = outcome(ok_json(&body)).await.0.unwrap();
        assert_eq!((reply.tokens_in, reply.tokens_out), (None, None));
    }

    #[tokio::test]
    async fn a_reply_over_64_kib_is_refused() {
        let big = text(&"x".repeat(MAX_RESPONSE_BYTES));
        assert_eq!(outcome(ok_json(&big)).await.0, Err(ProviderError::TooLarge));
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        let target = serve(ok_json(&text("moved")));
        let location = format!("Location: {}\r\n", target.url(MESSAGES_PATH));
        let (result, connections) = outcome(http("307 Temporary Redirect", &location, "")).await;
        assert_eq!(result, Err(ProviderError::BadStatus(307)));
        assert_eq!(connections, 1);
        assert_eq!(target.connections(), 0);
    }

    #[tokio::test]
    async fn an_error_reply_never_carries_the_key_or_the_body_into_the_error() {
        let body = format!(
            "{{\"type\":\"error\",\"error\":{{\"type\":\"authentication_error\",\"message\":\"bad key {CANARY}\"}}}}"
        );
        let (result, _) = outcome(http("401 Unauthorized", "", &body)).await;
        let err = result.unwrap_err();
        assert_eq!(err, ProviderError::BadStatus(401));
        let shown = format!("{err} {err:?}");
        assert!(
            !shown.contains(CANARY) && !shown.contains("authentication"),
            "{shown}"
        );
    }

    #[tokio::test]
    async fn the_host_list_is_checked_before_anything_connects() {
        let _env = ENV.lock().await;
        set_key(Some(CANARY));
        let server = serve(ok_json(&text("hello")));
        let mut client = client(&server);
        client.check_host = true;
        let result = client.complete(&request()).await;
        set_key(None);
        assert_eq!(result, Err(ProviderError::NotAllowed));
        assert_eq!(server.connections(), 0);
    }

    #[tokio::test]
    async fn secret_shapes_and_canaries_in_body_are_refused_before_connecting() {
        let _env = ENV.lock().await;
        set_key(Some(CANARY));
        let server = serve(ok_json(&text("hello")));
        let client = client(&server);
        for token in [
            "AKIAIOSFODNN7EXAMPLE",
            "ghp_0123456789abcdefghijklmnopqrstuvwxyz",
            "xoxb-1234567890-abcdef",
            "sk-0123456789abcdefghij",
            "oxd_canary_0123456789abcdef0123456789abcdef",
        ] {
            let mut req = request();
            req.user = format!("{{\"item\":\"{token}\"}}");
            let result = client.complete(&req).await;
            assert_eq!(result, Err(ProviderError::NotAllowed), "{token}");
        }
        set_key(None);
        assert_eq!(server.connections(), 0);
    }
}
