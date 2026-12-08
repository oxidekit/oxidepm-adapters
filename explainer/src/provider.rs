//! Model providers. A provider takes one request and returns text; it never gets a say in what
//! the text may do.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;

use crate::endpoint::Endpoint;

/// Longest model text that is kept. Longer text is cut and flagged.
pub const MAX_REPLY_CONTENT: usize = 16 * 1024;
/// Most response bytes read from the server.
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelRequest {
    pub system: &'static str,
    pub user: String,
    pub max_output_tokens: u32,
    pub timeout: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelReply {
    /// At most 16 KiB.
    pub content: String,
    /// Set when the text was cut to fit.
    pub truncated: bool,
    pub tokens_in: Option<u64>,
    pub tokens_out: Option<u64>,
}

impl ModelReply {
    pub fn new(content: impl Into<String>) -> Self {
        let mut content = content.into();
        let truncated = content.len() > MAX_REPLY_CONTENT;
        if truncated {
            let mut end = MAX_REPLY_CONTENT;
            while !content.is_char_boundary(end) {
                end -= 1;
            }
            content.truncate(end);
        }
        Self {
            content,
            truncated,
            tokens_in: None,
            tokens_out: None,
        }
    }

    pub fn with_usage(mut self, tokens_in: u64, tokens_out: u64) -> Self {
        self.tokens_in = Some(tokens_in);
        self.tokens_out = Some(tokens_out);
        self
    }
}

/// Why a call failed. The text never holds a URL, header, key or response body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderError {
    Timeout,
    Refused,
    BadStatus(u16),
    TooLarge,
    BadBody,
    NotAllowed,
    /// The API key variable is missing, empty or not a single token. Nothing was sent.
    NoKey,
    /// The model declined to answer.
    ModelRefused,
    /// The model stopped at the output token limit before it finished.
    OutputLimit,
}

impl ProviderError {
    /// A short stable label for counters.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Refused => "refused",
            Self::BadStatus(_) => "bad_status",
            Self::TooLarge => "too_large",
            Self::BadBody => "bad_body",
            Self::NotAllowed => "not_allowed",
            Self::NoKey => "no_key",
            Self::ModelRefused => "model_refused",
            Self::OutputLimit => "output_limit",
        }
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("the model did not answer in time"),
            Self::Refused => f.write_str("the model endpoint could not be reached"),
            Self::BadStatus(code) => write!(f, "the model endpoint answered with status {code}"),
            Self::TooLarge => f.write_str("the model reply was too large"),
            Self::BadBody => f.write_str("the model reply was not in the expected form"),
            Self::NotAllowed => f.write_str("the model endpoint is not allowed"),
            Self::NoKey => f.write_str(
                "no usable API key: start the daemon with OXIDEPM_EXPLAINER_API_KEY set",
            ),
            Self::ModelRefused => f.write_str("the model declined to answer"),
            Self::OutputLimit => {
                f.write_str("the model reply reached max_output_tokens before it was complete")
            }
        }
    }
}

impl std::error::Error for ProviderError {}

#[async_trait]
pub trait Provider: Send + Sync {
    /// Checked before any budget is reserved. A provider that cannot call says so here.
    fn ready(&self) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn complete(&self, request: &ModelRequest) -> Result<ModelReply, ProviderError>;
}

/// A provider that returns canned results. For tests and stubs; it opens no sockets.
#[derive(Default)]
pub struct ScriptedProvider {
    queue: Mutex<VecDeque<Result<ModelReply, ProviderError>>>,
    seen: Mutex<Vec<ModelRequest>>,
    calls: AtomicUsize,
    delay: Option<Duration>,
    not_ready: Option<ProviderError>,
}

impl ScriptedProvider {
    pub fn new() -> Self {
        Self::default()
    }

