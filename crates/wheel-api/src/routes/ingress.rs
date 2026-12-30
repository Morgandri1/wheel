// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Public ingress: `ANY /p/{project_id}/{*rest}` → the project's endpoint nodes, via the host.
//!
//! This is the only unauthenticated route that reaches a tenant's sandbox, so it is the one an
//! attacker reaches for first. Five properties, in the order they are enforced:
//!
//! 1. **Path confinement.** The suffix is refused if any segment could be read downstream as `..`
//!    or a separator, and is appended beneath this project's ingress base one segment at a time.
//!    Concatenating it let an anonymous caller climb from one project's ingress into another
//!    project's engine route on the host. The check runs before the lookup, so a refused path
//!    answers the same for every project id.
//! 2. **No existence oracle.** An unknown project is 404 and a project with ingress disabled is
//!    403 — but the 403 is only reachable for a project that exists *and* has been explicitly
//!    opted in by its owner. Probing for valid ids therefore learns nothing beyond "exists", which
//!    is already implied by the owner publishing the URL.
//! 3. **Capability gate.** `capabilities.http` defaults to false and a malformed capabilities blob
//!    parses to false, so ingress is never enabled by accident.
//! 4. **Rate limit**, counted in Postgres so it holds across replicas.
//! 5. **Header scrubbing.** Every `x-wheel-*` header from the caller is dropped before we add our
//!    own `x-wheel-ingress: 1`, so a public caller cannot forge the marker the engine trusts.

use crate::auth::extractor::load_unauthenticated_for_ingress;
use crate::error::{ApiError, ApiResult};
use crate::http::hop;
use crate::routes::proxy::{refuse_ambiguous_path, upstream_url};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::response::Response;
use futures_util::StreamExt;
use uuid::Uuid;

/// Headers the caller may never set on an ingress request; we own this namespace.
const WHEEL_PREFIX: &str = "x-wheel-";

pub async fn ingress(
    State(state): State<AppState>,
    Path((project_id, rest)): Path<(Uuid, String)>,
    client: Option<axum::Extension<crate::http::client_ip::ClientIp>>,
    req: Request,
) -> ApiResult<Response> {
    refuse_ambiguous_path(&rest)?;

    // Unknown project → 404. This lookup deliberately has no owner predicate: ingress is public by
    // design. It is the only place in the codebase allowed to load a project without ownership,
    // which is why the function it calls is named to stand out in review.
    let project = load_unauthenticated_for_ingress(&state, &project_id).await?;

    if !project.capabilities.http {
        // Distinct from 404 on purpose (the brief requires it), and safe: reaching this response
        // requires guessing a v4 UUID, which is not a feasible enumeration strategy.
        return Err(ApiError::Forbidden("http capability disabled"));
    }

    // Counted only after we know the project is real, so random-UUID traffic cannot make us write
    // an unbounded number of counter rows.
    state.ingress_limiter.check(&state.db, &project_id).await?;

    let upstream = upstream_url(
        &state.ingress_base_url(&project_id),
        &rest,
        req.uri().query(),
    )?;

    let method = req.method().clone();
    // The proxy-asserted identity is dropped here too. Public ingress never authenticates anyone,
    // so it is not a credential on THIS path — but a deployment behind an authenticating proxy has
    // one attached to every request the proxy forwards, including these, and relaying it would put
    // "who the edge says is calling" in front of an agent.
    let mut headers = hop::sanitize_for_upstream(
        req.headers(),
        &[WHEEL_PREFIX],
        &crate::http::actor::credential_headers(&state.cfg),
    );
    headers.insert(hop::header_name("x-wheel-ingress"), "1".parse().unwrap());
    // The engine keys its per-caller ingress limit and `ip_allow` on this, and may trust it: the
    // caller's own x-wheel-* headers were dropped just above, so only we can have set it.
    if let Some(axum::Extension(crate::http::client_ip::ClientIp(ip))) = client {
        headers.insert(
            hop::header_name("x-wheel-client-ip"),
            ip.to_string().parse().unwrap(),
        );
    }

    let body = axum::body::to_bytes(req.into_body(), state.cfg.ingress_body_limit_bytes)
        .await
        .map_err(|_| ApiError::PayloadTooLarge)?;

    let resp = state
        .http
        .request(method, upstream)
        .headers(headers)
        .bearer_auth(state.cfg.host_secret.expose())
        .body(body)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                ApiError::GatewayTimeout
            } else {
                tracing::warn!(error = ?e, "ingress proxy request failed");
                ApiError::BadGateway("host unreachable")
            }
        })?;

    let status = resp.status();
    let out_headers = hop::sanitize_from_upstream(resp.headers());

    // An engine that serves endpoints answers an unknown path with our envelope and a
    // `no_such_endpoint` code. A 404 with no body at all comes from an engine that has no
    // `/ingress/*` route — nothing is wrong with the caller's path, the feature is not there — and
    // relaying it unchanged tells the operator they made a typo. 501 says which it is. A 404 that
    // does carry a body is the endpoint's own answer and passes through untouched.
    // Only the first non-empty chunk is read to tell the two apart; the rest streams like any
    // other answer, so an endpoint's 404 body is never buffered whole (it is agent-controlled).
    let body = if status == axum::http::StatusCode::NOT_FOUND {
        let mut resp = resp;
        let first = loop {
            match resp.chunk().await {
                Ok(Some(chunk)) if chunk.is_empty() => continue,
                Ok(next) => break next,
                Err(e) => {
                    tracing::warn!(error = ?e, "reading the ingress response failed");
                    return Err(ApiError::BadGateway("engine response truncated"));
                }
            }
        };
        let Some(first) = first else {
            return Err(ApiError::IngressUnavailable);
        };
        let rest = resp.bytes_stream();
        Body::from_stream(
            futures_util::stream::once(async move { Ok::<_, reqwest::Error>(first) }).chain(rest),
        )
    } else {
        Body::from_stream(resp.bytes_stream())
    };

    let mut builder = Response::builder().status(status);
    for (k, v) in out_headers.iter() {
        builder = builder.header(k, v);
    }
    builder
        .body(body)
        .map_err(|e| ApiError::Internal(anyhow::Error::new(e).context("building ingress response")))
}
