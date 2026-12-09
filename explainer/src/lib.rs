//! Evidence bundles and the model layer for optional explanations.
//!
//! A bundle holds structured fields only. Every string is either a fixed enum value or a short
//! token from a small character set, and numbers are plain integers. Log text, environment
//! values and paths have no field to land in.

pub mod advisor;
mod answer;
mod budget;
mod build;
mod config;
mod endpoint;
mod explain;
mod feedback;
mod fsutil;
mod model;
mod prompt;
mod provider;
mod remote;
mod store;

pub use answer::{Answer, Recipient, Reject, MAX_ANSWER_EVIDENCE, MAX_NEXT_CHECK, MAX_SUMMARY};
pub use budget::{
    estimate_tokens, utc_day, utc_month, worst_case_input_tokens, Budget, Cost, Denied, Price,
    Reservation, State as BudgetState,
};
pub use build::{bundle_token, sent_records, Builder, RawItem};
pub use config::{
    Budget as BudgetConfig, Config, ConfigError, Effort, Kind, Provider as ProviderConfig,
    DEFAULT_ENDPOINT, DEFAULT_MONTHLY_MICRO_USD, MAX_MONTHLY_MICRO_USD,
};
pub use endpoint::{Endpoint, EndpointError};
pub use explain::{
    explain, is_explanation_id, Explanation, ExplanationStore, Failure, Outcome, SkipReason, Stats,
    Tokens, LABEL,
};
pub use model::{
    is_bundle_id, is_sentinel_item_id, Bundle, Error, Facts, Item, Machine, Severity, Transition,
    Verdict, Verdicts, MAX_BUNDLE_BYTES, MAX_EVIDENCE_IDS, MAX_FACTS, MAX_HISTORY, MAX_ITEMS,
    MAX_TOKEN, SCHEMA_VERSION,
};
pub use prompt::{request as build_request, user_message, SYSTEM_PROMPT};
pub use provider::{
    ChatClient, ModelReply, ModelRequest, Provider, ProviderError, ScriptedProvider,
    MAX_REPLY_CONTENT, MAX_RESPONSE_BYTES,
};
pub use remote::{
    api_key_is_set, remote_hosts, AnthropicClient, HttpRequest, RemoteEndpoint,
    RemoteEndpointError, ANTHROPIC_VERSION, API_KEY_VAR, MESSAGES_PATH,
};
pub use store::BundleStore;
