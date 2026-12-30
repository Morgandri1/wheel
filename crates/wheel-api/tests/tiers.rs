// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! What a lower tier can attempt, and be refused.
//!
//! `docs/proposals/shared-projects.md` §5 is the specification — every route in exactly one of
//! admin, prompter, guest, and anything unlisted refused. This file is what makes that specification
//! *mechanical*: a handler that forgets its `require` call, or an engine path that nobody wrote a
//! policy row for, fails here rather than shipping.
//!
//! Two axes, and the second is the one that would be missed by testing only the obvious path:
//!
//!   * **honest** — the caller's real tier is lower than the route needs.
//!   * **forged** — the caller supplies `x-wheel-actor-*` headers claiming a tier they do not hold.
//!     This is the hole at `routes/proxy.rs` where `sanitize_for_upstream` was given an empty
//!     prefix list — `redteam/findings/052-authenticated-proxy-does-not-strip-x-wheel-namespace.md`
//!     — so it is tested as its own axis rather than assumed covered by the honest one.
//!
//! Runs on SQLite so it needs no `TEST_DATABASE_URL` and runs everywhere.

// Exercises the SQLite backend, so it exists only in a build that has one.
#![cfg(feature = "sqlite")]

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use serde_json::json;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;
use wheel_api::config::{AuthMode, Config, Env, SignupPolicy};
use wheel_api::crypto::Secret;
use wheel_api::db::Db;
use wheel_api::orchestrator::{NoopOrchestrator, Orchestrator};
use wheel_api::state::{AppState, Inner};

/// Everything the engine actually received: the request target and the headers that survived the
/// API's hop. Both matter — the target proves the path was forwarded, the headers prove what the
/// API asserted about the caller.
#[derive(Clone, Default)]
struct EngineLog(Arc<Mutex<Vec<(String, HeaderMap)>>>);

impl EngineLog {
    fn take(&self) -> Vec<(String, HeaderMap)> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }

    /// The single request the engine saw, or a panic naming how many it saw instead.
    fn only(&self) -> (String, HeaderMap) {
        let mut all = self.take();
        assert_eq!(all.len(), 1, "expected exactly one upstream request");
        all.pop().unwrap()
    }
}

async fn recording_engine() -> (String, EngineLog) {
    recording_engine_with_board(json!({"nodes": []})).await
}

/// As [`recording_engine`], but `GET /v1/board` answers with the given body instead of the
/// generic `{"ok": true}` — for a test whose apply has to see a real existing node (a deletion,
/// for instance, which `apply::validate` refuses unless the target is genuinely on the board).
/// Every other path, DELETE included, still falls through to the same recorder.
async fn recording_engine_with_board(board: serde_json::Value) -> (String, EngineLog) {
    let log = EngineLog::default();
    let app = Router::new()
        .route(
            "/v1/engine",
            axum::routing::get(
                |State(log): State<EngineLog>, req: Request<Body>| async move {
                    log.0
                        .lock()
                        .unwrap()
                        .push(("/v1/engine".into(), req.headers().clone()));
                    axum::Json(
                        serde_json::json!({"version":"test", "build":"test", "api_version":"v1",
                "harnesses":["claude"], "profiles":["sandboxed"], "features":[]}),
                    )
                },
            ),
        )
        .route(
            "/v1/board",
            axum::routing::get({
                let log = log.clone();
                move |req: Request<Body>| {
                    let log = log.clone();
                    let board = board.clone();
                    async move {
                        log.0
                            .lock()
                            .unwrap()
                            .push(("/v1/board".into(), req.headers().clone()));
                        axum::Json(board)
                    }
                }
            }),
        )
        .fallback(
            |State(log): State<EngineLog>, req: Request<Body>| async move {
                let target = req
                    .uri()
                    .path_and_query()
                    .map(|p| p.as_str().to_string())
                    .unwrap_or_default();
                log.0.lock().unwrap().push((target, req.headers().clone()));
                axum::Json(json!({"ok": true}))
            },
        )
        .with_state(log.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), log)
}

fn cfg(db_url: &str) -> Config {
    Config {
        env: Env::Prod,
        bind_addr: "127.0.0.1:0".into(),
        database_url: db_url.into(),
        jwks_url: "https://clerk.test/jwks".into(),
        jwks_issuer: "https://clerk.test".into(),
        jwks_azp: vec![],
        dev_secret: None,
        auth_mode: AuthMode::Local,
        session_secret: Secret::new("session-secret-that-is-at-least-32-chars"),
        signup: SignupPolicy::Open,
        external: None,
        master_key: [3u8; 32],
        host_url: "http://host.invalid".into(),
        host_secret: Secret::new("host-secret"),
        engine_port: 7000,
        public_base_url: "https://api.wheel.test".into(),
        max_projects_per_user: 20,
        ingress_rate_per_min: 10_000,
        ingress_body_limit_bytes: 5 * 1024 * 1024,
        proxy_timeout_secs: 30,
        host_connect_timeout_secs: 3,
        ws_max_bridges_per_project: 16,
        ws_max_lifetime_secs: 3600,
    }
}

struct Harness {
    app: Router,
    db: Db,
    engine: EngineLog,
    /// Created the project, so admin of it.
    creator: String,
    creator_id: String,
    prompter: String,
    prompter_id: String,
    guest: String,
    guest_id: String,
    /// A member of nothing.
    outsider: String,
    outsider_id: String,
    project: String,
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    call_with(app, method, uri, token, body, &[]).await
}

/// The same, plus arbitrary extra request headers — how a forged `x-wheel-*` is presented.
async fn call_with(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<serde_json::Value>,
    extra: &[(&str, &str)],
) -> (StatusCode, serde_json::Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        req = req.header("x-auth-token", t);
    }
    for (k, v) in extra {
        req = req.header(*k, *v);
    }
    let req = match body {
        Some(b) => req
            .header("content-type", "application/json")
            .body(Body::from(b.to_string()))
            .unwrap(),
        None => req.body(Body::empty()).unwrap(),
    };
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
}

