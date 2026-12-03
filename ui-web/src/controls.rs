//! Dry-run plans and confirmed lifecycle requests for individual app IDs.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{FromRequest, MatchedPath, Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Extension, Router};
use oxidepm_adapter_sdk::RequestOptions;
use oxidepm_core::Selector;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{inbox, selector_json, status_of_code, success, ApiError, Shared};
use crate::audit::{ControlEvent, Outcome};
use crate::confirm::Generation;
use crate::guard;

const PLAN_LIFETIME: Duration = Duration::from_secs(120);
const MAX_PLANS: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Action {
    StopTree,
    Requeue,
}

impl Action {
    const STOP_PATH: &str = "/api/controls/stop-tree";
    const REQUEUE_PATH: &str = "/api/controls/requeue";

    fn name(self) -> &'static str {
        match self {
            Self::StopTree => "stop-tree",
            Self::Requeue => "requeue",
        }
    }

    fn op(self) -> &'static str {
        match self {
            Self::StopTree => "stop",
            Self::Requeue => "restart",
        }
    }

    fn response_type(self) -> &'static str {
        match self {
            Self::StopTree => "stopped",
            Self::Requeue => "restarted",
        }
    }

    fn request(self, app: u32) -> Value {
        json!({"type": self.op(), "selector": selector_json(&Selector::ById(app))})
    }

    fn event(self, body: Option<&Body>) -> ControlEvent {
        ControlEvent {
            action: self.name(),
            app: body.map(|body| body.app),
            dry_run: body.map(|body| body.dry_run),
        }
    }
}

pub(super) fn routes() -> Router<Arc<Shared>> {
    Router::new()
        .route(
            Action::STOP_PATH,
            post(submit).layer(Extension(Action::StopTree)),
        )
        .route(
            Action::REQUEUE_PATH,
            post(submit).layer(Extension(Action::Requeue)),
        )
}

pub(super) fn route(request: &Request) -> Option<Action> {
    if request.method() != Method::POST {
        return None;
    }
    match request.extensions().get::<MatchedPath>()?.as_str() {
        Action::STOP_PATH => Some(Action::StopTree),
        Action::REQUEUE_PATH => Some(Action::Requeue),
        _ => None,
    }
}

pub(super) async fn refuse_before_body(
    sh: &Shared,
    action: Action,
    failure: inbox::Failure,
) -> Response {
    sh.audit
        .record_control(action.event(None), Outcome::Refused, failure.code)
        .await;
    failure.response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    app: u32,
    dry_run: bool,
}

#[derive(Default)]
pub(super) struct Plans {
    entries: HashMap<(Action, u32), Instant>,
}

impl Plans {
    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }

    fn remember(&mut self, key: (Action, u32), now: Instant) {
        self.entries
            .retain(|_, at| now.saturating_duration_since(*at) < PLAN_LIFETIME);
        self.entries
            .entry(key)
            .and_modify(|at| *at = (*at).max(now))
            .or_insert(now);
        if self.entries.len() > MAX_PLANS {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, at)| *at)
                .map(|(key, _)| *key);
            if let Some(oldest) = oldest {
                self.entries.remove(&oldest);
            }
        }
    }

    fn contains(&self, key: (Action, u32), now: Instant) -> bool {
        self.entries
            .get(&key)
            .is_some_and(|at| now.saturating_duration_since(*at) < PLAN_LIFETIME)
    }
}

async fn submit(
    State(sh): State<Arc<Shared>>,
    Extension(action): Extension<Action>,
    Extension(generation): Extension<Generation>,
    request: Request,
) -> Response {
    let headers = request.headers().clone();
    let bytes = match Bytes::from_request(request, &()).await {
        Ok(bytes) => bytes,
        Err(error) if error.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return refused(
                &sh,
                action.event(None),
                "E_REQUEST_TOO_LARGE",
                ApiError::coded(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "E_REQUEST_TOO_LARGE",
                    "the request body exceeds 64 KiB",
                ),
            )
            .await
        }
        Err(_) => return invalid_body(&sh, action).await,
    };
    let Ok(body) = serde_json::from_slice::<Body>(&bytes) else {
        return invalid_body(&sh, action).await;
    };
    let event = action.event(Some(&body));
    if !guard::write_actor_ok(&headers) {
        return refused(
            &sh,
            event,
            "E_ACTOR_REFUSED",
            ApiError::coded(
                StatusCode::FORBIDDEN,
                "E_ACTOR_REFUSED",
                "only a human actor may submit a control request",
            ),
        )
        .await;
    }

    if body.dry_run {
        return plan(&sh, action, body.app, generation, event).await;
    }
    if let Err(failure) = authorize_run(&sh, action, body.app, generation, &headers) {
        sh.audit
            .record_control(event, Outcome::Refused, failure.code)
            .await;
        return failure.response();
    }
    // Keep the authorization and result records with the operation if the HTTP client leaves.
    match tokio::spawn(execute(sh, action, body.app, event)).await {
        Ok(response) => response,
        Err(_) => bad_daemon_answer().into_response(),
    }
}

