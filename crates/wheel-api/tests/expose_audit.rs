// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Task 31: the API's audit of every change to a vault wire's `expose`, pulled from the engine's
//! log (`GET /v1/wires/expose-events?since=`) against a mock of the agreed `{events, last_id}` shape.

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tower::ServiceExt;
use wheel_api::config::{AuthMode, Config, CreateLimits, Env, SignupPolicy};
use wheel_api::crypto::Secret;
use wheel_api::db::Db;
use wheel_api::orchestrator::{NoopOrchestrator, Orchestrator};
use wheel_api::state::{AppState, Inner};

const FROM: &str = "11111111-1111-4111-8111-111111111111";
const TO: &str = "22222222-2222-4222-8222-222222222222";

#[derive(Default)]
struct Log {
    events: Vec<Value>,
    last_id: i64,
    /// What each pull asked for, and the actor headers it carried.
    pulls: Vec<(i64, Option<String>, Option<String>)>,
    down: bool,
}

#[derive(Clone, Default)]
struct Engine(Arc<Mutex<Log>>);

impl Engine {
    fn add(&self, expose: bool, reason: &str, actor: &str, tier: Option<&str>, at: &str) {
        let mut log = self.0.lock().unwrap();
        log.last_id += 1;
        let id = log.last_id;
        log.events.push(json!({
            "id": id, "from": FROM, "to": TO, "expose": expose, "reason": reason,
            "actor": actor, "tier": tier, "at": at,
        }));
    }

    /// The engine's database restored from a backup taken after `keep` events.
    fn restore(&self, keep: usize) {
        let mut log = self.0.lock().unwrap();
        log.events.truncate(keep);
        log.last_id = keep as i64;
    }

    fn pulls(&self) -> Vec<(i64, Option<String>, Option<String>)> {
        self.0.lock().unwrap().pulls.clone()
    }
}

