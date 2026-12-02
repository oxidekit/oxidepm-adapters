//! HTTP authorization and submissions for the question inbox.

use std::sync::Arc;
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::rejection::PathRejection;
use axum::extract::{DefaultBodyLimit, FromRequest, MatchedPath, Path, Request, State};
use axum::http::header::{HeaderMap, HeaderValue, CACHE_CONTROL, WWW_AUTHENTICATE};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Extension, Router};
use serde::Deserialize;
use serde_json::json;

use super::{success, ApiError, Shared};
use crate::confirm::{Generation, EXPIRES_IN};
use crate::guard::{self, Refusal};
use crate::inbox_audit::{Outcome, Route};
use crate::questions::{self, Submission, WriteError};
use crate::sources::Unavailable;

const MAX_BODY: usize = 8 * 1024;

pub(super) fn routes() -> Router<Arc<Shared>> {
    Router::new()
        .route(Route::CONFIRM_PATH, post(mint_confirmation))
        .route(Route::ANSWER_PATH, post(submit_answer))
        .route(Route::DEFAULT_PATH, post(submit_answer))
        .layer(DefaultBodyLimit::max(MAX_BODY))
}

pub(super) fn route(request: &Request) -> Option<Route> {
    if request.method() != Method::POST {
        return None;
    }
    let path = request.extensions().get::<MatchedPath>()?;
    Route::from_match(path.as_str())
}

pub(super) fn authorize(
    sh: &Shared,
    route: Route,
    headers: &HeaderMap,
) -> Result<Authorization, Failure> {
    let generation = {
        // Observe the same key and generation while rotation holds this lock.
        let confirmations = sh.confirmations.lock().unwrap_or_else(|p| p.into_inner());
        guard::check_inbox(&sh.rules, headers, &sh.key.borrow()).map_err(Failure::from_guard)?;
        confirmations.generation()
    };
    if !inbox_actor_ok(headers) {
        return Err(ACTOR_REFUSED);
    }
    Ok(Authorization { route, generation })
}

fn consume_confirmation(sh: &Shared, generation: Generation, headers: &HeaderMap) -> bool {
    guard::single_header(headers, "x-oxd-confirm").is_some_and(|candidate| {
        let mut confirmations = sh.confirmations.lock().unwrap_or_else(|p| p.into_inner());
        confirmations.consume(generation, candidate.as_bytes(), Instant::now())
    })
}

#[derive(Clone, Copy)]
pub(super) struct Authorization {
    route: Route,
    generation: Generation,
}

#[derive(Clone, Copy)]
pub(super) struct Failure {
    status: StatusCode,
    code: &'static str,
    message: &'static str,
}

const CONFIRM_REQUIRED: Failure = Failure::new(
    StatusCode::FORBIDDEN,
    "E_CONFIRM_REQUIRED",
    "a valid unused X-OXD-Confirm is required",
);
const ACTOR_REFUSED: Failure = Failure::new(
    StatusCode::FORBIDDEN,
    "E_ACTOR_REFUSED",
    "only a human actor may submit an inbox request",
);
pub(super) const BUSY: Failure = Failure::new(
    StatusCode::SERVICE_UNAVAILABLE,
    "E_BUSY",
    "too many requests at once",
);
pub(super) const TIMEOUT: Failure = Failure::new(
    StatusCode::GATEWAY_TIMEOUT,
    "E_TIMEOUT",
    "the request took too long",
);
const INVALID_ID: Failure = Failure::new(
    StatusCode::BAD_REQUEST,
    "E_INVALID_QUESTION_ID",
    "the question ID is invalid",
);

impl Failure {
    const fn new(status: StatusCode, code: &'static str, message: &'static str) -> Self {
        Self {
            status,
            code,
            message,
        }
    }

    fn from_guard(refusal: Refusal) -> Self {
        match refusal {
            Refusal::Host => Self::new(
                StatusCode::FORBIDDEN,
                "E_HOST_REFUSED",
                "this address does not answer to that Host header",
            ),
            Refusal::Origin => Self::new(
                StatusCode::FORBIDDEN,
                "E_ORIGIN_REFUSED",
                "cross-origin requests are not allowed",
            ),
            Refusal::Key => Self::new(
                StatusCode::UNAUTHORIZED,
                "E_KEY_REQUIRED",
                "a valid X-API-Key is required",
            ),
        }
    }

    fn from_write(error: WriteError) -> Self {
        use StatusCode as Http;
        let (status, code, message) = match error {
            WriteError::NotFound => (
                Http::NOT_FOUND,
                "E_QUESTION_NOT_FOUND",
                "question not found",
            ),
            WriteError::Ambiguous => (
                Http::CONFLICT,
                "E_QUESTION_AMBIGUOUS",
                "the question ID occurs more than once",
            ),
            WriteError::Approval => (
                Http::CONFLICT,
                "E_APPROVAL_TERMINAL",
                "Use oxidepm approvals in a terminal to decide this request.",
            ),
            WriteError::AlreadyAnswered => (
                Http::CONFLICT,
                "E_ALREADY_ANSWERED",
                "the question already has an answer",
            ),
            WriteError::Expired => (
                Http::CONFLICT,
                "E_QUESTION_EXPIRED",
                "the question has expired",
            ),
            WriteError::InvalidOptions => (
                Http::CONFLICT,
                "E_QUESTION_OPTIONS_INVALID",
                "the question's options are invalid",
            ),
            WriteError::InvalidAnswer => (
                Http::BAD_REQUEST,
                "E_INVALID_ANSWER",
                "supply a listed option or permitted answer text",
            ),
            WriteError::DefaultUnavailable => (
                Http::CONFLICT,
                "E_DEFAULT_UNAVAILABLE",
                "the question has no default that can be accepted now",
            ),
            WriteError::Unavailable | WriteError::AppendFailed => (
                Http::SERVICE_UNAVAILABLE,
                "E_INBOX_UNAVAILABLE",
                "the question inbox is unavailable",
            ),
            WriteError::Full => (
                Http::INSUFFICIENT_STORAGE,
                "E_INBOX_FULL",
                "the answer log is full",
            ),
            WriteError::AuditUnavailable => (
                Http::SERVICE_UNAVAILABLE,
                "E_AUDIT_UNAVAILABLE",
                "the inbox audit is unavailable",
            ),
        };
        Self::new(status, code, message)
    }