async fn invalid_body(sh: &Shared, action: Action) -> Response {
    refused(
        sh,
        action.event(None),
        "E_INVALID_BODY",
        ApiError::coded(
            StatusCode::BAD_REQUEST,
            "E_INVALID_BODY",
            "supply an integer app ID and a dry_run boolean",
        ),
    )
    .await
}

async fn refused(
    sh: &Shared,
    event: ControlEvent,
    reason: &'static str,
    error: ApiError,
) -> Response {
    sh.audit
        .record_control(event, Outcome::Refused, reason)
        .await;
    error.into_response()
}

fn authorize_run(
    sh: &Shared,
    action: Action,
    app: u32,
    generation: Generation,
    headers: &HeaderMap,
) -> Result<(), inbox::Failure> {
    let mut confirmations = sh.confirmations.lock().unwrap_or_else(|p| p.into_inner());
    let mut plans = sh.control_plans.lock().unwrap_or_else(|p| p.into_inner());
    let now = Instant::now();
    if !plans.contains((action, app), now) {
        return Err(inbox::Failure::new(
            StatusCode::CONFLICT,
            "E_PLAN_REQUIRED",
            "run the plan first",
        ));
    }
    if !guard::single_header(headers, "x-oxd-confirm")
        .is_some_and(|token| confirmations.consume(generation, token.as_bytes(), now))
    {
        return Err(inbox::CONFIRM_REQUIRED);
    }
    plans.entries.remove(&(action, app));
    Ok(())
}

async fn plan(
    sh: &Shared,
    action: Action,
    app: u32,
    generation: Generation,
    event: ControlEvent,
) -> Response {
    let response = match request_plan(sh, action, app).await {
        Ok(response) => response,
        Err(error) => return refused(sh, event, audit_reason(&error), error).await,
    };

    match response["plan"]["decision"]["decision"].as_str() {
        Some("deny") => {
            let decision = &response["plan"]["decision"];
            let (Some(code), Some(message)) =
                (decision["code"].as_str(), decision["message"].as_str())
            else {
                return refused(sh, event, "E_DAEMON_RESPONSE", bad_daemon_answer()).await;
            };
            let error = ApiError::coded(status_of_code(code), code, message);
            sh.audit
                .record_control(event, Outcome::Refused, audit_reason(&error))
                .await;
            // The plan carries the daemon's refusal and can be displayed by the caller.
            error.response_with_data(response)
        }
        Some("allow") => {
            let planned_at = Instant::now();
            if !sh.audit.record_control(event, Outcome::Planned, "OK").await {
                return audit_unavailable().into_response();
            }
            let confirmations = sh.confirmations.lock().unwrap_or_else(|p| p.into_inner());
            if confirmations.generation() == generation {
                sh.control_plans
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remember((action, app), planned_at);
            }
            success(response)
        }
        _ => refused(sh, event, "E_DAEMON_RESPONSE", bad_daemon_answer()).await,
    }
}

