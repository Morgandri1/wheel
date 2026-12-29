// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

pub mod admin;
pub mod apply;
pub mod auth;
pub mod boot;
pub mod config;
pub mod create_limits;
pub mod crypto;
pub mod db;
pub mod error;
pub mod expose_audit;
pub mod flags;
pub mod http;
pub mod membership;
pub mod models;
pub mod orchestrator;
pub mod routes;
pub mod state;

use axum::routing::{delete, get, patch, post, put};
use axum::Router;
use state::AppState;
use tower_http::cors::{AllowHeaders, AllowMethods, AllowOrigin, CorsLayer};

/// CORS for the browser app.
///
/// The origin allowlist is the boundary, and it is the only one here. Methods and headers are
/// mirrored from the preflight rather than listed, because a hand-kept list is a second copy of
/// what the router serves and it drifted: the vault write is a PUT, PUT was missing, and the
/// operator saw "Can't reach the API" instead of a 405 anyone could have read. Mirroring cannot
/// drift — a method the router does not serve gets a 405 with a body, which is the honest answer,
/// and nothing is granted that a non-browser client did not already have.
///
/// Note what this is *not*: `Any` origin combined with credentials. The web app authenticates with
/// an `x-auth-token` header rather than cookies, so we never need `allow_credentials`, and the
/// explicit origin allowlist keeps a hostile page from scripting the API with a user's token.
pub fn cors_layer(allowed_origins: &[String]) -> CorsLayer {
    let origins: Vec<axum::http::HeaderValue> = allowed_origins
        .iter()
        .filter_map(|o| o.parse().ok())
        .collect();

    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods(AllowMethods::mirror_request())
        .allow_headers(AllowHeaders::mirror_request())
        .max_age(std::time::Duration::from_secs(600))
}

/// CORS for the public ingress route.
///
/// `/p/<project>/<path>` is a public URL by definition — an endpoint node's whole purpose is that
/// anyone can call it — so restricting which page may *read* the reply protects nothing and only
/// stops the board's own "test this endpoint" button from showing what came back. No credentials
/// are allowed with it, so a browser cannot use a visitor's session to reach one.
pub fn public_cors_layer() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::any())
        .allow_methods(AllowMethods::mirror_request())
        .allow_headers(AllowHeaders::mirror_request())
        .max_age(std::time::Duration::from_secs(600))
}