    fn response(self) -> Response {
        let mut response = ApiError {
            status: self.status,
            code: Some(self.code.to_string()),
            message: self.message.to_string(),
        }
        .into_response();
        let headers = response.headers_mut();
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(
            "x-content-type-options",
            HeaderValue::from_static("nosniff"),
        );
        if self.status == StatusCode::UNAUTHORIZED {
            headers.insert(WWW_AUTHENTICATE, HeaderValue::from_static("X-API-Key"));
        }
        response
    }
}

fn inbox_actor_ok(headers: &HeaderMap) -> bool {
    use oxidepm_core::actor::{parse_claim, Claim};

    !headers.contains_key("x-oxd-actor")
        || guard::single_header(headers, "x-oxd-actor")
            .is_some_and(|claim| matches!(parse_claim(claim), Claim::Human(_)))
}

pub(super) async fn refused(sh: &Shared, route: Route, failure: Failure) -> Response {
    sh.inbox_audit
        .record_async(route, Outcome::Refused, failure.code)
        .await;
    failure.response()
}

async fn inbox_body(request: Request) -> Result<Bytes, Failure> {
    Bytes::from_request(request, &()).await.map_err(|error| {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            Failure::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "E_REQUEST_TOO_LARGE",
                "the request body exceeds 8 KiB",
            )
        } else {
            Failure::new(
                StatusCode::BAD_REQUEST,
                "E_INVALID_BODY",
                "could not read the request body",
            )
        }
    })
}

const UNEXPECTED_BODY: Failure = Failure::new(
    StatusCode::BAD_REQUEST,
    "E_INVALID_BODY",
    "this route takes no request body",
);

async fn mint_confirmation(
    State(sh): State<Arc<Shared>>,
    Extension(auth): Extension<Authorization>,
    request: Request,
) -> Response {
    match inbox_body(request).await {
        Ok(body) if body.is_empty() => {}
        Ok(_) => return refused(&sh, auth.route, UNEXPECTED_BODY).await,
        Err(error) => return refused(&sh, auth.route, error).await,
    }
    let minted = sh
        .confirmations
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .mint(auth.generation, Instant::now());
    let token = match minted {
        Ok(Some(token)) => token,
        Ok(None) => return refused(&sh, auth.route, CONFIRM_REQUIRED).await,
        Err(_) => {
            let error = Failure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "E_CONFIRM_UNAVAILABLE",
                "could not issue a confirmation",
            );
            return refused(&sh, auth.route, error).await;
        }
    };
    if !sh
        .inbox_audit
        .record_async(auth.route, Outcome::Succeeded, "OK")
        .await
    {
        return Failure::from_write(WriteError::AuditUnavailable).response();
    }
    axum::Json(json!({ "confirm": token, "expires_in": EXPIRES_IN })).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnswerBody {
    answer: String,
}

async fn submit_answer(
    State(sh): State<Arc<Shared>>,
    Extension(auth): Extension<Authorization>,
    path: Result<Path<String>, PathRejection>,
    request: Request,
) -> Response {
    if !consume_confirmation(&sh, auth.generation, request.headers()) {
        return refused(&sh, auth.route, CONFIRM_REQUIRED).await;
    }

    let id = match path {
        Ok(Path(id)) if questions::valid_id(&id) => id,
        _ => return refused(&sh, auth.route, INVALID_ID).await,
    };
    let body = match inbox_body(request).await {
        Ok(body) => body,
        Err(error) => return refused(&sh, auth.route, error).await,
    };
    let submission = if matches!(auth.route, Route::AcceptDefault) {
        if !body.is_empty() {
            return refused(&sh, auth.route, UNEXPECTED_BODY).await;
        }
        Submission::Default
    } else {
        match serde_json::from_slice::<AnswerBody>(&body) {
            Ok(body) => Submission::Manual(body.answer),
            Err(_) => {
                return refused(
                    &sh,
                    auth.route,
                    Failure::from_write(WriteError::InvalidAnswer),
                )
                .await;
            }
        }
    };

    let audit = sh.inbox_audit.clone();
    let route = auth.route;
    // Keep the result audit with the blocking write, even if the HTTP request goes away.
    let result = sh
        .scan_source(move |sources| {
            let result = questions::submit(sources, id, submission, || {
                audit.record(route, Outcome::Authorized, "OK")
            });
            match result {
                Ok(_) => {
                    audit.record(route, Outcome::Succeeded, "OK");
                }
                Err(WriteError::AuditUnavailable) => {}
                Err(error) => {
                    let outcome = if matches!(error, WriteError::AppendFailed) {
                        Outcome::Failed
                    } else {
                        Outcome::Refused
                    };
                    audit.record(route, outcome, Failure::from_write(error).code);
                }
            }
            Ok(result)
        })
        .await;

    match result {
        Ok(Ok(written)) => success(json!(written)),
        Ok(Err(error)) => Failure::from_write(error).response(),
        Err(Unavailable) => refused(&sh, route, Failure::from_write(WriteError::Unavailable)).await,
    }
}