async fn request_plan(sh: &Shared, action: Action, app: u32) -> Result<Value, ApiError> {
    let status = sh
        .ask_with(json!({"type": "status_snapshot"}), web_options(false))
        .await?;
    if status["type"] != "status_snapshot" {
        return Err(bad_daemon_answer());
    }
    let lane = status["apps"]
        .as_array()
        .ok_or_else(bad_daemon_answer)?
        .iter()
        .find(|row| row["id"].as_u64() == Some(u64::from(app)))
        .ok_or_else(|| {
            ApiError::coded(StatusCode::NOT_FOUND, "E_APP_NOT_FOUND", "app not found")
        })?;
    let name = lane["name"].as_str().ok_or_else(bad_daemon_answer)?;
    let count = lane["tree"]["process_count"]
        .as_u64()
        .ok_or_else(bad_daemon_answer)?;
    let mut response = sh.ask_with(action.request(app), web_options(true)).await?;
    if response["type"] != "dry_run"
        || response["plan"]["op"] != action.op()
        || !response["plan"]["items"].is_array()
    {
        return Err(bad_daemon_answer());
    }
    response["name"] = json!(name);
    response["process_count"] = json!(count);
    Ok(response)
}

async fn execute(sh: Arc<Shared>, action: Action, app: u32, event: ControlEvent) -> Response {
    if !sh
        .audit
        .record_control(event, Outcome::Authorized, "OK")
        .await
    {
        return audit_unavailable().into_response();
    }
    let response = match sh.ask_with(action.request(app), web_options(false)).await {
        Ok(response) if response["type"] == action.response_type() => response,
        Ok(_) => return refused(&sh, event, "E_DAEMON_RESPONSE", bad_daemon_answer()).await,
        Err(error) => return refused(&sh, event, audit_reason(&error), error).await,
    };
    let (outcome, reason) = if response["items"]
        .as_array()
        .is_some_and(|items| items.iter().any(|item| item["result"]["outcome"] == "err"))
    {
        (Outcome::Failed, "E_DAEMON_ITEM")
    } else {
        (Outcome::Succeeded, "OK")
    };
    sh.audit.record_control(event, outcome, reason).await;
    success(response)
}

fn web_options(dry_run: bool) -> RequestOptions {
    RequestOptions {
        dry_run,
        end_user: Some("web".into()),
    }
}

fn bad_daemon_answer() -> ApiError {
    ApiError::coded(
        StatusCode::BAD_GATEWAY,
        "E_DAEMON_RESPONSE",
        "the daemon returned an unexpected control response",
    )
}

fn audit_unavailable() -> ApiError {
    ApiError::coded(
        StatusCode::SERVICE_UNAVAILABLE,
        "E_AUDIT_UNAVAILABLE",
        "the web audit is unavailable",
    )
}

fn audit_reason(error: &ApiError) -> &'static str {
    match error.code.as_deref() {
        Some("E_POLICY_DENIED") => "E_POLICY_DENIED",
        Some("E_PROTECTED") => "E_PROTECTED",
        Some("E_APP_NOT_FOUND") => "E_APP_NOT_FOUND",
        Some("E_AUDIT_UNAVAILABLE") => "E_AUDIT_UNAVAILABLE",
        Some("E_DAEMON_RESPONSE") => "E_DAEMON_RESPONSE",
        _ => match error.status {
            StatusCode::TOO_MANY_REQUESTS => "E_RATE_LIMITED",
            StatusCode::GATEWAY_TIMEOUT => "E_TIMEOUT",
            StatusCode::SERVICE_UNAVAILABLE => "E_DAEMON_UNAVAILABLE",
            _ => "E_DAEMON_REFUSED",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_expires_at_its_deadline() {
        let now = Instant::now();
        let key = (Action::StopTree, 1);
        let mut plans = Plans::default();
        plans.remember(key, now);
        assert!(plans.contains(key, now + PLAN_LIFETIME - Duration::from_millis(1)));
        assert!(!plans.contains(key, now + PLAN_LIFETIME));
    }

    #[test]
    fn the_oldest_plan_is_evicted_when_the_cache_is_full() {
        let now = Instant::now();
        let mut plans = Plans::default();
        for id in 0..=MAX_PLANS as u32 {
            plans.remember(
                (Action::StopTree, id),
                now + Duration::from_secs(u64::from(id)),
            );
        }
        assert_eq!(plans.entries.len(), MAX_PLANS);
        let later = now + Duration::from_secs(MAX_PLANS as u64);
        assert!(!plans.contains((Action::StopTree, 0), later));
        assert!(plans.contains((Action::StopTree, 1), later));
        assert!(plans.contains((Action::StopTree, MAX_PLANS as u32), later));
    }
}