    /// Wait this long inside every call.
    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = Some(delay);
        self
    }

    /// Report this error from `ready`, as a provider without a key would.
    pub fn with_ready_error(mut self, error: ProviderError) -> Self {
        self.not_ready = Some(error);
        self
    }

    pub fn push(&self, result: Result<ModelReply, ProviderError>) -> &Self {
        self.queue.lock().unwrap().push_back(result);
        self
    }

    pub fn push_text(&self, content: &str) -> &Self {
        self.push(Ok(ModelReply::new(content)))
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// Every request received, oldest first.
    pub fn requests(&self) -> Vec<ModelRequest> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn ready(&self) -> Result<(), ProviderError> {
        self.not_ready.map_or(Ok(()), Err)
    }

    async fn complete(&self, request: &ModelRequest) -> Result<ModelReply, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().push(request.clone());
        if let Some(delay) = self.delay {
            tokio::time::sleep(delay).await;
        }
        self.queue
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Err(ProviderError::Refused))
    }
}

/// Client for a chat completions endpoint on this machine.
pub struct ChatClient {
    client: reqwest::Client,
    url: url::Url,
    model: String,
}

#[derive(Deserialize)]
struct Completion {
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Choice {
    message: Message,
}

#[derive(Deserialize)]
struct Message {
    content: String,
}

#[derive(Deserialize)]
struct Usage {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
}

impl ChatClient {
    /// Takes an endpoint that already passed validation, so a bad URL cannot reach the client.
    pub fn new(endpoint: &Endpoint, model: &str, timeout: Duration) -> Result<Self, ProviderError> {
        let mut builder = oxidepm_fetch::http_client_builder()
            // The server is on this machine: never send the request through a proxy.
            .no_proxy()
            .connect_timeout(CONNECT_TIMEOUT.min(timeout))
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("oxidepm-explainer/", env!("CARGO_PKG_VERSION")));
        let name = endpoint.host_name();
        if !name.is_empty()
            && endpoint
                .url()
                .host()
                .is_some_and(|h| matches!(h, url::Host::Domain(_)))
        {
            // `localhost` means the two loopback addresses; no resolver is asked.
            builder = builder.resolve_to_addrs(name, endpoint.addrs());
        }
        let client = builder.build().map_err(|_| ProviderError::NotAllowed)?;
        Ok(Self {
            client,
            url: endpoint.url().clone(),
            model: model.to_owned(),
        })
    }

    /// The JSON body sent for a request.
    pub fn body(&self, request: &ModelRequest) -> serde_json::Value {
        Self::request_body(&self.model, request)
    }

    /// Build the exact request body without creating a client or connecting to the endpoint.
    pub fn request_body(model: &str, request: &ModelRequest) -> serde_json::Value {
        serde_json::json!({
            "model": model,
            "messages": [
                {"role": "system", "content": request.system},
                {"role": "user", "content": request.user},
            ],
            "max_tokens": request.max_output_tokens,
            "temperature": 0,
            "stream": false,
        })
    }
}

pub(crate) fn classify(err: &reqwest::Error) -> ProviderError {
    if err.is_timeout() {
        ProviderError::Timeout
    } else if err.is_connect() || err.is_request() {
        ProviderError::Refused
    } else {
        ProviderError::BadBody
    }
}

#[async_trait]
impl Provider for ChatClient {
    async fn complete(&self, request: &ModelRequest) -> Result<ModelReply, ProviderError> {
        let body = serde_json::to_vec(&self.body(request)).map_err(|_| ProviderError::BadBody)?;
        let mut response = self
            .client
            .post(self.url.clone())
            .timeout(request.timeout)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "application/json")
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
        let parsed: Completion =
            serde_json::from_slice(&bytes).map_err(|_| ProviderError::BadBody)?;
        let first = parsed
            .choices
            .into_iter()
            .next()
            .ok_or(ProviderError::BadBody)?;
        let mut reply = ModelReply::new(first.message.content);
        if let Some(usage) = parsed.usage {
            reply.tokens_in = usage.prompt_tokens;
            reply.tokens_out = usage.completion_tokens;
        }
        Ok(reply)
    }
}
