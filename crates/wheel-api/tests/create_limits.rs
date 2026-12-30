// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Project-creation limits: every create uses a host uid block for good, so churn counts, the host
//! has a ceiling across accounts, and concurrent creates cannot overshoot either.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;
use wheel_api::config::{AuthMode, Config, CreateLimits, Env, SignupPolicy};
use wheel_api::crypto::Secret;
use wheel_api::db::Db;
use wheel_api::orchestrator::{NoopOrchestrator, Orchestrator};
use wheel_api::state::{AppState, Inner};

fn cfg(db_url: &str, limits: CreateLimits, max_live: i64, operator: Option<&str>) -> Config {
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
        engine_reads: wheel_api::config::EngineReads::DEFAULT,
        public_base_url: "https://api.wheel.test".into(),
        max_projects_per_user: max_live,
        project_creates: limits,
        ingress_rate_per_min: 10_000,
        ingress_body_limit_bytes: 5 * 1024 * 1024,
        proxy_timeout_secs: 30,
        host_connect_timeout_secs: 3,
        ws_max_bridges_per_project: 16,
        ws_max_lifetime_secs: 3600,
        operator_user_id: operator.map(str::to_string),
        flags_env: Default::default(),
    }
}

fn store() -> String {
    let path = std::env::temp_dir().join(format!("wheel-creates-{}.db", uuid::Uuid::new_v4()));
    format!("sqlite://{}", path.display())
}

async fn app(config: Config) -> Router {
    let http = reqwest::Client::new();
    let db = Db::connect(&config.database_url)
        .await
        .expect("connect and migrate");
    let state = AppState::new(Inner {
        jwks: wheel_api::auth::jwks::JwksCache::new("https://clerk.test/jwks".into(), http.clone()),
        cfg: config,
        db,
        http,
        orch: Arc::new(NoopOrchestrator) as Arc<dyn Orchestrator>,
        ingress_limiter: wheel_api::http::ratelimit::RateLimiter::new(10_000),
        auth_limiter: wheel_api::http::authlimit::AuthLimiter::new(10_000, 10_000),
        mcp_reads: tokio::sync::Semaphore::new(
            wheel_api::config::EngineReads::DEFAULT.mcp_max_in_flight,
        ),
        engine_base_override: None,
        membership: wheel_api::membership::MembershipEvents::new(),
        external_jwks: None,
        bridges: wheel_api::http::bridges::BridgeCounter::new(),
    });
    wheel_api::build_router(state, &[])
}