async fn mock_engine(engine: Engine) -> String {
    async fn events(
        State(engine): State<Engine>,
        Query(q): Query<HashMap<String, String>>,
        headers: HeaderMap,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        let since: i64 = q.get("since").and_then(|s| s.parse().ok()).unwrap_or(-1);
        let mut log = engine.0.lock().unwrap();
        let header = |n: &str| {
            headers
                .get(n)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        log.pulls.push((
            since,
            header("x-wheel-actor-id"),
            header("x-wheel-actor-tier"),
        ));
        if log.down {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        let events: Vec<Value> = log
            .events
            .iter()
            .filter(|e| e["id"].as_i64().unwrap() > since)
            .cloned()
            .collect();
        axum::Json(json!({"events": events, "last_id": log.last_id})).into_response()
    }
    let app = Router::new()
        .route("/v1/wires/expose-events", get(events))
        .route(
            "/v1/wires",
            post(
                |State(engine): State<Engine>, headers: HeaderMap| async move {
                    let actor = headers
                        .get("x-wheel-actor-id")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    engine.add(
                        true,
                        "changed",
                        &actor,
                        Some("admin"),
                        "2026-12-29T23:00:00Z",
                    );
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .with_state(engine);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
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
        master_key: [5u8; 32],
        host_url: "http://host.invalid".into(),
        host_secret: Secret::new("host-secret"),
        engine_port: 7000,
        public_base_url: "https://api.wheel.test".into(),
        max_projects_per_user: 20,
        project_creates: CreateLimits::DEFAULT,
        ingress_rate_per_min: 10_000,
        ingress_body_limit_bytes: 5 * 1024 * 1024,
        proxy_timeout_secs: 30,
        host_connect_timeout_secs: 3,
        ws_max_bridges_per_project: 16,
        ws_max_lifetime_secs: 3600,
        operator_user_id: None,
        flags_env: Default::default(),
    }
}

async fn app(engine: Engine) -> (Router, AppState) {
    let path = std::env::temp_dir().join(format!("wheel-expose-{}.db", uuid::Uuid::new_v4()));
    let url = format!("sqlite://{}", path.display());
    let http = reqwest::Client::new();
    let state = AppState::new(Inner {
        jwks: wheel_api::auth::jwks::JwksCache::new("https://clerk.test/jwks".into(), http.clone()),
        cfg: cfg(&url),
        db: Db::connect(&url).await.expect("connect and migrate"),
        http,
        orch: Arc::new(NoopOrchestrator) as Arc<dyn Orchestrator>,
        ingress_limiter: wheel_api::http::ratelimit::RateLimiter::new(10_000),
        auth_limiter: wheel_api::http::authlimit::AuthLimiter::new(10_000, 10_000),
        engine_base_override: Some(mock_engine(engine).await),
        membership: wheel_api::membership::MembershipEvents::new(),
        external_jwks: None,
        bridges: wheel_api::http::bridges::BridgeCounter::new(),
    });
    (wheel_api::build_router(state.clone(), &[]), state)
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    project: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        req = req.header("x-auth-token", t);
    }
    if let Some(p) = project {
        req = req.header("x-project-id", p);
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
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn signup(app: &Router, who: &str) -> (String, String) {
    let (status, body) = call(
        app,
        "POST",
        "/v1/auth/signup",
        None,
        None,
        Some(json!({"email": format!("{who}@example.test"), "password": "Correct-Horse-9!"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = body["token"].as_str().unwrap().to_string();
    let (_, me) = call(app, "GET", "/v1/auth/me", Some(&token), None, None).await;
    (token, me["id"].as_str().unwrap().to_string())
}

async fn project(app: &Router, token: &str) -> String {
    let (status, body) = call(
        app,
        "POST",
        "/v1/projects",
        Some(token),
        None,
        Some(json!({"name": "audited"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

async fn audit(app: &Router, token: &str, id: &str) -> (StatusCode, Value) {
    call(
        app,
        "GET",
        &format!("/v1/projects/{id}/audit/expose"),
        Some(token),
        Some(id),
        None,
    )
    .await
}

async fn recorded(state: &AppState) -> i64 {
    wheel_api::db_scalar!(&state.db, "SELECT count(*) FROM wire_expose_audit").unwrap()
}

async fn until(what: &str, mut ok: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ok().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The upgrade's migrated events are written when nobody is connected; reading the audit pulls them,
/// with the actor and tier the engine recorded, newest first, and a second read records nothing new.
#[tokio::test]
async fn the_audit_pulls_the_engines_log_and_records_each_event_once() {
    let engine = Engine::default();
    engine.add(
        true,
        "migrated",
        "system:migrate",
        None,
        "2026-12-29T20:00:00Z",
    );
    engine.add(
        false,
        "changed",
        "user-a",
        Some("admin"),
        "2026-12-29T21:00:00Z",
    );
    engine.add(true, "removed", "node:abc", None, "2026-12-29T22:00:00Z");
    let (app, state) = app(engine.clone()).await;
    let (token, _) = signup(&app, "owner").await;
    let id = project(&app, &token).await;

    let (status, body) = audit(&app, &token, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["fresh"], true);
    let events = body["events"].as_array().unwrap();
    assert_eq!(events.len(), 3, "{body}");
    let reasons: Vec<&str> = events
        .iter()
        .map(|e| e["reason"].as_str().unwrap())
        .collect();
    assert_eq!(
        reasons,
        ["removed", "changed", "migrated"],
        "an unknown reason is kept verbatim"
    );
    assert_eq!(events[1]["actor"], "user-a");
    assert_eq!(events[1]["tier"], "admin");
    assert_eq!(events[1]["expose"], false);
    assert_eq!(events[2]["actor"], "system:migrate");
    assert_eq!(events[2]["tier"], Value::Null);
    assert_eq!(events[2]["from"], FROM);
    assert_eq!(events[2]["to"], TO);

    let (_, again) = audit(&app, &token, &id).await;
    assert_eq!(again["events"].as_array().unwrap().len(), 3);
    assert_eq!(recorded(&state).await, 3);
    let pulls = engine.pulls();
    let last = pulls.last().unwrap();
    assert_eq!(
        last.0, 3,
        "a later pull asks only for what follows the cursor: {pulls:?}"
    );
    assert_eq!(last.1.as_deref(), Some("system:audit"));
}

#[tokio::test]
async fn a_proxied_wire_change_is_pulled_without_anyone_reading_the_audit() {
    let engine = Engine::default();
    let (app, state) = app(engine.clone()).await;
    let (token, user) = signup(&app, "owner").await;
    let id = project(&app, &token).await;
    until("the start-time pull", async || {
        engine.pulls().iter().any(|p| p.0 == 0)
    })
    .await;

    let (status, body) = call(
        &app,
        "POST",
        &format!("/v1/projects/{id}/engine/v1/wires"),
        Some(&token),
        Some(&id),
        Some(json!({"from": FROM, "to": TO, "type": "read", "expose": true})),
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    until("the background pull", async || recorded(&state).await == 1).await;

    let (_, body) = audit(&app, &token, &id).await;
    assert_eq!(
        body["events"][0]["actor"], user,
        "the engine's event names the API's actor"
    );
}

/// An engine restored from a backup reuses ids. The audit notices (its cursor is past the engine's
/// last id), re-reads from the start, keeps what it had and records the new events under reused ids.
#[tokio::test]
async fn a_restored_engine_is_re_read_without_losing_or_doubling_events() {
    let engine = Engine::default();
    engine.add(
        true,
        "migrated",
        "system:migrate",
        None,
        "2026-12-29T20:00:00Z",
    );
    engine.add(
        false,
        "changed",
        "user-a",
        Some("admin"),
        "2026-12-29T21:00:00Z",
    );
    engine.add(
        true,
        "changed",
        "user-a",
        Some("admin"),
        "2026-12-29T22:00:00Z",
    );
    let (app, state) = app(engine.clone()).await;
    let (token, _) = signup(&app, "owner").await;
    let id = project(&app, &token).await;
    audit(&app, &token, &id).await;
    assert_eq!(recorded(&state).await, 3);

    engine.restore(1);
    engine.add(
        false,
        "changed",
        "user-b",
        Some("admin"),
        "2026-12-30T08:00:00Z",
    );
    let (status, body) = audit(&app, &token, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(recorded(&state).await, 4, "{body}");
    assert_eq!(body["events"][0]["actor"], "user-b");
    assert_eq!(body["events"][0]["event_id"], 2);
    assert!(
        engine.pulls().iter().filter(|p| p.0 == 0).count() >= 2,
        "the restore re-read from the start: {:?}",
        engine.pulls()
    );

    engine.add(
        true,
        "changed",
        "user-b",
        Some("admin"),
        "2026-12-30T09:00:00Z",
    );
    audit(&app, &token, &id).await;
    assert_eq!(recorded(&state).await, 5);
    assert_eq!(
        engine.pulls().last().unwrap().0,
        2,
        "the cursor moved back with the engine"
    );
}

#[tokio::test]
async fn an_unreachable_engine_still_leaves_the_audit_readable() {
    let engine = Engine::default();
    engine.add(
        true,
        "migrated",
        "system:migrate",
        None,
        "2026-12-29T20:00:00Z",
    );
    let (app, _) = app(engine.clone()).await;
    let (token, _) = signup(&app, "owner").await;
    let id = project(&app, &token).await;
    audit(&app, &token, &id).await;

    engine.0.lock().unwrap().down = true;
    let (status, body) = audit(&app, &token, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["fresh"], false);
    assert_eq!(body["events"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn only_the_project_admin_reads_the_audit_and_no_client_reaches_the_engine_log() {
    let engine = Engine::default();
    let (app, _) = app(engine.clone()).await;
    let (owner, _) = signup(&app, "owner").await;
    let (stranger, _) = signup(&app, "stranger").await;
    let id = project(&app, &owner).await;

    assert_eq!(audit(&app, &stranger, &id).await.0, StatusCode::NOT_FOUND);
    let anonymous = call(
        &app,
        "GET",
        &format!("/v1/projects/{id}/audit/expose"),
        None,
        Some(&id),
        None,
    )
    .await;
    assert_eq!(anonymous.0, StatusCode::NOT_FOUND);
    let wrong_method = call(
        &app,
        "POST",
        &format!("/v1/projects/{id}/audit/expose"),
        Some(&owner),
        Some(&id),
        None,
    )
    .await;
    assert_eq!(wrong_method.0, StatusCode::NOT_FOUND);

    until("the start-time pull", async || !engine.pulls().is_empty()).await;
    let before = engine.pulls().len();
    let (status, _) = call(
        &app,
        "GET",
        &format!("/v1/projects/{id}/engine/v1/wires/expose-events?since=0"),
        Some(&owner),
        Some(&id),
        None,
    )
    .await;
    assert!(
        !status.is_success(),
        "the generic proxy reached the engine's log: {status}"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        engine.pulls().len(),
        before,
        "the request reached the engine"
    );
}