pub fn build_router(state: AppState, allowed_origins: &[String]) -> Router {
    Router::new()
        .route("/healthz", get(routes::health::healthz))
        // Unauthenticated, like /healthz: a deploy gate runs before anyone has a token, and the
        // answer is a single bit that reveals nothing.
        .route("/v1/host/healthz", get(routes::health::host_healthz))
        // Unauthenticated capability discovery, mirroring GET /v1/engine one layer up: what this
        // API-layer build can do, checked before a client depends on it.
        .route("/v1/info", get(routes::info::info))
        // Local auth. These 404 when AUTH_MODE is not `local`, so a provider swap cannot leave a
        // second way in.
        .route("/v1/auth/signup", post(routes::auth::signup))
        .route("/v1/auth/login", post(routes::auth::login))
        .route("/v1/auth/logout", post(routes::auth::logout))
        .route("/v1/auth/me", get(routes::auth::me))
        .route("/v1/auth/password", post(routes::auth::change_password))
        .route("/v1/auth/users", post(routes::auth::create_account))
        .route("/v1/auth/tokens", post(routes::tokens::create))
        .route("/v1/auth/tokens", get(routes::tokens::list))
        .route("/v1/auth/tokens/{id}", delete(routes::tokens::revoke))
        // External identity administration. These 404 unless AUTH_MODE=external, so a deployment
        // that does not use external auth has no such surface at all.
        .route(
            "/v1/auth/external-identities",
            get(routes::external_identities::list).post(routes::external_identities::link),
        )
        .route(
            "/v1/auth/external-identities/{id}",
            delete(routes::external_identities::disable),
        )
        // Redeeming an invite takes AuthUser, not ProjectScope: the caller is not a member yet.
        // Outside `/v1/projects/{id}` for the same reason — the invite names the project.
        .route("/v1/invites/accept", post(routes::members::accept))
        // The operator MCP server. Its own tiny router so the origin allowlist
        // reaches the handler as an Extension; merged before the CORS layer, so
        // it is covered by the same policy as everything else.
        .merge(
            Router::new()
                .route("/v1/mcp", post(routes::mcp::post))
                .layer(axum::Extension(routes::mcp::AllowedOrigins(
                    std::sync::Arc::new(allowed_origins.to_vec()),
                ))),
        )
        // Feature flags (docs/plans/releases-and-flags.md §2.4–§2.5). Every write route here
        // answers 404 to anyone who may not write it.
        // A static segment under …/flags/ shadows a flag of that name, so it must be listed in
        // wheel_core::flags::RESERVED (today: "apply"; "resolve" requested).
        .route("/v1/flags", get(routes::flags::served))
        .route(
            "/v1/admin/flags",
            get(routes::flags::admin_list).fallback(routes::flags::no_such_route),
        )
        .route(
            "/v1/admin/flags/apply",
            post(routes::flags::admin_apply).fallback(routes::flags::no_such_route),
        )
        .route(
            "/v1/admin/flags/resolve",
            post(routes::flags::admin_resolve).fallback(routes::flags::no_such_route),
        )
        .route(
            "/v1/admin/limits",
            get(routes::limits::admin_limits).fallback(routes::flags::no_such_route),
        )
        .route(
            "/v1/admin/flags/{name}",
            put(routes::flags::admin_set).fallback(routes::flags::no_such_route),
        )
        // Task 31: the audit of every change to a vault wire's `expose`. Project admin, 404 below.
        .route(
            "/v1/projects/{id}/audit/expose",
            get(routes::expose_audit::project_audit).fallback(routes::flags::no_such_route),
        )
        .route(
            "/v1/projects/{id}/flags",
            get(routes::flags::project_list).fallback(routes::flags::no_such_route),
        )
        .route(
            "/v1/projects/{id}/flags/apply",
            post(routes::flags::project_apply).fallback(routes::flags::no_such_route),
        )
        .route(
            "/v1/projects/{id}/flags/resolve",
            post(routes::flags::project_resolve).fallback(routes::flags::no_such_route),
        )
        .route(
            "/v1/projects/{id}/flags/{name}",
            put(routes::flags::project_set).fallback(routes::flags::no_such_route),
        )
        .route("/v1/projects", post(routes::projects::create))
        .route("/v1/projects", get(routes::projects::list))
        // Create + capability-patch + apply + rollback-on-failure, one atomic server sequence —
        // docs/proposals/wow-templates-instantiate-route.md. A static segment, checked before the
        // dynamic `{id}` routes below by the router regardless of declaration order.
        .route(
            "/v1/projects/instantiate",
            post(routes::instantiate::instantiate),
        )
        .route("/v1/projects/{id}", get(routes::projects::get_one))
        .route("/v1/projects/{id}", patch(routes::projects::update))
        .route("/v1/projects/{id}", delete(routes::projects::destroy))
        .route("/v1/projects/{id}/start", post(routes::projects::start))
        .route("/v1/projects/{id}/stop", post(routes::projects::stop))
        .route("/v1/projects/{id}/restart", post(routes::projects::restart))
        .route("/v1/projects/{id}/ws-ticket", post(routes::ws_ticket::mint))
        // Membership. Reading is a guest capability; changing anything is admin.
        .route(
            "/v1/projects/{id}/members",
            get(routes::members::list).post(routes::members::grant),
        )
        .route(
            "/v1/projects/{id}/members/{user_id}",
            delete(routes::members::revoke),
        )
        // Invites are admin throughout, listing included: an invite is a credential, so even its
        // existence and tier are facts about who is about to gain access.
        .route(
            "/v1/projects/{id}/invites",
            get(routes::members::list_invites).post(routes::members::create_invite),
        )
        .route(
            "/v1/projects/{id}/invites/{invite_id}",
            delete(routes::members::revoke_invite),
        )
        // Realise a builder-emitted board. Validated against the wire matrix before anything is
        // created; 207 rather than 200 when only part of it landed.
        .route(
            "/v1/projects/{id}/board/apply",
            post(routes::board_apply::apply_board),
        )
        // The Workflow Builder's conversation, streamed as SSE. Its own route rather than the
        // engine wildcard: that path shares a 30s client timeout, which would cut a turn short.
        .route(
            "/v1/projects/{id}/builder/turns",
            post(routes::builder::turns),
        )
        // Registered before the engine wildcard: this one route also accepts a single-use ticket
        // in the query string, because browsers cannot set headers on a WebSocket handshake.
        .route(
            "/v1/projects/{id}/engine/v1/events",
            axum::routing::any(routes::proxy::engine_events),
        )
        // Authenticated engine proxy. `any` because the engine control plane uses every verb, and
        // the WebSocket upgrade for /engine/v1/events arrives as a GET.
        .route(
            "/v1/projects/{id}/engine/{*rest}",
            axum::routing::any(routes::proxy::engine_proxy),
        )
        // The CORS allowlist, reachable by the auth extractor. Under proxy-header auth the
        // credential is ambient, so `auth::external::refuse_cross_origin` refuses a page that is
        // not on this list — a control CORS itself cannot provide, because the engine proxy
        // accepts every verb and content type and therefore is not always preflighted.
        .layer(axum::Extension(auth::external::AllowedOrigins(
            std::sync::Arc::new(allowed_origins.to_vec()),
        )))
        .layer(cors_layer(allowed_origins))
        // Public ingress. No auth by design; gated on the project's `http` capability. Merged after
        // the layer above so it carries its own, permissive, CORS instead of the app allowlist.
        .merge(
            Router::new()
                .route(
                    "/p/{project_id}/{*rest}",
                    axum::routing::any(routes::ingress::ingress),
                )
                .layer(public_cors_layer()),
        )
        .with_state(state)
}
