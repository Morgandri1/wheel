// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The single error type crossing the HTTP boundary.
//!
//! Rule: the *client* sees a stable machine code and a generic message. The *operator* sees the
//! cause in the logs. Internal detail (SQL text, docker daemon replies, upstream URLs, anything
//! that might carry a secret) is logged, never serialised into a response body.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("unauthorized")]
    Unauthorized(&'static str),

    /// Used for both "no such project" and "not your project". Deliberately one variant so the two
    /// cases cannot drift apart into an enumeration oracle.
    #[error("not found")]
    NotFound,

    #[error("forbidden")]
    Forbidden(&'static str),

    #[error("bad request")]
    BadRequest(String),

    #[error("conflict")]
    Conflict(String),

    /// A 409 a client is expected to act on, so its code names the reason (`env_locked`,
    /// `disabled_by_operator`, …) rather than the generic `conflict`.
    #[error("conflict")]
    ConflictCode(&'static str, String),

    #[error("payload too large")]
    PayloadTooLarge,

    #[error("rate limited")]
    RateLimited,

    /// A project create refused by a creation rate limit: the account's own (`host: false`) or the
    /// one shared by every account on this host (`host: true`). Answered with `Retry-After`.
    #[error("project creation rate limited")]
    CreateLimited { host: bool, retry_after_secs: u64 },

    #[error("upstream unavailable")]
    BadGateway(&'static str),

    #[error("upstream timed out")]
    GatewayTimeout,

    /// The engine's response was larger than the ceiling this read allows (`http::bounded`).
    /// Nothing was relayed: a truncated body would read as a complete one.
    #[error("engine response too large")]
    EngineResponseTooLarge { cap: usize },

    /// The machine hosting the project has no room to start it.
    #[error("the host is out of disk")]
    InsufficientStorage,

    /// We are refusing to take on more of something, and the caller should try again shortly.
    ///
    /// Distinct from `RateLimited`: that is a rate, this is a concurrency ceiling. A client at a
    /// live-connection cap should retry when one closes, not back off a fixed window — and distinct
    /// from `BadGateway`, because nothing upstream is wrong.
    #[error("temporarily unavailable")]
    ServiceUnavailable(&'static str),

    /// Every engine read this replica may buffer for MCP is taken, or the project holds its share
    /// of them. A concurrency ceiling, so the caller retries; nothing upstream is wrong.
    #[error("mcp engine reads busy")]
    EngineReadsBusy,

    /// The engine answered an ingress request with a bodiless 404: it has no `/ingress/*` route at
    /// all. A blank 404 is indistinguishable from a mistyped path, which is exactly the confusion
    /// this replaces.
    #[error("ingress is not implemented by this engine")]
    IngressUnavailable,

    /// An invite link that cannot be redeemed, whatever the reason: unknown, expired, revoked, used
    /// up, meant for another account, or the redeemer's membership having been revoked. ONE answer
    /// for all of them, so a link cannot be probed to learn which links exist — and NOT a 401, because
    /// the caller's own session is fine. A 401 here is read by clients as "your login is dead", and
    /// the web app then clears the session of a visitor whose only mistake was a stale link.
    #[error("invite cannot be used")]
    InviteUnusable(&'static str),

    /// Anything unexpected. The inner error is logged and dropped from the response.
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl ApiError {
    /// What a client is told. The MCP server reports a refusal inside a
    /// successful JSON-RPC response (a tool error the model can act on), so it
    /// needs the same words the HTTP body would have carried — including
    /// `NotFound`'s deliberately uninformative one.
    pub fn message(&self) -> String {
        self.parts().2
    }

    fn parts(&self) -> (StatusCode, &'static str, String) {
        match self {
            // Note the message: it does not distinguish "no token" from "bad token" from
            // "expired token" to a client. Operators get the specific reason in the log.
            ApiError::Unauthorized(_) => (
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "Missing or invalid authentication token.".into(),
            ),
            ApiError::NotFound => (
                StatusCode::NOT_FOUND,
                "not_found",
                "The requested resource does not exist.".into(),
            ),
            ApiError::InviteUnusable(_) => (
                StatusCode::NOT_FOUND,
                "invite_unusable",
                "This invite link cannot be used. It may be unknown, expired, revoked, fully \
                 used, or meant for a different account."
                    .into(),
            ),
            ApiError::Forbidden(_) => (
                StatusCode::FORBIDDEN,
                "forbidden",
                "This operation is not permitted.".into(),
            ),
            ApiError::BadRequest(m) => (StatusCode::BAD_REQUEST, "bad_request", m.clone()),
            ApiError::Conflict(m) => (StatusCode::CONFLICT, "conflict", m.clone()),
            ApiError::ConflictCode(code, m) => (StatusCode::CONFLICT, *code, m.clone()),
            ApiError::PayloadTooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "Request body exceeds the maximum allowed size.".into(),
            ),
            ApiError::RateLimited => (
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                "Too many requests. Slow down.".into(),
            ),
            ApiError::CreateLimited { host: false, .. } => (
                StatusCode::TOO_MANY_REQUESTS,
                "project_create_rate_limited",
                "This account has created too many projects recently (deleted ones count). \
                 Try again later."
                    .into(),
            ),
            ApiError::CreateLimited { host: true, .. } => (
                StatusCode::TOO_MANY_REQUESTS,
                "host_create_rate_limited",
                "The host creation limit has been reached: too many projects were created on \
                 this host recently. Try again later."
                    .into(),
            ),
            ApiError::BadGateway(_) => (
                StatusCode::BAD_GATEWAY,
                "bad_gateway",
                "The project engine is not reachable.".into(),
            ),
            ApiError::EngineResponseTooLarge { cap } => (
                StatusCode::BAD_GATEWAY,
                "engine_response_too_large",
                format!(
                    "The project engine's response was larger than {cap} bytes, so it was not \
                     relayed."
                ),
            ),
            ApiError::GatewayTimeout => (
                StatusCode::GATEWAY_TIMEOUT,
                "gateway_timeout",
                "The project engine did not respond in time.".into(),
            ),
            ApiError::InsufficientStorage => (
                StatusCode::INSUFFICIENT_STORAGE,
                "insufficient_storage",
                "The machine hosting this project has no room to start it. Free space and try \
                 again."
                    .into(),
            ),
            ApiError::ServiceUnavailable(_) => (
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                "This project has too many live connections. Try again shortly.".into(),
            ),
            ApiError::EngineReadsBusy => (
                StatusCode::SERVICE_UNAVAILABLE,
                "engine_reads_busy",
                "Too many calls to this project's engine are in flight. Try again shortly.".into(),
            ),
            ApiError::IngressUnavailable => (
                StatusCode::NOT_IMPLEMENTED,
                "ingress_unavailable",
                "This project's engine does not serve endpoints yet.".into(),
            ),
            ApiError::Internal(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "An unexpected error occurred.".into(),
            ),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code, message) = self.parts();

        // Log the real cause exactly once, here, at a level matching its severity.
        match &self {
            ApiError::Internal(e) => {
                tracing::error!(error = %format_args!("{e:#}"), code, "request failed")
            }
            ApiError::Unauthorized(why) => tracing::debug!(reason = why, "auth rejected"),
            ApiError::Forbidden(why) => tracing::debug!(reason = why, "forbidden"),
            ApiError::InviteUnusable(why) => tracing::debug!(reason = why, "invite refused"),
            ApiError::BadGateway(why) => tracing::warn!(reason = why, "upstream unavailable"),
            ApiError::ServiceUnavailable(why) => {
                tracing::warn!(reason = why, "refused: at capacity")
            }
            _ => tracing::debug!(code, "request rejected"),
        }

        let mut response = (
            status,
            Json(json!({ "error": { "code": code, "message": message } })),
        )
            .into_response();
        if let ApiError::CreateLimited {
            retry_after_secs, ..
        } = self
        {
            response.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                axum::http::HeaderValue::from(retry_after_secs.max(1)),
            );
        }
        response
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        // RowNotFound is a legitimate 404 rather than a server fault.
        match e {
            sqlx::Error::RowNotFound => ApiError::NotFound,
            other => ApiError::Internal(anyhow::Error::new(other).context("database")),
        }
    }
}

pub type ApiResult<T> = std::result::Result<T, ApiError>;