struct Reply {
    status: StatusCode,
    retry_after: Option<u64>,
    body: Value,
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    project: Option<&str>,
    body: Option<Value>,
) -> Reply {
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
    let retry_after = res
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok());
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    Reply {
        status,
        retry_after,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

async fn signup(app: &Router, who: &str) -> (String, String) {
    let r = call(
        app,
        "POST",
        "/v1/auth/signup",
        None,
        None,
        Some(json!({"email": format!("{who}@example.test"), "password": "Correct-Horse-9!"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let token = r.body["token"].as_str().unwrap().to_string();
    let me = call(app, "GET", "/v1/auth/me", Some(&token), None, None).await;
    (token, me.body["id"].as_str().unwrap().to_string())
}

async fn create(app: &Router, token: &str, name: &str) -> Reply {
    call(
        app,
        "POST",
        "/v1/projects",
        Some(token),
        None,
        Some(json!({"name": name})),
    )
    .await
}

async fn delete(app: &Router, token: &str, id: &str) {
    let r = call(
        app,
        "DELETE",
        &format!("/v1/projects/{id}"),
        Some(token),
        Some(id),
        None,
    )
    .await;
    assert!(r.status.is_success(), "delete: {} {}", r.status, r.body);
}

/// Limits with no separate new-account limit (it equals the hourly one), so a test about another
/// limit is not cut short by the account being new.
fn limits(per_account_hour: u32, per_account_day: u32, host_hour: u32) -> CreateLimits {
    CreateLimits {
        per_account_hour,
        per_account_day,
        host_hour,
        new_account_hour: per_account_hour,
    }
}

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// Dates an account's first creation, as if it had happened `ago_ms` ago.
async fn first_created(url: &str, owner: &str, ago_ms: i64) {
    let db = Db::connect(url).await.expect("connect");
    let at = chrono::Utc::now().timestamp_millis() - ago_ms;
    wheel_api::db_execute!(
        &db,
        "INSERT INTO account_first_creates (owner_id, first_ms) VALUES ($1, $2)",
        owner,
        at
    )
    .expect("seed the first creation");
}

/// A batch of freshly minted accounts must not be able to pin the host-wide limit, so an account
/// gets the lower new-account hourly limit for its first day.
#[tokio::test]
async fn a_new_account_is_refused_its_third_create_in_the_hour() {
    let url = store();
    let app = app(cfg(&url, CreateLimits::DEFAULT, 20, None)).await;
    let (token, id) = signup(&app, "fresh").await;
    for n in 0..2 {
        let r = create(&app, &token, &format!("new-{n}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    }
    let r = create(&app, &token, "new-2").await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);
    assert_eq!(r.body["error"]["code"], "project_create_rate_limited");
    let wait = r.retry_after.expect("a Retry-After header");
    assert!((3500..=3600).contains(&wait), "retry after {wait}s");

    let db = Db::connect(&url).await.expect("connect");
    let first: i64 = wheel_api::db_scalar!(
        &db,
        "SELECT first_ms FROM account_first_creates WHERE owner_id = $1",
        id.as_str()
    )
    .expect("the first creation is dated, so the account ages");
    let age = chrono::Utc::now().timestamp_millis() - first;
    assert!((0..60_000).contains(&age), "dated {age} ms ago");
}

#[tokio::test]
async fn an_account_first_created_a_day_ago_gets_the_normal_limit() {
    let url = store();
    let app = app(cfg(&url, CreateLimits::DEFAULT, 20, None)).await;
    let (token, id) = signup(&app, "settled").await;
    first_created(&url, &id, DAY_MS + 1_000).await;
    for n in 0..10 {
        let r = create(&app, &token, &format!("old-{n}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "create {n}: {}", r.body);
    }
    let r = create(&app, &token, "old-10").await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);
}

/// Two minutes short of a day the account is still new; the refusal says to come back when it
/// stops being new, which is sooner than the hourly window.
#[tokio::test]
async fn an_account_just_short_of_a_day_is_still_new_until_it_turns_one_day_old() {
    let url = store();
    let app = app(cfg(&url, CreateLimits::DEFAULT, 20, None)).await;
    let (token, id) = signup(&app, "almost").await;
    first_created(&url, &id, DAY_MS - 120_000).await;
    for n in 0..2 {
        let r = create(&app, &token, &format!("edge-{n}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    }
    let r = create(&app, &token, "edge-2").await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);
    let wait = r.retry_after.expect("a Retry-After header");
    assert!((1..=120).contains(&wait), "retry after {wait}s");
}

#[tokio::test]
async fn deleting_projects_does_not_give_creations_back() {
    let app = app(cfg(&store(), limits(3, 50, 100), 20, None)).await;
    let (token, _) = signup(&app, "churner").await;

    for n in 0..3 {
        let r = create(&app, &token, &format!("churn-{n}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
        delete(&app, &token, r.body["id"].as_str().unwrap()).await;
    }
    let listed = call(&app, "GET", "/v1/projects", Some(&token), None, None).await;
    assert_eq!(listed.body.as_array().unwrap().len(), 0, "{}", listed.body);

    let r = create(&app, &token, "churn-3").await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);
    assert_eq!(r.body["error"]["code"], "project_create_rate_limited");
    let wait = r.retry_after.expect("a Retry-After header");
    assert!((3500..=3600).contains(&wait), "retry after {wait}s");

    let (other, _) = signup(&app, "bystander").await;
    let r = create(&app, &other, "unaffected").await;
    assert_eq!(
        r.status,
        StatusCode::CREATED,
        "another account has its own limit: {}",
        r.body
    );
}

#[tokio::test]
async fn the_daily_limit_holds_when_the_hourly_one_has_room() {
    let app = app(cfg(&store(), limits(10, 2, 100), 20, None)).await;
    let (token, _) = signup(&app, "daily").await;
    for n in 0..2 {
        assert_eq!(
            create(&app, &token, &format!("d-{n}")).await.status,
            StatusCode::CREATED
        );
    }
    let r = create(&app, &token, "d-2").await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);
    assert_eq!(r.body["error"]["code"], "project_create_rate_limited");
    let wait = r.retry_after.unwrap();
    assert!(wait > 3600 && wait <= 86_400, "retry after {wait}s");
}

/// A creation from earlier in the day still counts against the daily limit: only creations older
/// than a day are pruned from the ledger.
#[tokio::test]
async fn a_creation_from_hours_ago_still_counts_against_the_day() {
    let url = store();
    let app = app(cfg(&url, limits(10, 2, 100), 20, None)).await;
    let (token, id) = signup(&app, "earlier").await;
    let db = Db::connect(&url).await.expect("connect");
    let two_hours_ago = chrono::Utc::now().timestamp_millis() - 2 * 60 * 60 * 1000;
    wheel_api::db_execute!(
        &db,
        "INSERT INTO project_creations (owner_id, created_ms) VALUES ($1, $2)",
        id.as_str(),
        two_hours_ago
    )
    .expect("seed an earlier creation");

    let r = create(&app, &token, "today-1").await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let r = create(&app, &token, "today-2").await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);
    let wait = r.retry_after.expect("a Retry-After header");
    assert!(
        (22 * 3600 - 60..=22 * 3600).contains(&wait),
        "frees when the two-hour-old creation turns a day old: {wait}s"
    );
}

/// Retry-After is when the creation that filled the window leaves it, not the window's length.
#[tokio::test]
async fn retry_after_is_when_the_oldest_counted_creation_leaves_the_hour() {
    let url = store();
    let app = app(cfg(&url, limits(2, 50, 100), 20, None)).await;
    let (token, id) = signup(&app, "forty").await;
    let db = Db::connect(&url).await.expect("connect");
    let forty_minutes_ago = chrono::Utc::now().timestamp_millis() - 40 * 60 * 1000;
    wheel_api::db_execute!(
        &db,
        "INSERT INTO project_creations (owner_id, created_ms) VALUES ($1, $2)",
        id.as_str(),
        forty_minutes_ago
    )
    .expect("seed an earlier creation");

    let r = create(&app, &token, "now").await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let r = create(&app, &token, "refused").await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);
    let wait = r.retry_after.expect("a Retry-After header");
    assert!(
        (1195..=1205).contains(&wait),
        "retry after {wait}s, want about 1200"
    );
}

#[tokio::test]
async fn the_live_project_cap_still_answers_409() {
    let app = app(cfg(&store(), CreateLimits::DEFAULT, 1, None)).await;
    let (token, _) = signup(&app, "capped").await;
    assert_eq!(
        create(&app, &token, "one").await.status,
        StatusCode::CREATED
    );
    let r = create(&app, &token, "two").await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert!(
        r.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("project limit reached"),
        "{}",
        r.body
    );
}

/// The host-wide limit is shared by every account, so hitting it is an operator alarm: it answers
/// a code distinct from the per-account one, and the operator's admin view counts the refusals.
#[tokio::test]
async fn the_host_limit_spans_accounts_and_is_shown_to_the_operator() {
    let url = store();
    let app_a = app(cfg(&url, limits(10, 50, 2), 20, None)).await;
    let (a, _) = signup(&app_a, "first").await;
    let (b, _) = signup(&app_a, "second").await;
    let (c, _) = signup(&app_a, "third").await;
    let (watcher, watcher_id) = signup(&app_a, "operator").await;

    assert_eq!(create(&app_a, &a, "a").await.status, StatusCode::CREATED);
    assert_eq!(create(&app_a, &b, "b").await.status, StatusCode::CREATED);
    let r = create(&app_a, &c, "c").await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);
    assert_eq!(r.body["error"]["code"], "host_create_rate_limited");
    assert!(
        r.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("host creation limit"),
        "{}",
        r.body
    );
    assert!(r.retry_after.is_some());

    let operator_app = app(cfg(&url, limits(10, 50, 2), 20, Some(&watcher_id))).await;
    let view = call(
        &operator_app,
        "GET",
        "/v1/admin/limits",
        Some(&watcher),
        None,
        None,
    )
    .await;
    assert_eq!(view.status, StatusCode::OK, "{}", view.body);
    assert_eq!(
        view.body["limits"],
        json!({"per_account_hour": 10, "per_account_day": 50, "host_hour": 2, "new_account_hour": 10})
    );
    assert_eq!(view.body["host_creates_last_hour"], 2);
    assert_eq!(
        view.body["host_limit_refusals"]["count"], 1,
        "{}",
        view.body
    );

    for token in [&a, &c] {
        let denied = call(
            &operator_app,
            "GET",
            "/v1/admin/limits",
            Some(token),
            None,
            None,
        )
        .await;
        assert_eq!(denied.status, StatusCode::NOT_FOUND);
    }
    let anonymous = call(&operator_app, "GET", "/v1/admin/limits", None, None, None).await;
    assert_eq!(anonymous.status, StatusCode::NOT_FOUND);
    let wrong_method = call(
        &operator_app,
        "POST",
        "/v1/admin/limits",
        Some(&watcher),
        None,
        None,
    )
    .await;
    assert_eq!(wrong_method.status, StatusCode::NOT_FOUND);
}

/// Many creates at once from one account: exactly the limit succeed, the rest are refused by the
/// limit (never a 500 from two transactions colliding, never an overshoot).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_creates_cannot_overshoot_a_limit() {
    let app = app(cfg(&store(), limits(3, 50, 100), 20, None)).await;
    let (token, _) = signup(&app, "racer").await;
    let tasks: Vec<_> = (0..16)
        .map(|n| {
            let app = app.clone();
            let token = token.clone();
            tokio::spawn(async move { create(&app, &token, &format!("race-{n}")).await.status })
        })
        .collect();
    let mut replies = Vec::new();
    for task in tasks {
        replies.push(task.await.unwrap());
    }
    let created = replies
        .iter()
        .filter(|s| **s == StatusCode::CREATED)
        .count();
    let limited = replies
        .iter()
        .filter(|s| **s == StatusCode::TOO_MANY_REQUESTS)
        .count();
    assert_eq!((created, limited), (3, 13), "{replies:?}");
}