async fn signup(app: &Router, email: &str) -> (String, String) {
    let (status, body) = call(
        app,
        "POST",
        "/v1/auth/signup",
        None,
        Some(json!({"email": email, "password": "Correct-Horse-9!"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "signup failed: {body}");
    let token = body["token"].as_str().expect("a token").to_string();
    let (_, me) = call(app, "GET", "/v1/auth/me", Some(&token), None).await;
    let id = me["id"].as_str().expect("an id").to_string();
    (token, id)
}

async fn harness() -> Harness {
    let (engine_base, engine) = recording_engine().await;
    harness_with_engine(engine_base, engine).await
}

/// As [`harness`], against a caller-supplied engine — for a test that needs the mock to answer a
/// specific request (e.g. `GET /v1/board` describing a node that already exists) rather than the
/// generic `{"ok": true}` every other test here relies on.
async fn harness_with_engine(engine_base: String, engine: EngineLog) -> Harness {
    let path = std::env::temp_dir().join(format!("wheel-tiers-{}.db", uuid::Uuid::new_v4()));
    let url = format!("sqlite://{}", path.display());
    let db = Db::connect(&url).await.expect("connect and migrate");

    let state = AppState::new(Inner {
        jwks: wheel_api::auth::jwks::JwksCache::new(
            "https://clerk.test/jwks".into(),
            reqwest::Client::new(),
        ),
        cfg: cfg(&url),
        db: db.clone(),
        http: reqwest::Client::new(),
        orch: Arc::new(NoopOrchestrator) as Arc<dyn Orchestrator>,
        ingress_limiter: wheel_api::http::ratelimit::RateLimiter::new(10_000),
        auth_limiter: wheel_api::http::authlimit::AuthLimiter::new(10_000, 10_000),
        engine_base_override: Some(engine_base),
        membership: wheel_api::membership::MembershipEvents::new(),
        external_jwks: None,
        bridges: wheel_api::http::bridges::BridgeCounter::new(),
    });
    let app = wheel_api::build_router(state, &[]);

    let (creator, creator_id) = signup(&app, "creator@example.com").await;
    let (prompter, prompter_id) = signup(&app, "prompter@example.com").await;
    let (guest, guest_id) = signup(&app, "guest@example.com").await;
    let (outsider, outsider_id) = signup(&app, "outsider@example.com").await;

    let (status, project) = call(
        &app,
        "POST",
        "/v1/projects",
        Some(&creator),
        Some(json!({"name": "shared"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create failed: {project}");
    let project = project["id"].as_str().expect("a project id").to_string();

    for (id, role) in [(&prompter_id, "prompter"), (&guest_id, "guest")] {
        let (status, body) = call(
            &app,
            "POST",
            &format!("/v1/projects/{project}/members"),
            Some(&creator),
            Some(json!({"user_id": id, "role": role})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "granting {role} failed: {body}"
        );
    }

    engine.take();
    Harness {
        app,
        db,
        engine,
        creator,
        creator_id,
        prompter,
        prompter_id,
        guest,
        guest_id,
        outsider,
        outsider_id,
        project,
    }
}

const AGENT: &str = "3f2504e0-4f89-11d3-9a0c-0305e82c3301";

/// Engine paths, by the lowest tier that may reach them. The table under test is
/// `auth::policy::RULES`; this is the same information expressed as requests, so a rule that is
/// written but not reachable — or reachable but not written — shows up as a failure here.
fn engine_paths() -> Vec<(&'static str, String, &'static str)> {
    vec![
        ("GET", "v1/board".into(), "guest"),
        ("GET", "v1/engine".into(), "guest"),
        // Omitted before, which is exactly why the route could hardcode `GET` in its policy check
        // and still pass this matrix. A table the test does not drive is a table the route need not
        // honour.
        ("GET", "v1/events".into(), "guest"),
        ("GET", format!("v1/agents/{AGENT}/log"), "guest"),
        ("GET", format!("v1/agents/{AGENT}/inbox"), "guest"),
        ("GET", format!("v1/agents/{AGENT}/inbox/{AGENT}"), "guest"),
        ("GET", format!("v1/tables/{AGENT}/rows"), "guest"),
        ("GET", format!("v1/tools/{AGENT}/ops"), "guest"),
        ("GET", format!("v1/agents/{AGENT}/auth"), "guest"),
        ("POST", format!("v1/agents/{AGENT}/send"), "prompter"),
        ("POST", format!("v1/agents/{AGENT}/start"), "prompter"),
        ("POST", format!("v1/agents/{AGENT}/stop"), "prompter"),
        ("POST", format!("v1/agents/{AGENT}/restart"), "prompter"),
        ("POST", format!("v1/agents/{AGENT}/clear"), "prompter"),
        ("PUT", format!("v1/nodes/{AGENT}/content"), "prompter"),
        ("POST", format!("v1/tables/{AGENT}/query"), "prompter"),
        ("POST", "v1/nodes".into(), "admin"),
        ("PATCH", format!("v1/nodes/{AGENT}"), "admin"),
        ("DELETE", format!("v1/nodes/{AGENT}"), "admin"),
        ("POST", "v1/wires".into(), "admin"),
        ("DELETE", "v1/wires".into(), "admin"),
        ("GET", format!("v1/vault/{AGENT}"), "admin"),
        ("PUT", format!("v1/vault/{AGENT}/KEY"), "admin"),
        ("DELETE", format!("v1/vault/{AGENT}/KEY"), "admin"),
        ("DELETE", format!("v1/agents/{AGENT}/auth"), "admin"),
        ("POST", format!("v1/agents/{AGENT}/auth/begin"), "admin"),
        ("POST", format!("v1/agents/{AGENT}/auth/complete"), "admin"),
        ("POST", format!("v1/tools/{AGENT}/call"), "admin"),
        ("POST", "v1/tools/import".into(), "admin"),
        ("POST", format!("v1/tools/{AGENT}/import"), "admin"),
        ("GET", "v1/builder/credential".into(), "admin"),
        ("PUT", "v1/builder/credential".into(), "admin"),
        ("DELETE", "v1/builder/credential".into(), "admin"),
    ]
}

fn rank(tier: &str) -> u8 {
    match tier {
        "guest" => 0,
        "prompter" => 1,
        _ => 2,
    }
}

// --------------------------------------------------------------------------- honest refusals

/// The core matrix: for every engine path, every tier below it is refused and the request never
/// reaches the engine at all.
#[tokio::test]
async fn a_lower_tier_is_refused_every_engine_path_above_it() {
    let h = harness().await;
    let actors = [
        ("guest", &h.guest),
        ("prompter", &h.prompter),
        ("admin", &h.creator),
    ];

    for (method, path, needed) in engine_paths() {
        for (tier, token) in actors {
            let uri = format!("/v1/projects/{}/engine/{path}", h.project);
            let (status, _) = call(&h.app, method, &uri, Some(token), Some(json!({}))).await;

            if rank(tier) < rank(needed) {
                assert_eq!(
                    status,
                    StatusCode::FORBIDDEN,
                    "a {tier} reached {method} {path}, which needs {needed}"
                );
                assert!(
                    h.engine.take().is_empty(),
                    "a refused {method} {path} still reached the engine as {tier}"
                );
            } else {
                assert_ne!(
                    status,
                    StatusCode::FORBIDDEN,
                    "a {tier} was refused {method} {path}, which only needs {needed}"
                );
                assert_eq!(
                    h.engine.take().len(),
                    1,
                    "an allowed {method} {path} did not reach the engine as {tier}"
                );
            }
        }
    }
}

/// The node-token realm is refused to everyone, admins included. It is the agent-token plane, and
/// the API cannot attribute an actor there — so it refuses to carry one.
#[tokio::test]
async fn the_cli_realm_is_refused_to_every_tier_including_admin() {
    let h = harness().await;
    for token in [&h.guest, &h.prompter, &h.creator] {
        for path in [
            "v1/cli/whoami",
            "v1/cli/msg",
            "v1/cli/secret",
            "v1/cli/query",
        ] {
            let uri = format!("/v1/projects/{}/engine/{path}", h.project);
            let (status, _) = call(&h.app, "POST", &uri, Some(token), Some(json!({}))).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path} was reachable");
            assert!(h.engine.take().is_empty(), "{path} reached the engine");
        }
    }
}

/// Default DENY: an engine path with no policy row is unreachable, even for an admin. Adding a
/// route to the engine without adding a rule must make it invisible, not public.
#[tokio::test]
async fn an_engine_path_with_no_rule_is_refused_even_for_an_admin() {
    let h = harness().await;
    for path in ["v1/unknown", "v2/board", "v1", "v1/board/extra"] {
        let uri = format!("/v1/projects/{}/engine/{path}", h.project);
        let (status, _) = call(&h.app, "GET", &uri, Some(&h.creator), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path} was reachable");
        assert!(h.engine.take().is_empty(), "{path} reached the engine");
    }
    // A method nobody granted on a path somebody did.
    let uri = format!("/v1/projects/{}/engine/v1/board", h.project);
    let (status, _) = call(&h.app, "DELETE", &uri, Some(&h.creator), None).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "DELETE /v1/board was reachable"
    );
}

/// API routes, as opposed to proxied engine paths. Each handler carries its own `require`, and this
/// is what proves none of them forgot.
#[tokio::test]
async fn a_lower_tier_is_refused_every_admin_api_route() {
    let h = harness().await;
    let p = &h.project;
    let admin_only: Vec<(&str, String, Option<serde_json::Value>)> = vec![
        (
            "PATCH",
            format!("/v1/projects/{p}"),
            Some(json!({"name": "renamed"})),
        ),
        ("POST", format!("/v1/projects/{p}/start"), None),
        ("POST", format!("/v1/projects/{p}/stop"), None),
        ("POST", format!("/v1/projects/{p}/restart"), None),
        (
            "POST",
            format!("/v1/projects/{p}/board/apply"),
            Some(json!({"board": {"nodes": [], "wires": []}})),
        ),
        (
            "POST",
            format!("/v1/projects/{p}/members"),
            Some(json!({"user_id": "x", "role": "guest"})),
        ),
        ("DELETE", format!("/v1/projects/{p}/members/x"), None),
        ("GET", format!("/v1/projects/{p}/invites"), None),
        (
            "POST",
            format!("/v1/projects/{p}/invites"),
            Some(json!({"role": "guest"})),
        ),
        ("DELETE", format!("/v1/projects/{p}"), None),
        (
            "POST",
            format!("/v1/projects/{p}/builder/turns"),
            Some(json!({"turns": []})),
        ),
    ];

    for (method, uri, body) in admin_only {
        for (tier, token) in [("guest", &h.guest), ("prompter", &h.prompter)] {
            let (status, _) = call(&h.app, method, &uri, Some(token), body.clone()).await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "a {tier} reached {method} {uri}"
            );
        }
    }
}

/// Reading the project and taking a ws-ticket are guest capabilities: a guest who cannot read is
/// not a tier, it is an exclusion.
#[tokio::test]
async fn a_guest_may_read_the_project_and_take_a_ticket() {
    let h = harness().await;
    let (status, body) = call(
        &h.app,
        "GET",
        &format!("/v1/projects/{}", h.project),
        Some(&h.guest),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["tier"], "guest",
        "the response says what the caller may do"
    );

    let (status, _) = call(
        &h.app,
        "POST",
        &format!("/v1/projects/{}/ws-ticket", h.project),
        Some(&h.guest),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

/// A non-member gets 404, never 403. 403 would confirm the project exists, which is the
/// enumeration oracle `load_member` keeps closed by making access a `WHERE` predicate.
#[tokio::test]
async fn a_non_member_is_told_nothing_at_all() {
    let h = harness().await;
    for (method, suffix) in [
        ("GET", ""),
        ("PATCH", ""),
        ("DELETE", ""),
        ("POST", "/stop"),
    ] {
        let (status, _) = call(
            &h.app,
            method,
            &format!("/v1/projects/{}{suffix}", h.project),
            Some(&h.outsider),
            Some(json!({"name": "x"})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{method} leaked the project's existence to a non-member"
        );
    }
    let (status, _) = call(
        &h.app,
        "GET",
        &format!("/v1/projects/{}/engine/v1/board", h.project),
        Some(&h.outsider),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A revoked member is a non-member: 404 again, not 403, and the same on the next request rather
/// than only after something expires.
#[tokio::test]
async fn a_revoked_member_stops_being_a_member() {
    let h = harness().await;
    let uri = format!("/v1/projects/{}", h.project);

    let (status, _) = call(&h.app, "GET", &uri, Some(&h.prompter), None).await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = call(
        &h.app,
        "DELETE",
        &format!("/v1/projects/{}/members/{}", h.project, h.prompter_id),
        Some(&h.creator),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, _) = call(&h.app, "GET", &uri, Some(&h.prompter), None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a revoked member still had access"
    );
}

// --------------------------------------------------------------------------- the creator

/// The creator's admin comes from `projects.owner_id`, so there is nothing to demote and no row to
/// remove. Both attempts are refused rather than silently doing nothing, which is what would
/// happen if the two sources of truth were allowed to coexist.
#[tokio::test]
async fn the_creator_cannot_be_demoted_or_removed() {
    let h = harness().await;
    let (status, _) = call(
        &h.app,
        "POST",
        &format!("/v1/projects/{}/members", h.project),
        Some(&h.creator),
        Some(json!({"user_id": h.creator_id, "role": "guest"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "the creator was given a role");

    let (status, _) = call(
        &h.app,
        "DELETE",
        &format!("/v1/projects/{}/members/{}", h.project, h.creator_id),
        Some(&h.creator),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "the creator was removed");

    // And they still are an admin afterwards.
    let (status, body) = call(
        &h.app,
        "GET",
        &format!("/v1/projects/{}", h.project),
        Some(&h.creator),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["tier"], "admin");
}

/// A second admin is possible — the ruling puts member management in that tier, which implies an
/// admin may make another — and they get the full admin surface, not a diminished one.
#[tokio::test]
async fn an_admin_who_is_not_the_creator_has_the_admin_surface() {
    let h = harness().await;
    let (status, _) = call(
        &h.app,
        "POST",
        &format!("/v1/projects/{}/members", h.project),
        Some(&h.creator),
        Some(json!({"user_id": h.prompter_id, "role": "admin"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // A rename is admin, and it must actually take effect rather than matching zero rows: the
    // statement is keyed on the project, not on `owner_id`, precisely so a non-creator admin works.
    let (status, body) = call(
        &h.app,
        "PATCH",
        &format!("/v1/projects/{}", h.project),
        Some(&h.prompter),
        Some(json!({"name": "renamed by the other admin"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "renamed by the other admin");
}

// --------------------------------------------------------------------------- finding 062

/// `redteam/findings/062-guest-tier-reads-full-agent-transcript.md`: the engine, not this table,
/// decides whether a guest sees transcript content (`docs/PROTOCOL.md`'s "Who may read message
/// bodies" section) — `policy.rs` can only gate the *route*, since matching never looks at the
/// body or query string. So the API's one load-bearing job for that fix is to get the guest's
/// real tier and identity to the engine UNCHANGED, on exactly this route, with the query string
/// that carries `?stream=transcript` intact — if the proxy ever dropped or mangled either, the
/// engine's own filtering would have nothing correct to filter on. This is the regression test
/// for that job specifically; `a_forged_actor_header_never_reaches_the_engine` below covers the
/// same mechanism on a different route and would not by itself catch a bug scoped to `/log`.
#[tokio::test]
async fn a_guests_log_request_carries_their_real_tier_and_the_stream_param_intact() {
    let h = harness().await;
    let uri = format!(
        "/v1/projects/{}/engine/v1/agents/{AGENT}/log?stream=transcript",
        h.project
    );
    let (status, _) = call(&h.app, "GET", &uri, Some(&h.guest), None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the route itself is guest-reachable"
    );

    let (target, headers) = h.engine.only();
    assert!(
        target.ends_with("?stream=transcript"),
        "the query string the engine's redaction depends on did not survive the proxy: {target}"
    );
    assert_eq!(
        headers.get("x-wheel-actor-id").map(|v| v.to_str().unwrap()),
        Some(h.guest_id.as_str()),
        "the engine cannot apply may_read_bodies(guest) without knowing who the guest is"
    );
    assert_eq!(
        headers.get("x-wheel-actor-tier").unwrap(),
        "guest",
        "the engine cannot apply may_read_bodies(guest) without being told the real tier"
    );
}

// --------------------------------------------------------------------------- forged headers

/// The forged axis. A caller who sets `x-wheel-actor-*` must not gain anything by it, and the
/// values that reach the engine must be the server's — *replacing* theirs, not sitting beside them.
#[tokio::test]
async fn a_forged_actor_header_never_reaches_the_engine() {
    let h = harness().await;
    let forged = [
        ("x-wheel-actor-id", "creator@example.com"),
        ("x-wheel-actor-tier", "admin"),
        ("x-wheel-actor-credential", "session"),
        ("x-wheel-ingress", "1"),
        ("x-wheel-client-ip", "203.0.113.9"),
        ("x-wheel-anything-else", "hello"),
    ];

    // On a route the guest IS allowed, so the request reaches the engine and we can read what
    // arrived. This is the case that proves replacement rather than mere absence.
    let uri = format!("/v1/projects/{}/engine/v1/board", h.project);
    let (status, _) = call_with(&h.app, "GET", &uri, Some(&h.guest), None, &forged).await;
    assert_eq!(status, StatusCode::OK);

    let (_, headers) = h.engine.only();
    assert_eq!(
        headers.get("x-wheel-actor-id").unwrap(),
        h.guest_id.as_str(),
        "the engine was told the forged actor, not the real one"
    );
    assert_eq!(headers.get("x-wheel-actor-tier").unwrap(), "guest");
    assert_eq!(headers.get("x-wheel-actor-credential").unwrap(), "session");
    // One value, not two: `HeaderMap` can hold both, and "ignored" would leave the forgery there.
    assert_eq!(headers.get_all("x-wheel-actor-tier").iter().count(), 1);
    assert_eq!(headers.get_all("x-wheel-actor-id").iter().count(), 1);
    // The rest of the namespace is stripped outright, including names we do not set ourselves.
    assert!(headers.get("x-wheel-ingress").is_none());
    assert!(headers.get("x-wheel-client-ip").is_none());
    assert!(headers.get("x-wheel-anything-else").is_none());
    // And the client's own credential never crosses the hop.
    assert!(headers.get("x-auth-token").is_none());
}

/// Forging a tier does not buy the route that tier would have opened.
#[tokio::test]
async fn a_forged_tier_does_not_open_a_route() {
    let h = harness().await;
    let forged = [
        ("x-wheel-actor-tier", "admin"),
        ("x-wheel-actor-id", "creator@example.com"),
    ];

    for (tier, token) in [("guest", &h.guest), ("prompter", &h.prompter)] {
        let uri = format!("/v1/projects/{}/engine/v1/vault/{AGENT}/KEY", h.project);
        let (status, _) =
            call_with(&h.app, "PUT", &uri, Some(token), Some(json!({})), &forged).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "a {tier} forged their way into the vault"
        );
        assert!(h.engine.take().is_empty());

        // And on the API's own routes, where the tier comes from the same place.
        let uri = format!("/v1/projects/{}", h.project);
        let (status, _) = call_with(&h.app, "DELETE", &uri, Some(token), None, &forged).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "a {tier} forged a project delete"
        );
    }
}

/// `board/apply` and `instantiate` reach the engine through `HttpBoardClient`, not through
/// `routes::proxy`. Policy and actor work applied only at the proxy would miss them entirely, so
/// they get their own assertion.
#[tokio::test]
async fn the_board_apply_path_carries_the_actor_and_refuses_lower_tiers() {
    let h = harness().await;
    let uri = format!("/v1/projects/{}/board/apply", h.project);
    let body = json!({"board": {"nodes": [], "wires": []}});

    for (tier, token) in [("guest", &h.guest), ("prompter", &h.prompter)] {
        let (status, _) = call(&h.app, "POST", &uri, Some(token), Some(body.clone())).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "a {tier} applied a board");
    }

    // As the creator it proceeds, and the engine read it did carries the actor.
    let (status, _) = call_with(
        &h.app,
        "POST",
        &uri,
        Some(&h.creator),
        Some(body),
        &[("x-wheel-actor-tier", "guest")],
    )
    .await;
    assert_ne!(status, StatusCode::FORBIDDEN);
    let seen = h.engine.take();
    assert!(!seen.is_empty(), "board/apply never reached the engine");
    for (target, headers) in seen {
        assert_eq!(
            headers.get("x-wheel-actor-id").map(|v| v.to_str().unwrap()),
            Some(h.creator_id.as_str()),
            "{target} arrived without the actor"
        );
        assert_eq!(
            headers.get("x-wheel-actor-tier").unwrap(),
            "admin",
            "{target} carried the forged tier"
        );
    }
}

/// The sibling to the test above, but exercising a REMOVAL. Found by adversarial mutation
/// testing: every test in this file still passed with `HttpBoardClient::delete_node`/
/// `delete_wire` reverted to a raw, unattributed request, because the empty board above never
/// deletes anything and this file's other checks never look at the DELETE calls' headers. Nothing
/// previously would have caught either method silently losing its actor headers and tier check —
/// exactly the risk `HttpBoardClient::request`'s own doc comment warns about.
#[tokio::test]
async fn a_deletion_through_board_apply_also_carries_the_actor() {
    let node_id = Uuid::new_v4();
    let (engine_base, engine) = recording_engine_with_board(json!({
        "nodes": [{
            "id": node_id,
            "name": "old-notes",
            "type": "ctx",
            "config": {"markdown": "stale"},
            "wires": [],
        }],
    }))
    .await;
    let h = harness_with_engine(engine_base, engine).await;
    let uri = format!("/v1/projects/{}/board/apply", h.project);
    let removal = json!({"nodes": [], "wires": [], "remove": {"nodes": ["old-notes"]}});

    // Deletions require the digest of a plan actually shown (ruling 3 / T11): preview first.
    let dry_run = json!({"board": removal, "allow_delete": true, "dry_run": true});
    let (status, plan) = call(&h.app, "POST", &uri, Some(&h.creator), Some(dry_run)).await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    let digest = plan["plan_digest"]
        .as_str()
        .expect("a plan digest")
        .to_string();
    h.engine.take(); // the preview's own board read, not what this test is checking

    let apply = json!({"board": removal, "allow_delete": true, "expect_plan": digest});
    let (status, report) = call(&h.app, "POST", &uri, Some(&h.creator), Some(apply)).await;
    assert_eq!(status, StatusCode::OK, "{report}");

    let seen = h.engine.take();
    let deletes: Vec<_> = seen
        .iter()
        .filter(|(target, _)| target.contains("/v1/nodes/"))
        .collect();
    assert_eq!(
        deletes.len(),
        1,
        "expected exactly one node delete reaching the engine: {seen:?}"
    );
    for (target, headers) in &seen {
        assert_eq!(
            headers.get("x-wheel-actor-id").map(|v| v.to_str().unwrap()),
            Some(h.creator_id.as_str()),
            "{target} arrived without the actor"
        );
        assert_eq!(
            headers.get("x-wheel-actor-tier").unwrap(),
            "admin",
            "{target} missing the actor's tier"
        );
    }
}

/// The builder's turns reach the engine through their own `reqwest` call in `routes::builder` —
/// neither the proxy nor `HttpBoardClient` — and that path once carried no actor at all, so the
/// engine read every builder turn as an anonymous guest. Nothing reads the tier there yet, which is
/// exactly why it went unnoticed: this pins it before something does. Lower tiers are refused by
/// `a_lower_tier_is_refused_every_admin_api_route`; this is only the half that reaches the engine.
#[tokio::test]
async fn the_builder_path_carries_the_actor() {
    let h = harness().await;
    let uri = format!("/v1/projects/{}/builder/turns", h.project);

    // A forged tier from the client must not survive into what the engine sees.
    let (status, _) = call_with(
        &h.app,
        "POST",
        &uri,
        Some(&h.creator),
        Some(json!({"turns": []})),
        &[("x-wheel-actor-tier", "guest")],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the turn should reach the engine");

    let (target, headers) = h.engine.only();
    assert_eq!(target, "/v1/builder/turns");
    assert_eq!(
        headers.get("x-wheel-actor-id").map(|v| v.to_str().unwrap()),
        Some(h.creator_id.as_str()),
        "the builder turn reached the engine without the actor"
    );
    assert_eq!(headers.get("x-wheel-actor-tier").unwrap(), "admin");
    assert_eq!(headers.get_all("x-wheel-actor-tier").iter().count(), 1);
    assert_eq!(headers.get("x-wheel-actor-credential").unwrap(), "session");
}

// --------------------------------------------------------------------------- invites

#[tokio::test]
async fn an_invite_grants_the_tier_it_names() {
    let h = harness().await;
    let (status, invite) = call(
        &h.app,
        "POST",
        &format!("/v1/projects/{}/invites", h.project),
        Some(&h.creator),
        Some(json!({"role": "prompter"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{invite}");
    let token = invite["token"]
        .as_str()
        .expect("an invite token")
        .to_string();
    assert!(token.starts_with("wi_"), "{token}");

    let (status, accepted) = call(
        &h.app,
        "POST",
        "/v1/invites/accept",
        Some(&h.outsider),
        Some(json!({"token": token})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    assert_eq!(accepted["role"], "prompter");
    assert_eq!(accepted["project_id"], h.project);

    // And it is real access, not just a row.
    let (status, body) = call(
        &h.app,
        "GET",
        &format!("/v1/projects/{}", h.project),
        Some(&h.outsider),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["tier"], "prompter");
}

/// A stale low-tier link must not become a way to demote someone. Accepting is idempotent and only
/// ever raises.
#[tokio::test]
async fn accepting_a_lower_invite_never_downgrades() {
    let h = harness().await;
    let (_, invite) = call(
        &h.app,
        "POST",
        &format!("/v1/projects/{}/invites", h.project),
        Some(&h.creator),
        Some(json!({"role": "guest"})),
    )
    .await;
    let token = invite["token"].as_str().unwrap().to_string();

    let (status, accepted) = call(
        &h.app,
        "POST",
        "/v1/invites/accept",
        Some(&h.prompter),
        Some(json!({"token": token})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        accepted["role"], "prompter",
        "a guest link demoted a prompter"
    );
}

/// Single-use by default: the count is consumed inside the redeeming statement, so a second
/// attempt finds nothing rather than racing the first.
#[tokio::test]
async fn an_invite_is_single_use_by_default() {
    let h = harness().await;
    let (_, invite) = call(
        &h.app,
        "POST",
        &format!("/v1/projects/{}/invites", h.project),
        Some(&h.creator),
        Some(json!({"role": "guest"})),
    )
    .await;
    let token = invite["token"].as_str().unwrap().to_string();

    let (first, _) = call(
        &h.app,
        "POST",
        "/v1/invites/accept",
        Some(&h.outsider),
        Some(json!({"token": token.clone()})),
    )
    .await;
    assert_eq!(first, StatusCode::OK);

    let (second, _) = call(
        &h.app,
        "POST",
        "/v1/invites/accept",
        Some(&h.outsider),
        Some(json!({"token": token})),
    )
    .await;
    assert_eq!(second, StatusCode::NOT_FOUND, "an invite was used twice");
}

/// A revoked invite is refused, and refused the same way an unknown one is — an invite link is a
/// credential, so the answer must not say which links exist.
#[tokio::test]
async fn a_revoked_invite_is_indistinguishable_from_an_unknown_one() {
    let h = harness().await;
    let (_, invite) = call(
        &h.app,
        "POST",
        &format!("/v1/projects/{}/invites", h.project),
        Some(&h.creator),
        Some(json!({"role": "guest"})),
    )
    .await;
    let token = invite["token"].as_str().unwrap().to_string();
    let id = invite["id"].as_str().unwrap().to_string();

    let (status, _) = call(
        &h.app,
        "DELETE",
        &format!("/v1/projects/{}/invites/{id}", h.project),
        Some(&h.creator),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (revoked, revoked_body) = call(
        &h.app,
        "POST",
        "/v1/invites/accept",
        Some(&h.outsider),
        Some(json!({"token": token})),
    )
    .await;
    let (unknown, unknown_body) = call(
        &h.app,
        "POST",
        "/v1/invites/accept",
        Some(&h.outsider),
        Some(json!({"token": "wi_nosuchtokenatallreallynone"})),
    )
    .await;
    assert_eq!(revoked, StatusCode::NOT_FOUND);
    assert_eq!(revoked, unknown);
    assert_eq!(revoked_body, unknown_body, "the two answers differ");
}

/// An email-locked invite checks the *account's verified* address, never a claim in the request.
#[tokio::test]
async fn an_email_locked_invite_only_opens_for_that_account() {
    let h = harness().await;
    let (status, invite) = call(
        &h.app,
        "POST",
        &format!("/v1/projects/{}/invites", h.project),
        Some(&h.creator),
        Some(json!({"role": "guest", "email": "outsider@example.com", "max_uses": 5})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{invite}");
    let token = invite["token"].as_str().unwrap().to_string();

    // A different account cannot redeem it, whatever it says about itself.
    let (wrong, _) = call(
        &h.app,
        "POST",
        "/v1/invites/accept",
        Some(&h.guest),
        Some(json!({"token": token.clone(), "email": "outsider@example.com"})),
    )
    .await;
    assert_eq!(wrong, StatusCode::NOT_FOUND, "the lock was bypassed");

    let (right, _) = call(
        &h.app,
        "POST",
        "/v1/invites/accept",
        Some(&h.outsider),
        Some(json!({"token": token})),
    )
    .await;
    assert_eq!(right, StatusCode::OK);
}

/// ADVERSARY F4 (PR #70 review verdict): `accept()` used to consume the invite's one use in the
/// SAME statement that checked the email lock, so the check ran AFTER the use was already spent --
/// a stranger who opened a forwarded, email-locked link burned it before ever being refused, and
/// the person it was actually for was then told the invite was already used. Fixed in `a84893b`
/// ("look first, consume second"), never exercised until now (that commit's own message: "NOT
/// verified"). Proves the fix directly: a wrong-email attempt is refused AND spends nothing, so the
/// intended recipient can still redeem the same single-use invite afterward.
///
/// Mutation-checked: reverting `accept()` to the single `UPDATE ... uses = uses + 1 ... RETURNING`
/// (email/role checked on the returned row, after the increment already committed) makes the
/// intended recipient's own redemption fail with UNAUTHORIZED instead of OK.
#[tokio::test]
async fn a_wrong_email_attempt_on_a_locked_invite_does_not_spend_a_use() {
    let h = harness().await;
    let (status, invite) = call(
        &h.app,
        "POST",
        &format!("/v1/projects/{}/invites", h.project),
        Some(&h.creator),
        Some(json!({"role": "guest", "email": "intended@example.com", "max_uses": 1})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{invite}");
    let token = invite["token"].as_str().unwrap().to_string();

    // A stranger opens the forwarded link.
    let (wrong, _) = call(
        &h.app,
        "POST",
        "/v1/invites/accept",
        Some(&h.outsider),
        Some(json!({"token": token.clone()})),
    )
    .await;
    assert_eq!(
        wrong,
        StatusCode::NOT_FOUND,
        "a mismatched email must be refused"
    );

    // The one use must still be there for the person the invite was actually sent to.
    let (intended, _) = signup(&h.app, "intended@example.com").await;
    let (right, accepted) = call(
        &h.app,
        "POST",
        "/v1/invites/accept",
        Some(&intended),
        Some(json!({"token": token})),
    )
    .await;
    assert_eq!(
        right,
        StatusCode::OK,
        "the wrong attempt must not have spent the invite's one use: {accepted}"
    );
}

/// ADVERSARY F5 (PR #70 review verdict): without this, removing somebody from a project was
/// cosmetic -- the invite link they originally joined with still redeemed and restored their role,
/// so a revoked member could walk back in as often as they liked. Fixed in `a84893b` alongside F4,
/// same "never verified" status. Proves it directly: a member joins via invite, is revoked, and
/// re-presents the SAME still-valid (unexpired, uses remaining) token -- must be refused, and their
/// access must stay revoked afterward.
///
/// Mutation-checked: removing the `was_revoked` check in `accept()` makes the second redemption
/// succeed and restores the member's access.
#[tokio::test]
async fn a_revoked_member_cannot_walk_back_in_with_the_invite_they_joined_on() {
    let h = harness().await;
    let (_, invite) = call(
        &h.app,
        "POST",
        &format!("/v1/projects/{}/invites", h.project),
        Some(&h.creator),
        Some(json!({"role": "prompter", "max_uses": 5})),
    )
    .await;
    let token = invite["token"].as_str().unwrap().to_string();

    let (member, member_id) = signup(&h.app, "walkback@example.com").await;
    let (status, _) = call(
        &h.app,
        "POST",
        "/v1/invites/accept",
        Some(&member),
        Some(json!({"token": token.clone()})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let uri = format!("/v1/projects/{}", h.project);
    let (status, _) = call(&h.app, "GET", &uri, Some(&member), None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the invite must have granted real access"
    );

    let (status, _) = call(
        &h.app,
        "DELETE",
        &format!("/v1/projects/{}/members/{member_id}", h.project),
        Some(&h.creator),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call(&h.app, "GET", &uri, Some(&member), None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the revocation must have taken"
    );

    // The SAME token, still unexpired and with uses left, must not walk them back in.
    let (status, body) = call(
        &h.app,
        "POST",
        "/v1/invites/accept",
        Some(&member),
        Some(json!({"token": token})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a revoked member must not be able to re-admit themselves with their old invite: {body}"
    );
    let (status, _) = call(&h.app, "GET", &uri, Some(&member), None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "access must still be revoked after the refused re-attempt"
    );
}

/// Only an admin lists or creates invites — including *listing*, because an invite's existence and
/// tier are facts about who is about to gain access.
#[tokio::test]
async fn invites_are_invisible_below_admin() {
    let h = harness().await;
    for token in [&h.guest, &h.prompter] {
        let (status, _) = call(
            &h.app,
            "GET",
            &format!("/v1/projects/{}/invites", h.project),
            Some(token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
}

// --------------------------------------------------------------------------- the project list

/// The list is the union of created and joined projects, and it agrees with `load_member` about
/// who can see what — a project missing from the list but reachable by id is the drift two
/// separate queries produce.
#[tokio::test]
async fn the_project_list_is_what_you_created_plus_what_you_joined() {
    let h = harness().await;

    let (status, mine) = call(&h.app, "GET", "/v1/projects", Some(&h.creator), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(mine.as_array().unwrap().len(), 1);
    assert_eq!(mine[0]["tier"], "admin");

    let (_, joined) = call(&h.app, "GET", "/v1/projects", Some(&h.guest), None).await;
    assert_eq!(
        joined.as_array().unwrap().len(),
        1,
        "a joined project is not listed"
    );
    assert_eq!(joined[0]["id"], h.project);
    assert_eq!(joined[0]["tier"], "guest");

    let (_, none) = call(&h.app, "GET", "/v1/projects", Some(&h.outsider), None).await;
    assert!(
        none.as_array().unwrap().is_empty(),
        "a non-member saw a project"
    );
}

/// A guest's project does not count against their own quota: charging them for a project somebody
/// else provisioned would let anyone exhaust anyone's quota by inviting them.
#[tokio::test]
async fn a_joined_project_does_not_consume_your_quota() {
    let h = harness().await;
    for i in 0..3 {
        let (status, _) = call(
            &h.app,
            "POST",
            "/v1/projects",
            Some(&h.guest),
            Some(json!({"name": format!("guest-own-{i}")})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "guest could not create their own project"
        );
    }
    let (_, list) = call(&h.app, "GET", "/v1/projects", Some(&h.guest), None).await;
    assert_eq!(
        list.as_array().unwrap().len(),
        4,
        "three created plus one joined"
    );
}

/// Membership reading is a guest capability, and the creator is reported even though they are not a
/// row in `project_members`.
#[tokio::test]
async fn the_member_list_names_the_creator_who_is_not_a_row() {
    let h = harness().await;
    let (status, body) = call(
        &h.app,
        "GET",
        &format!("/v1/projects/{}/members", h.project),
        Some(&h.guest),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["creator"], h.creator_id);
    let members = body["members"].as_array().unwrap();
    assert_eq!(members.len(), 2, "prompter and guest, and not the creator");
    assert!(
        members.iter().all(|m| m["user_id"] != json!(h.creator_id)),
        "the creator appeared as a member row: {body}"
    );
}

/// A prompter (not a guest) sees every member's real, unmasked email — masking is a guest-only
/// concern, the same as it is for the members list's other tier-gated behaviour.
#[tokio::test]
async fn a_prompter_sees_real_emails_for_every_member_and_the_creator() {
    let h = harness().await;
    let (status, body) = call(
        &h.app,
        "GET",
        &format!("/v1/projects/{}/members", h.project),
        Some(&h.prompter),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["creator_email"], "creator@example.com", "{body}");
    let members = body["members"].as_array().unwrap();
    let by_role = |role: &str| {
        members
            .iter()
            .find(|m| m["role"] == role)
            .unwrap_or_else(|| panic!("no {role} row in {body:?}"))
    };
    assert_eq!(by_role("prompter")["email"], "prompter@example.com");
    assert_eq!(by_role("guest")["email"], "guest@example.com");
}

/// The masking spec itself, server-side: a guest sees every OTHER member's email masked
/// (first two + fixed three-dot mask + last two, full domain), but their own email plainly — they
/// already know it. `user_id`/`creator` (opaque principals, nothing to hide) are never masked at
/// any tier, confirmed by the existing `the_member_list_names_the_creator_who_is_not_a_row` above.
#[tokio::test]
async fn a_guest_sees_every_other_members_email_masked_but_their_own_plainly() {
    let h = harness().await;
    let (status, body) = call(
        &h.app,
        "GET",
        &format!("/v1/projects/{}/members", h.project),
        Some(&h.guest),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // "creator" -> first two "cr", last two "or".
    assert_eq!(body["creator_email"], "cr•••or@example.com", "{body}");
    let members = body["members"].as_array().unwrap();
    let by_role = |role: &str| {
        members
            .iter()
            .find(|m| m["role"] == role)
            .unwrap_or_else(|| panic!("no {role} row in {body:?}"))
    };
    // "prompter" -> "pr"..."er"; someone else's row, masked.
    assert_eq!(by_role("prompter")["email"], "pr•••er@example.com");
    // The guest's OWN row: plain, not masked.
    assert_eq!(by_role("guest")["email"], "guest@example.com");
    // And user_id/creator never mask, at this tier or any other.
    assert_eq!(body["creator"], h.creator_id);
    assert_eq!(by_role("prompter")["user_id"], h.prompter_id);
}

// --------------------------------------------------------------------------- migration safety

/// **The test that stands between this change and locking the live deployment's owner out.**
///
/// `https://wheel.avo.so` holds projects created before `project_members` existed, so they have no
/// member rows and never will unless something writes them. Migration 0006 deliberately does not:
/// it creates two empty tables and touches no existing data, because the creator's admin is
/// *derived* from `projects.owner_id` rather than stored (`docs/proposals/shared-projects.md` §4.2).
///
/// So this inserts a project the way the live database already holds one — a bare row, no
/// membership, no invites — and proves the owner still has everything and a stranger still has
/// nothing. If the derivation were ever replaced by a lookup, or a backfill were introduced and got
/// it wrong, this is what would go red.
#[tokio::test]
async fn a_project_that_predates_membership_still_belongs_to_its_owner() {
    let h = harness().await;

    // Straight into the table, bypassing `POST /v1/projects` entirely: no member row is written,
    // which is exactly the state of every project that existed before this migration.
    let legacy = Uuid::new_v4();
    let caps = serde_json::to_value(wheel_api::models::Capabilities::default()).unwrap();
    wheel_api::db_execute!(
        &h.db,
        "INSERT INTO projects (id, owner_id, name, capabilities, status) \
         VALUES ($1, $2, $3, $4, 'stopped')",
        legacy,
        h.creator_id.as_str(),
        "a board from before sharing existed",
        &caps
    )
    .expect("seed a pre-membership project");

    // There is genuinely no membership row — so this is not passing for the wrong reason.
    let members: i64 = wheel_api::db_scalar!(
        &h.db,
        "SELECT count(*) FROM project_members WHERE project_id = $1",
        legacy
    )
    .expect("count members");
    assert_eq!(members, 0, "the fixture accidentally created a member row");

    // The owner is an admin of it, by derivation.
    let (status, body) = call(
        &h.app,
        "GET",
        &format!("/v1/projects/{legacy}"),
        Some(&h.creator),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the owner lost their own project: {body}"
    );
    assert_eq!(
        body["tier"], "admin",
        "the owner is not an admin of their own board"
    );

    // It is listed, so it does not merely exist — it is reachable the way a person finds it.
    let (_, list) = call(&h.app, "GET", "/v1/projects", Some(&h.creator), None).await;
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == json!(legacy.to_string())),
        "a pre-membership project vanished from its owner's project list: {list}"
    );

    // And admin-only actions work on it, not just the read.
    let (status, _) = call(
        &h.app,
        "PATCH",
        &format!("/v1/projects/{legacy}"),
        Some(&h.creator),
        Some(json!({"name": "renamed after the migration"})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the owner could not administer their own project"
    );

    // Everyone else still gets nothing, and gets told nothing.
    for token in [&h.prompter, &h.guest, &h.outsider] {
        let (status, _) = call(
            &h.app,
            "GET",
            &format!("/v1/projects/{legacy}"),
            Some(token),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "a pre-membership project leaked to a non-member"
        );
    }
}

/// The other half of §0: an admin grants a tier by account id, and that account then *finds* the
/// project. Granting access that the grantee cannot discover is not sharing.
#[tokio::test]
async fn a_granted_account_sees_the_project_in_its_own_list() {
    let h = harness().await;

    // Before: the outsider has no projects at all.
    let (_, before) = call(&h.app, "GET", "/v1/projects", Some(&h.outsider), None).await;
    assert!(before.as_array().unwrap().is_empty());

    let (status, body) = call(
        &h.app,
        "POST",
        &format!("/v1/projects/{}/members", h.project),
        Some(&h.creator),
        Some(json!({"user_id": h.outsider_id, "role": "guest"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (_, after) = call(&h.app, "GET", "/v1/projects", Some(&h.outsider), None).await;
    let listed = after.as_array().unwrap();
    assert_eq!(
        listed.len(),
        1,
        "the granted project is not in the grantee's list"
    );
    assert_eq!(listed[0]["id"], h.project);
    assert_eq!(listed[0]["tier"], "guest");

    // And it is real access: the board reads, and a send does not.
    let (status, _) = call(
        &h.app,
        "GET",
        &format!("/v1/projects/{}/engine/v1/board", h.project),
        Some(&h.outsider),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a granted guest could not read the board"
    );

    let (status, _) = call(
        &h.app,
        "POST",
        &format!("/v1/projects/{}/engine/v1/agents/{AGENT}/send", h.project),
        Some(&h.outsider),
        Some(json!({"body": "hello"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a guest sent a message");
}

/// A role string this build cannot parse is **not access**.
///
/// The CHECK constraint on `project_members.role` makes this unreachable through the API today,
/// which is exactly why it needs a test that reaches it another way: the case it defends against is
/// a *rolling deploy*. Add a fourth tier in a later migration and, for the minutes during which both
/// versions are live, an old replica reads a row naming a tier it has never heard of. Rounding that
/// up is how a future `viewer` silently becomes an admin; rounding it down is the only direction
/// that cannot grant anything.
///
/// So the test recreates `project_members` without the CHECK — which is precisely what a future
/// schema version looks like to this binary — and writes the unknown tier directly.
#[tokio::test]
async fn a_role_this_build_cannot_parse_is_refused_rather_than_rounded() {
    let h = harness().await;

    // A future schema: same columns, no CHECK. Nothing else about the row changes.
    for stmt in [
        "DROP INDEX IF EXISTS project_members_user_idx",
        "ALTER TABLE project_members RENAME TO project_members_old",
        "CREATE TABLE project_members (
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            user_id    TEXT NOT NULL,
            role       TEXT NOT NULL,
            invited_by TEXT,
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
            updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
            revoked_at TEXT,
            PRIMARY KEY (project_id, user_id))",
        "INSERT INTO project_members SELECT * FROM project_members_old",
        "DROP TABLE project_members_old",
    ] {
        wheel_api::db_execute!(&h.db, stmt).expect("restage the table without its CHECK");
    }

    // The guest is promoted to a tier that does not exist in this build.
    let changed = wheel_api::db_execute!(
        &h.db,
        "UPDATE project_members SET role = 'superuser' WHERE project_id = $1 AND user_id = $2",
        Uuid::parse_str(&h.project).unwrap(),
        h.guest_id.as_str()
    )
    .expect("write the unknown tier");
    assert_eq!(
        changed, 1,
        "the fixture did not actually write an unknown role"
    );

    // It buys nothing — not even the read a guest had a moment ago.
    let (status, _) = call(
        &h.app,
        "GET",
        &format!("/v1/projects/{}", h.project),
        Some(&h.guest),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an unrecognised tier granted access instead of failing closed"
    );

    // And it is refused as a non-member — 404, not 403 — so it cannot be probed for either.
    let (status, _) = call(
        &h.app,
        "GET",
        &format!("/v1/projects/{}/engine/v1/board", h.project),
        Some(&h.guest),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The creator is untouched: an unreadable row for one member must not break the project.
    let (status, body) = call(
        &h.app,
        "GET",
        &format!("/v1/projects/{}", h.project),
        Some(&h.creator),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["tier"], "admin");
}

/// The tier is checked **before** the request body is parsed.
///
/// Found by probing a running server rather than by reading: a guest POSTing a malformed body to an
/// admin route got a 422 about their JSON instead of a 403 about their tier. Not a bypass — a valid
/// body always reached the tier check and was refused — but the wrong order twice over. It told a
/// caller about a route they may not use, and it deserialised attacker-controlled input before
/// deciding whether they were allowed to send any.
///
/// The fix is `AdminScope`, which moves the check into extraction, ahead of the body. This pins it:
/// the answer must be 403 whatever the body looks like, including no body at all.
#[tokio::test]
async fn the_tier_is_checked_before_the_body_is_parsed() {
    let h = harness().await;
    let bodies = [
        None,                              // no body at all
        Some(json!({})),                   // valid JSON, wrong shape
        Some(json!({"role": 7})),          // right key, wrong type
        Some(json!("not even an object")), // valid JSON, not an object
    ];

    for (label, body) in ["absent", "empty", "wrong type", "not an object"]
        .into_iter()
        .zip(bodies)
    {
        for (tier, token) in [("guest", &h.guest), ("prompter", &h.prompter)] {
            for uri in [
                format!("/v1/projects/{}/members", h.project),
                format!("/v1/projects/{}/invites", h.project),
                format!("/v1/projects/{}/board/apply", h.project),
            ] {
                let (status, _) = call(&h.app, "POST", &uri, Some(token), body.clone()).await;
                assert_eq!(
                    status,
                    StatusCode::FORBIDDEN,
                    "a {tier} sending a {label} body to {uri} learned about the body instead of \
                     being refused for their tier"
                );
            }
        }
    }

    // And an admin sending the same malformed bodies still gets a body error, not a tier error:
    // the check moved, it did not swallow the 400/422 that a real admin needs to see.
    let (status, _) = call(
        &h.app,
        "POST",
        &format!("/v1/projects/{}/members", h.project),
        Some(&h.creator),
        Some(json!({})),
    )
    .await;
    assert_ne!(
        status,
        StatusCode::FORBIDDEN,
        "an admin was refused by tier"
    );
    assert!(
        status.is_client_error(),
        "a malformed body should still be a client error for an admin, got {status}"
    );
}

/// A dead invite link costs the visitor the LINK, not their login. It used to answer 401, which
/// clients read as "your session is gone" — the web app then cleared the cookie of a signed-in user
/// who had merely opened a stale link. Every way an invite can fail answers the same 404 with the
/// same body, so nothing about which links exist leaks, and the caller's session is untouched.
#[tokio::test]
async fn a_dead_invite_link_is_a_404_and_leaves_the_visitors_session_alone() {
    let h = harness().await;
    let (_, created) = call(
        &h.app,
        "POST",
        &format!("/v1/projects/{}/invites", h.project),
        Some(&h.creator),
        Some(json!({"role": "guest"})),
    )
    .await;
    let token = created["token"].as_str().unwrap().to_string();
    let accept = |who: &String, token: String| {
        let app = h.app.clone();
        let who = who.clone();
        async move {
            call(
                &app,
                "POST",
                "/v1/invites/accept",
                Some(&who),
                Some(json!({"token": token})),
            )
            .await
        }
    };
    let (first, _) = accept(&h.outsider, token.clone()).await;
    assert_eq!(first, StatusCode::OK);

    // Spent, unknown and malformed all answer alike, for a visitor whose session is perfectly good.
    let (spent, spent_body) = accept(&h.prompter, token).await;
    let (unknown, unknown_body) = accept(&h.prompter, "wi_nosuchtokenatallreallynone".into()).await;
    assert_eq!(spent, StatusCode::NOT_FOUND);
    assert_eq!(unknown, StatusCode::NOT_FOUND);
    assert_eq!(
        spent_body, unknown_body,
        "the answers differ, so links can be probed"
    );
    assert_eq!(
        spent_body["error"]["code"], "invite_unusable",
        "{spent_body}"
    );

    // The point: the visitor is still signed in.
    let (status, _) = call(&h.app, "GET", "/v1/projects", Some(&h.prompter), None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a stale link ended the visitor's session"
    );
}

// --------------------------------------------------------------------------- the events socket

/// The handshake headers the engine received for `GET /v1/events`, waiting for them: the bridge
/// connects upstream after the caller's upgrade, so the recorder can lag the client's own answer.
async fn events_handshake(engine: &EngineLog) -> HeaderMap {
    for _ in 0..100 {
        let seen = engine.take();
        if let Some((_, headers)) = seen.into_iter().find(|(t, _)| t.starts_with("/v1/events")) {
            return headers;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the engine never received an events handshake");
}

/// Open the events socket against the real router. Whether the mock engine then completes the
/// upgrade does not matter here — it answers plain JSON — only what it was TOLD does.
async fn open_events(
    addr: std::net::SocketAddr,
    project: &str,
    query: &str,
    extra: &[(&str, &str)],
) {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let url = format!("ws://{addr}/v1/projects/{project}/engine/v1/events{query}");
    let mut req = url.into_client_request().unwrap();
    for (k, v) in extra {
        req.headers_mut().insert(
            axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            axum::http::HeaderValue::from_str(v).unwrap(),
        );
    }
    let _ = tokio_tungstenite::connect_async(req).await;
}

/// The engine decides what a socket may see (the transcript, message bodies) from the tier this API
/// forwards on the WebSocket handshake. Nothing pinned that the tier reaching it is the caller's REAL
/// one — the redeemed ticket's, or the session's — rather than one the caller wrote themselves on
/// the upgrade request, which a browser cannot do but a script can.
#[tokio::test]
async fn the_events_socket_tells_the_engine_the_callers_real_tier() {
    let h = harness().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = h.app.clone();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let forged = [
        ("x-wheel-actor-id", "creator@example.com"),
        ("x-wheel-actor-tier", "admin"),
    ];
    for (tier, token, id) in [
        ("guest", &h.guest, &h.guest_id),
        ("prompter", &h.prompter, &h.prompter_id),
        ("admin", &h.creator, &h.creator_id),
    ] {
        // The ticket door: a browser's, with the tier forged on the handshake as well.
        let (status, minted) = call(
            &h.app,
            "POST",
            &format!("/v1/projects/{}/ws-ticket", h.project),
            Some(token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{minted}");
        let ticket = minted["ticket"].as_str().unwrap().to_string();
        open_events(addr, &h.project, &format!("?ticket={ticket}"), &forged).await;
        let headers = events_handshake(&h.engine).await;
        assert_eq!(
            headers.get("x-wheel-actor-tier").unwrap(),
            tier,
            "ticket door"
        );
        assert_eq!(
            headers.get("x-wheel-actor-id").unwrap(),
            id.as_str(),
            "ticket door"
        );
        assert_eq!(headers.get_all("x-wheel-actor-tier").iter().count(), 1);

        // The header door: a script's, again with a forged tier riding along.
        let mut with_auth = vec![
            ("x-auth-token", token.as_str()),
            ("x-project-id", h.project.as_str()),
        ];
        with_auth.extend_from_slice(&forged);
        open_events(addr, &h.project, "", &with_auth).await;
        let headers = events_handshake(&h.engine).await;
        assert_eq!(
            headers.get("x-wheel-actor-tier").unwrap(),
            tier,
            "header door"
        );
        assert_eq!(
            headers.get("x-wheel-actor-id").unwrap(),
            id.as_str(),
            "header door"
        );
        assert_eq!(headers.get_all("x-wheel-actor-tier").iter().count(), 1);
    }
}

// --------------------------------------------------------------------------- credential kind

/// A login saved into a vault must come from an interactive Session (uid split plan,
/// `save_to_vault`; adversary E1 class): an agent holding the user's API token must not be able to
/// write its own account into a shared vault. The API never authorises on a body, so the engine
/// makes that refusal, from `x-wheel-actor-credential`. This pins the API's half: on both login
/// routes an API token arrives marked as one, whatever the client claims, and a session as a
/// session.
#[tokio::test]
async fn the_login_routes_tell_the_engine_whether_a_session_or_an_api_token_called() {
    let h = harness().await;
    let (status, minted) = call(
        &h.app,
        "POST",
        "/v1/auth/tokens",
        Some(&h.creator),
        Some(json!({"name": "automation"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "mint: {minted}");
    let api_token = minted["token"].as_str().unwrap().to_string();
    let forged = [("x-wheel-actor-credential", "session")];

    for route in ["auth/begin", "auth/complete"] {
        let uri = format!(
            "/v1/projects/{}/engine/v1/agents/{AGENT}/{route}",
            h.project
        );
        let body = json!({"save_to_vault": "anthropic-team", "api_key": "sk-ant-api03-x"});
        for (token, want) in [(&api_token, "api_token"), (&h.creator, "session")] {
            let (status, _) = call_with(
                &h.app,
                "POST",
                &uri,
                Some(token),
                Some(body.clone()),
                &forged,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{route} as {want}");
            let (_, headers) = h.engine.only();
            let sent: Vec<_> = headers.get_all("x-wheel-actor-credential").iter().collect();
            assert_eq!(sent, [want], "{route}: the engine was told {sent:?}");
        }
    }
}
