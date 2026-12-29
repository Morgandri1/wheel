// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Feature flags in the API (docs/plans/releases-and-flags.md §2.3–§2.5).
//!
//! Production's registry is empty, so these run against a fixture registry through the same
//! erased [`wheel_api::flags::Registry`] production uses, behind the real router, with a real
//! `HostClient` talking to a recording host.

// Exercises the SQLite backend, so it exists only in a build that has one.
#![cfg(feature = "sqlite")]

use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tower::ServiceExt;
use wheel_api::config::{AuthMode, Config, Env, SignupPolicy};
use wheel_api::crypto::Secret;
use wheel_api::db::Db;
use wheel_api::flags::{registry, Flags};
use wheel_api::orchestrator::host::HostClient;
use wheel_api::orchestrator::Orchestrator;
use wheel_api::state::{AppState, Inner};
use wheel_core::flags::testing::{for_each_state_in, with_flags_in};
use wheel_core::flags::{parse_env, Apply, FlagDef, FlagKey, Scope, Stage, Version};

// ------------------------------------------------------------------------------------- fixture

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Fx {
    Kill,
    ApiRestart,
    WebNew,
    Trial,
    Shipped,
    Dark,
    Pinned,
    HostLocked,
}

impl FlagKey for Fx {
    const ALL: &'static [Self] = &[
        Fx::Kill,
        Fx::ApiRestart,
        Fx::WebNew,
        Fx::Trial,
        Fx::Shipped,
        Fx::Dark,
        Fx::Pinned,
        Fx::HostLocked,
    ];
    fn name(self) -> &'static str {
        match self {
            Fx::Kill => "kill_switch",
            Fx::ApiRestart => "api_restart",
            Fx::WebNew => "web_new",
            Fx::Trial => "trial",
            Fx::Shipped => "shipped",
            Fx::Dark => "dark",
            Fx::Pinned => "pinned",
            Fx::HostLocked => "host_locked",
        }
    }
}

const V: Version = Version::new(0, 1, 0);

const fn def(
    flag: Fx,
    owner: &'static str,
    stage: Stage,
    scope: Scope,
    apply: Apply,
) -> FlagDef<Fx> {
    FlagDef {
        flag,
        introduced_in: V,
        stage,
        default_on_in: match stage {
            Stage::On => Some(V),
            _ => None,
        },
        owner,
        scope,
        apply,
        gates_features: &[],
        summary: "fixture",
    }
}

static FIXTURE: &[FlagDef<Fx>] = &[
    def(Fx::Kill, "api", Stage::On, Scope::Host, Apply::Live),
    def(
        Fx::ApiRestart,
        "api",
        Stage::Beta,
        Scope::Host,
        Apply::Restart,
    ),
    def(Fx::WebNew, "web", Stage::Beta, Scope::Project, Apply::Live),
    def(
        Fx::Trial,
        "sdk-runtime",
        Stage::Beta,
        Scope::Project,
        Apply::Restart,
    ),
    def(
        Fx::Shipped,
        "sdk-runtime",
        Stage::On,
        Scope::Project,
        Apply::Restart,
    ),
    def(
        Fx::Dark,
        "sdk-runtime",
        Stage::Off,
        Scope::Project,
        Apply::Restart,
    ),
    def(Fx::Pinned, "api", Stage::Beta, Scope::Host, Apply::Restart),
    def(
        Fx::HostLocked,
        "sdk-runtime",
        Stage::Beta,
        Scope::Project,
        Apply::Restart,
    ),
];

fn flags(ttl: Duration) -> Flags {
    let env = parse_env(FIXTURE, &[], "-pinned").expect("fixture env parses");
    Flags::new(registry(FIXTURE, env), ttl)
}

#[test]
fn the_fixture_defaults_follow_each_stage() {
    let set = with_flags_in(FIXTURE, &[]);
    assert!(set.enabled(Fx::Kill) && set.enabled(Fx::Shipped));
    assert!(!set.enabled(Fx::Trial) && !set.enabled(Fx::Dark));
    let mut seen = Vec::new();
    for_each_state_in(FIXTURE, Fx::Trial, |s| seen.push(s.enabled(Fx::Trial)));
    assert_eq!(seen, [false, true]);
}

// ---------------------------------------------------------------------------------------- host

#[derive(Default)]
struct HostInner {
    log: Mutex<Vec<(String, String, Value)>>,
    fail_flags: AtomicBool,
    env_locked: Mutex<Vec<String>>,
}

#[derive(Clone, Default)]
struct Host(Arc<HostInner>);

impl Host {
    fn take(&self) -> Vec<(String, String, Value)> {
        std::mem::take(&mut *self.0.log.lock().unwrap())
    }
    fn last(&self, method: &str, path: &str) -> Option<Value> {
        self.0
            .log
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(m, p, _)| m == method && p == path)
            .map(|(_, _, b)| b.clone())
    }
}

async fn recording_host() -> (String, Host) {
    let host = Host::default();
    let app = Router::new()
        .fallback(|State(host): State<Host>, req: Request<Body>| async move {
            let method = req.method().to_string();
            let path = req
                .uri()
                .path_and_query()
                .map(|p| p.as_str().to_string())
                .unwrap_or_default();
            let bytes = axum::body::to_bytes(req.into_body(), 1 << 20)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let carries_flags = path.starts_with("/host/v1/flags") || body.get("flags").is_some();
            host.0
                .log
                .lock()
                .unwrap()
                .push((method.clone(), path.clone(), body));
            if carries_flags && host.0.fail_flags.load(Ordering::SeqCst) {
                return (StatusCode::SERVICE_UNAVAILABLE, axum::Json(json!({})))
                    .into_response_pair();
            }
            if method == "GET" && path == "/host/v1/flags" {
                let locked = host.0.env_locked.lock().unwrap().clone();
                return (
                    StatusCode::OK,
                    axum::Json(json!({"settings": {}, "env_locked": locked})),
                )
                    .into_response_pair();
            }
            if method == "GET" && path.starts_with("/host/v1/projects/") {
                return (StatusCode::OK, axum::Json(json!({"status": "running"})))
                    .into_response_pair();
            }
            (StatusCode::OK, axum::Json(json!({"ok": true}))).into_response_pair()
        })
        .with_state(host.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), host)
}

trait Pair {
    fn into_response_pair(self) -> axum::response::Response;
}
impl Pair for (StatusCode, axum::Json<Value>) {
    fn into_response_pair(self) -> axum::response::Response {
        axum::response::IntoResponse::into_response(self)
    }
}

/// Wait until the host has heard nothing for a while: a failed push's retries (and the background
/// retry every write spawns) have finished, so what the test does next is not raced by them.
async fn settle(host: &Host) {
    let mut seen = usize::MAX;
    loop {
        let now = host.0.log.lock().unwrap().len();
        if now == seen {
            return;
        }
        seen = now;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

// ------------------------------------------------------------------------------------- harness

fn cfg(db_url: &str, host_url: &str, operator: Option<&str>) -> Config {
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
        host_url: host_url.into(),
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
        operator_user_id: operator.map(str::to_string),
        flags_env: Default::default(),
    }
}

/// One API replica on the shared store.
async fn replica(
    url: &str,
    host: &str,
    operator: Option<&str>,
    ttl: Duration,
) -> (Router, AppState) {
    replica_with(cfg(url, host, operator), ttl).await
}

async fn replica_with(config: Config, ttl: Duration) -> (Router, AppState) {
    let url = config.database_url.clone();
    let host = config.host_url.clone();
    let url = url.as_str();
    let host = host.as_str();
    let http = reqwest::Client::new();
    let state = AppState::with_flags(
        Inner {
            jwks: wheel_api::auth::jwks::JwksCache::new(
                "https://clerk.test/jwks".into(),
                http.clone(),
            ),
            cfg: config,
            db: Db::connect(url).await.expect("connect and migrate"),
            http: http.clone(),
            orch: Arc::new(HostClient::new(
                http,
                host.into(),
                Secret::new("host-secret"),
            )) as Arc<dyn Orchestrator>,
            ingress_limiter: wheel_api::http::ratelimit::RateLimiter::new(10_000),
            auth_limiter: wheel_api::http::authlimit::AuthLimiter::new(10_000, 10_000),
            engine_base_override: None,
            membership: wheel_api::membership::MembershipEvents::new(),
            external_jwks: None,
            bridges: wheel_api::http::bridges::BridgeCounter::new(),
        },
        flags(ttl),
    );
    (wheel_api::build_router(state.clone(), &[]), state)
}

fn store() -> String {
    let path = std::env::temp_dir().join(format!("wheel-flags-{}.db", uuid::Uuid::new_v4()));
    format!("sqlite://{}", path.display())
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        req = req.header("x-auth-token", t);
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
        Some(json!({"email": format!("{who}@example.test"), "password": "Correct-Horse-9!"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = body["token"].as_str().unwrap().to_string();
    let (_, me) = call(app, "GET", "/v1/auth/me", Some(&token), None).await;
    (token, me["id"].as_str().unwrap().to_string())
}

struct World {
    url: String,
    host_url: String,
    host: Host,
    /// A replica whose `WHEEL_OPERATOR_USER_ID` names `operator`.
    app: Router,
    state: AppState,
    operator: String,
    operator_id: String,
    owner: String,
    admin_member: String,
    prompter: String,
    guest: String,
    outsider: String,
    project: String,
}

async fn world() -> World {
    let url = store();
    let (host_url, host) = recording_host().await;
    let (boot, _) = replica(&url, &host_url, None, Duration::from_secs(1)).await;
    let (operator, operator_id) = signup(&boot, "operator").await;
    let (owner, _) = signup(&boot, "owner").await;
    let (admin_member, admin_id) = signup(&boot, "admin").await;
    let (prompter, prompter_id) = signup(&boot, "prompter").await;
    let (guest, guest_id) = signup(&boot, "guest").await;
    let (outsider, _) = signup(&boot, "outsider").await;
    let (status, p) = call(
        &boot,
        "POST",
        "/v1/projects",
        Some(&owner),
        Some(json!({"name": "p"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{p}");
    let project = p["id"].as_str().unwrap().to_string();
    for (id, role) in [
        (&admin_id, "admin"),
        (&prompter_id, "prompter"),
        (&guest_id, "guest"),
    ] {
        let (status, body) = call(
            &boot,
            "POST",
            &format!("/v1/projects/{project}/members"),
            Some(&owner),
            Some(json!({"user_id": id, "role": role})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{role}: {body}");
    }
    let (app, state) = replica(&url, &host_url, Some(&operator_id), Duration::from_secs(1)).await;
    host.take();
    World {
        url,
        host_url,
        host,
        app,
        state,
        operator,
        operator_id,
        owner,
        admin_member,
        prompter,
        guest,
        outsider,
        project,
    }
}

fn find<'a>(list: &'a Value, name: &str) -> &'a Value {
    list["flags"]
        .as_array()
        .expect("a flag list")
        .iter()
        .find(|f| f["name"] == name)
        .unwrap_or_else(|| panic!("{name} missing from {list}"))
}

// ------------------------------------------------------------------------------- who may write

#[tokio::test]
async fn every_flag_write_route_is_404_to_anyone_who_may_not_write_it() {
    let w = world().await;
    let p = &w.project;
    let node_token = "whn_not-an-api-credential-at-all";
    let body = Some(json!({"enabled": true}));
    let junk = Some(json!({"enabled": "not a bool", "extra": 1}));

    let operator_routes = [
        ("GET", "/v1/admin/flags".to_string(), None),
        ("PUT", "/v1/admin/flags/trial".to_string(), body.clone()),
        ("PUT", "/v1/admin/flags/trial".to_string(), junk.clone()),
        ("POST", "/v1/admin/flags/apply".to_string(), None),
    ];
    let not_operator = [
        ("nobody", None),
        ("node token", Some(node_token)),
        ("outsider", Some(w.outsider.as_str())),
        ("guest", Some(w.guest.as_str())),
        ("prompter", Some(w.prompter.as_str())),
        ("admin member", Some(w.admin_member.as_str())),
        ("project owner", Some(w.owner.as_str())),
    ];
    for (method, uri, body) in &operator_routes {
        for (who, token) in &not_operator {
            let (status, got) = call(&w.app, method, uri, *token, body.clone()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{who} {method} {uri}: {got}");
        }
    }

    let project_routes = [
        ("GET", format!("/v1/projects/{p}/flags"), None),
        ("PUT", format!("/v1/projects/{p}/flags/trial"), body.clone()),
        ("PUT", format!("/v1/projects/{p}/flags/trial"), junk.clone()),
        ("POST", format!("/v1/projects/{p}/flags/apply"), None),
    ];
    let below_admin = [
        ("nobody", None),
        ("node token", Some(node_token)),
        ("outsider", Some(w.outsider.as_str())),
        ("guest", Some(w.guest.as_str())),
        ("prompter", Some(w.prompter.as_str())),
        ("operator", Some(w.operator.as_str())),
    ];
    for (method, uri, body) in &project_routes {
        for (who, token) in &below_admin {
            let (status, got) = call(&w.app, method, uri, *token, body.clone()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{who} {method} {uri}: {got}");
        }
    }
    let unknown = uuid::Uuid::new_v4();
    let (status, _) = call(
        &w.app,
        "PUT",
        &format!("/v1/projects/{unknown}/flags/trial"),
        Some(&w.owner),
        body.clone(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a project that does not exist"
    );

    assert!(
        w.host
            .take()
            .iter()
            .all(|(_, path, b)| !path.contains("flags") && b.get("flags").is_none()),
        "a refused write reached the host"
    );
}

#[tokio::test]
async fn the_operator_id_matches_only_as_the_exact_string() {
    let w = world().await;
    for near in [
        format!(" {}", w.operator_id),
        format!("{} ", w.operator_id),
        w.operator_id.to_uppercase(),
        format!("{{{}}}", w.operator_id),
        w.operator_id.replace('-', ""),
    ] {
        let (app, _) = replica(&w.url, &w.host_url, Some(&near), Duration::from_secs(1)).await;
        let (status, _) = call(&app, "GET", "/v1/admin/flags", Some(&w.operator), None).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{near:?} matched {}",
            w.operator_id
        );
    }
    let (app, _) = replica(&w.url, &w.host_url, None, Duration::from_secs(1)).await;
    let (status, _) = call(&app, "GET", "/v1/admin/flags", Some(&w.operator), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unset names nobody");

    let (status, _) = call(&w.app, "GET", "/v1/admin/flags", Some(&w.operator), None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn the_token_only_owner_of_a_fresh_store_is_the_operator() {
    let url = store();
    let (host_url, _host) = recording_host().await;
    let (app, state) = replica(&url, &host_url, None, Duration::from_secs(1)).await;
    let issued =
        wheel_api::auth::api_token::bootstrap_owner(&state.db, "op@example.test", "operator")
            .await
            .unwrap()
            .expect("an empty store bootstraps");
    let (status, body) = call(&app, "GET", "/v1/admin/flags", Some(&issued.token), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (password_user, _) = signup(&app, "someone").await;
    let (status, _) = call(&app, "GET", "/v1/admin/flags", Some(&password_user), None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a password account is not the operator"
    );
}

// --------------------------------------------------------------------------------- host-wide

#[tokio::test]
async fn the_operator_saves_audits_and_pushes_host_wide_settings() {
    let w = world().await;
    let op = Some(w.operator.as_str());
    w.host
        .0
        .env_locked
        .lock()
        .unwrap()
        .push("host_locked".into());

    let (status, got) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/trial",
        op,
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["pushed"], true);
    assert_eq!(got["previous"], Value::Null);
    assert_eq!(got["apply"], "restart");
    assert_eq!(
        w.host.last("PUT", "/host/v1/flags").unwrap(),
        json!({"settings": {"trial": true}}),
        "a full replace of the host-wide layer"
    );

    let (status, got) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/kill_switch",
        op,
        Some(json!({"enabled": false})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(
        w.host.last("PUT", "/host/v1/flags").unwrap(),
        json!({"settings": {"kill_switch": false, "trial": true}})
    );

    let (status, list) = call(&w.app, "GET", "/v1/admin/flags", op, None).await;
    assert_eq!(status, StatusCode::OK);
    let trial = find(&list, "trial");
    assert_eq!(trial["saved"], true);
    assert_eq!(trial["effective"], true);
    assert_eq!(
        trial["running"],
        Value::Null,
        "an engine-side flag runs in engines"
    );
    assert_eq!(trial["stage"], "beta");
    assert_eq!(trial["history"][0]["to"], true);
    assert_eq!(trial["history"][0]["from"], Value::Null);
    assert_eq!(trial["history"][0]["actor"], w.operator_id);
    assert_eq!(trial["history"][0]["scope"], "host");
    let kill = find(&list, "kill_switch");
    assert_eq!(
        kill["running"], false,
        "a Live API flag the writing replica honours at once"
    );
    assert_eq!(
        find(&list, "pinned")["env_locked"],
        true,
        "this API's WHEEL_FLAGS"
    );
    assert_eq!(
        find(&list, "host_locked")["env_locked"],
        true,
        "the host's WHEEL_FLAGS"
    );
    assert_eq!(find(&list, "dark")["env_locked"], false);
    assert_eq!(list["pending_push"], false);

    let (status, got) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/trial",
        op,
        Some(json!({"enabled": null})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["previous"], true);
    assert_eq!(
        w.host.last("PUT", "/host/v1/flags").unwrap(),
        json!({"settings": {"kill_switch": false}}),
        "null clears"
    );

    // Unchanged: no audit row.
    call(
        &w.app,
        "PUT",
        "/v1/admin/flags/trial",
        op,
        Some(json!({"enabled": null})),
    )
    .await;
    let (_, list) = call(&w.app, "GET", "/v1/admin/flags", op, None).await;
    assert_eq!(find(&list, "trial")["history"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn host_wide_writes_are_refused_with_a_reason() {
    let w = world().await;
    let op = Some(w.operator.as_str());
    w.host
        .0
        .env_locked
        .lock()
        .unwrap()
        .push("host_locked".into());
    let cases = [
        (
            "nonexistent",
            json!({"enabled": true}),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            "pinned",
            json!({"enabled": true}),
            StatusCode::CONFLICT,
            "env_locked",
        ),
        (
            "host_locked",
            json!({"enabled": true}),
            StatusCode::CONFLICT,
            "env_locked",
        ),
        (
            "dark",
            json!({"enabled": true}),
            StatusCode::CONFLICT,
            "experimental_unconfirmed",
        ),
        (
            "dark",
            json!({"enabled": true, "confirm_experimental": false}),
            StatusCode::CONFLICT,
            "experimental_unconfirmed",
        ),
    ];
    for (name, body, want, code) in cases {
        let (status, got) = call(
            &w.app,
            "PUT",
            &format!("/v1/admin/flags/{name}"),
            op,
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, want, "{name} {body}: {got}");
        assert_eq!(got["error"]["code"], code, "{name} {body}: {got}");
    }
    for body in [
        json!({}),
        json!({"enabled": "yes"}),
        json!({"enabled": true, "other": 1}),
    ] {
        let (status, got) = call(
            &w.app,
            "PUT",
            "/v1/admin/flags/trial",
            op,
            Some(body.clone()),
        )
        .await;
        assert!(status.is_client_error(), "{body}: {status} {got}");
    }
    let (status, got) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/dark",
        op,
        Some(json!({"enabled": true, "confirm_experimental": true})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a confirmed experimental enable: {got}"
    );
    let (status, _) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/dark",
        op,
        Some(json!({"enabled": false})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "turning an off flag off needs no confirmation"
    );
}

#[tokio::test]
async fn apply_now_asks_the_host_for_a_drained_restart() {
    let w = world().await;
    let (status, got) = call(
        &w.app,
        "POST",
        "/v1/admin/flags/apply",
        Some(&w.operator),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(
        w.host.last("POST", "/host/v1/flags/apply").unwrap(),
        json!({}),
        "rolling"
    );

    let p = &w.project;
    let (status, got) = call(
        &w.app,
        "POST",
        &format!("/v1/projects/{p}/flags/apply"),
        Some(&w.owner),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(
        w.host.last("POST", "/host/v1/flags/apply").unwrap(),
        json!({"project_id": p})
    );

    let (status, _) = call(
        &w.app,
        "POST",
        "/v1/admin/flags/apply",
        Some(&w.operator),
        Some(json!({"project_id": p})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        w.host.last("POST", "/host/v1/flags/apply").unwrap(),
        json!({"project_id": p})
    );

    w.host.0.fail_flags.store(true, Ordering::SeqCst);
    let (status, got) = call(
        &w.app,
        "POST",
        "/v1/admin/flags/apply",
        Some(&w.operator),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{got}");
}

// ------------------------------------------------------------------------------- per-project

#[tokio::test]
async fn the_owner_sets_project_flags_in_the_narrow_form_only() {
    let w = world().await;
    let p = &w.project;
    let owner = Some(w.owner.as_str());
    let put = |name: &str| format!("/v1/projects/{p}/flags/{name}");

    let (status, got) = call(
        &w.app,
        "PUT",
        &put("trial"),
        owner,
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "opt in to beta: {got}");
    assert_eq!(got["pushed"], true);
    let pushed = w
        .host
        .last("PUT", &format!("/host/v1/projects/{p}"))
        .unwrap();
    assert_eq!(pushed["flags"], json!({"trial": true}));
    assert!(
        pushed["engine_secret"].is_string(),
        "the full project record is replaced"
    );

    let (status, got) = call(
        &w.app,
        "PUT",
        &put("shipped"),
        owner,
        Some(json!({"enabled": false})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "opt out of on: {got}");
    assert_eq!(
        w.host
            .last("PUT", &format!("/host/v1/projects/{p}"))
            .unwrap()["flags"],
        json!({"shipped": false, "trial": true})
    );

    for (name, body, code) in [
        ("shipped", json!({"enabled": true}), "bad_request"),
        ("trial", json!({"enabled": false}), "bad_request"),
        ("dark", json!({"enabled": true}), "bad_request"),
        ("kill_switch", json!({"enabled": false}), "bad_request"),
        ("nonexistent", json!({"enabled": true}), "bad_request"),
        (
            "trial",
            json!({"enabled": true, "confirm_experimental": true}),
            "bad_request",
        ),
    ] {
        let (status, got) = call(&w.app, "PUT", &put(name), owner, Some(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name} {body}: {got}");
        assert_eq!(got["error"]["code"], code);
    }

    w.host
        .0
        .env_locked
        .lock()
        .unwrap()
        .push("host_locked".into());
    let (status, got) = call(
        &w.app,
        "PUT",
        &put("host_locked"),
        owner,
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(
        (status, got["error"]["code"].clone()),
        (StatusCode::CONFLICT, json!("env_locked"))
    );

    let (status, _) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/web_new",
        Some(&w.operator),
        Some(json!({"enabled": false})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, got) = call(
        &w.app,
        "PUT",
        &put("web_new"),
        owner,
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{got}");
    assert_eq!(got["error"]["code"], "disabled_by_operator");

    let (status, list) = call(
        &w.app,
        "GET",
        &format!("/v1/projects/{p}/flags"),
        owner,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(find(&list, "trial")["saved"], true);
    assert_eq!(find(&list, "trial")["history"][0]["scope"], "project");
    assert_eq!(find(&list, "web_new")["disabled_by_operator"], true);
    assert_eq!(find(&list, "shipped")["host_effective"], true);
    assert!(
        list["flags"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["name"] != "kill_switch"),
        "a host-scoped flag is not offered to a project"
    );

    let (status, _) = call(
        &w.app,
        "PUT",
        &put("trial"),
        owner,
        Some(json!({"enabled": null})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        w.host
            .last("PUT", &format!("/host/v1/projects/{p}"))
            .unwrap()["flags"],
        json!({"shipped": false})
    );
}

// ---------------------------------------------------------------------------- convergence

#[tokio::test]
async fn a_failed_push_keeps_the_write_and_the_next_one_converges() {
    let w = world().await;
    let op = Some(w.operator.as_str());
    w.host.0.fail_flags.store(true, Ordering::SeqCst);

    let (status, got) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/trial",
        op,
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["pushed"], false);
    let (_, list) = call(&w.app, "GET", "/v1/admin/flags", op, None).await;
    assert_eq!(find(&list, "trial")["saved"], true, "the write stands");
    assert_eq!(list["pending_push"], true);

    let p = &w.project;
    let (status, got) = call(
        &w.app,
        "PUT",
        &format!("/v1/projects/{p}/flags/trial"),
        Some(&w.owner),
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(
        (status, got["pushed"].clone()),
        (StatusCode::OK, json!(false))
    );

    w.host.0.fail_flags.store(false, Ordering::SeqCst);
    w.host.take();
    let (status, got) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/api_restart",
        op,
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(
        (status, got["pushed"].clone()),
        (StatusCode::OK, json!(true))
    );
    assert_eq!(
        w.host.last("PUT", "/host/v1/flags").unwrap(),
        json!({"settings": {"api_restart": true, "trial": true}}),
        "the push carries the earlier, unpushed write"
    );

    // The project layer is retried in the background after any write; at boot, by sync_all.
    let deadline = Instant::now() + Duration::from_secs(5);
    while w
        .host
        .last("PUT", &format!("/host/v1/projects/{p}"))
        .is_none()
    {
        assert!(
            Instant::now() < deadline,
            "the pending project layer was never retried"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        w.host
            .last("PUT", &format!("/host/v1/projects/{p}"))
            .unwrap()["flags"],
        json!({"trial": true})
    );
    let (_, list) = call(&w.app, "GET", "/v1/admin/flags", op, None).await;
    assert_eq!(list["pending_push"], false);
}

#[tokio::test]
async fn boot_retries_every_push_an_earlier_process_left_pending() {
    let w = world().await;
    w.host.0.fail_flags.store(true, Ordering::SeqCst);
    let (status, _) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/trial",
        Some(&w.operator),
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    settle(&w.host).await;
    w.host.0.fail_flags.store(false, Ordering::SeqCst);
    w.host.take();

    let (_, fresh) = replica(&w.url, &w.host_url, None, Duration::from_secs(1)).await;
    wheel_api::flags::sync_all(&fresh).await;
    assert_eq!(
        w.host.last("PUT", "/host/v1/flags").unwrap(),
        json!({"settings": {"trial": true}})
    );
    assert!(
        !wheel_api::flags::is_pending(&w.state.db, wheel_api::flags::HOST_TARGET)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn a_deleted_projects_pending_push_is_dropped() {
    let w = world().await;
    let p = &w.project;
    w.host.0.fail_flags.store(true, Ordering::SeqCst);
    let (status, _) = call(
        &w.app,
        "PUT",
        &format!("/v1/projects/{p}/flags/trial"),
        Some(&w.owner),
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    settle(&w.host).await;
    let (status, _) = call(
        &w.app,
        "DELETE",
        &format!("/v1/projects/{p}"),
        Some(&w.owner),
        None,
    )
    .await;
    assert!(status.is_success(), "{status}");
    w.host.0.fail_flags.store(false, Ordering::SeqCst);
    w.host.take();
    wheel_api::flags::sync_all(&w.state).await;
    assert!(w
        .host
        .last("PUT", &format!("/host/v1/projects/{p}"))
        .is_none());
    assert!(!wheel_api::flags::is_pending(&w.state.db, p).await.unwrap());
}

// ------------------------------------------------------------------------------------ serving

#[tokio::test]
async fn a_live_flag_turned_off_on_one_replica_stops_on_another_within_the_ttl() {
    let w = world().await;
    let ttl = Duration::from_millis(400);
    let (a, _) = replica(&w.url, &w.host_url, Some(&w.operator_id), ttl).await;
    let (b, _) = replica(&w.url, &w.host_url, Some(&w.operator_id), ttl).await;
    let user = Some(w.outsider.as_str());

    let (_, served) = call(&b, "GET", "/v1/flags", user, None).await;
    assert_eq!(find(&served, "kill_switch")["enabled"], true);
    let (_, before) = call(&a, "GET", "/v1/flags", user, None).await;
    assert_eq!(find(&before, "api_restart")["enabled"], false);

    let written = Instant::now();
    for (name, on) in [("kill_switch", false), ("api_restart", true)] {
        let (status, got) = call(
            &a,
            "PUT",
            &format!("/v1/admin/flags/{name}"),
            Some(&w.operator),
            Some(json!({"enabled": on})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{got}");
    }
    let (_, on_a) = call(&a, "GET", "/v1/flags", user, None).await;
    assert_eq!(
        find(&on_a, "kill_switch")["enabled"],
        false,
        "the writing replica, at once"
    );
    assert_eq!(
        find(&on_a, "api_restart")["enabled"],
        false,
        "a Restart flag keeps its value until this process restarts"
    );

    loop {
        let (_, on_b) = call(&b, "GET", "/v1/flags", user, None).await;
        if find(&on_b, "kill_switch")["enabled"] == false {
            break;
        }
        assert!(
            written.elapsed() <= ttl + Duration::from_millis(200),
            "replica B still honoured the flag {:?} after the write",
            written.elapsed()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn served_flags_are_the_api_and_web_ones_for_any_signed_in_user() {
    let w = world().await;
    let (status, _) = call(&w.app, "GET", "/v1/flags", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, served) = call(&w.app, "GET", "/v1/flags", Some(&w.guest), None).await;
    assert_eq!(status, StatusCode::OK);
    let mut names: Vec<&str> = served["flags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["api_restart", "kill_switch", "pinned", "web_new"]);
    let pinned = find(&served, "pinned");
    assert_eq!(pinned["enabled"], false, "WHEEL_FLAGS=-pinned");
    assert_eq!(pinned["apply"], "restart");
    assert_eq!(pinned["introduced_in"], "0.1.0");
}

#[test]
#[should_panic(expected = "may not exceed")]
fn a_live_ttl_above_five_seconds_is_refused() {
    flags(Duration::from_secs(6));
}

#[test]
fn the_startup_line_lists_every_flag_by_name_only() {
    let f = flags(Duration::from_secs(1));
    let host = std::collections::BTreeMap::from([("trial".to_string(), true)]);
    assert_eq!(
        f.startup_line(&host),
        "-api_restart,-dark,-host_locked,+kill_switch,-pinned,+shipped,+trial,-web_new"
    );
}

// ------------------------------------------------------------------------- the engine proxy

#[tokio::test]
async fn the_engine_proxy_reaches_no_host_flag_route() {
    let w = world().await;
    let p = &w.project;
    let mut attempts = Vec::new();
    for parent in ["..", "%2e%2e", "%252e%252e", ".%2e", "%2E%2e"] {
        for sep in ["/", "%2f", "%252f"] {
            for (depth, tail) in [(3, "flags"), (3, "flags/apply"), (1, ""), (2, "")] {
                let mut parts = vec![parent; depth];
                parts.push(tail);
                attempts.push(parts.join(sep));
            }
        }
    }
    attempts.push("v1/flags".into());
    attempts.push("v1/admin/flags".into());
    for rest in &attempts {
        for method in ["GET", "PUT", "POST"] {
            call(
                &w.app,
                method,
                &format!("/v1/projects/{p}/engine/{rest}"),
                Some(&w.owner),
                Some(json!({"settings": {"trial": true}, "flags": {"trial": true}})),
            )
            .await;
        }
    }
    call(
        &w.app,
        "GET",
        &format!("/v1/projects/{p}/engine/v1/board"),
        Some(&w.owner),
        None,
    )
    .await;
    let seen = w.host.take();
    assert!(
        seen.iter()
            .any(|(_, path, _)| path.ends_with("/engine/v1/board")),
        "the proxy forwarded nothing, so this test proved nothing"
    );
    for (method, path, _) in seen {
        assert!(
            path.starts_with(&format!("/host/v1/projects/{p}/engine/")),
            "{method} {path} escaped the project's engine prefix"
        );
    }
}

#[tokio::test]
async fn a_member_granted_admin_may_set_project_flags_too() {
    let w = world().await;
    let p = &w.project;
    let admin = Some(w.admin_member.as_str());
    let (status, got) = call(
        &w.app,
        "PUT",
        &format!("/v1/projects/{p}/flags/trial"),
        admin,
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    let (status, list) = call(
        &w.app,
        "GET",
        &format!("/v1/projects/{p}/flags"),
        admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, me) = call(&w.app, "GET", "/v1/auth/me", admin, None).await;
    assert_eq!(find(&list, "trial")["history"][0]["actor"], me["id"]);
}

// ------------------------------------------------------- the token-only arm stays unreachable

/// The operator check's second arm is "a token-only account". Only `bootstrap_owner` makes one,
/// and only on an empty store. This drives every route that writes a password with the sentinel
/// itself as the password, and requires that the store still holds exactly the one bootstrap row.
#[tokio::test]
async fn no_route_can_produce_a_token_only_account() {
    const SENTINEL: &str = wheel_api::auth::local::TOKEN_ONLY;
    let url = store();
    let (host_url, _host) = recording_host().await;
    let (app, state) = replica(&url, &host_url, None, Duration::from_secs(1)).await;
    let owner =
        wheel_api::auth::api_token::bootstrap_owner(&state.db, "op@example.test", "operator")
            .await
            .unwrap()
            .expect("an empty store bootstraps");
    assert!(
        wheel_api::auth::api_token::bootstrap_owner(&state.db, "again@example.test", "x")
            .await
            .unwrap()
            .is_none(),
        "a second bootstrap on a populated store"
    );

    // Signup, and the owner's account creation, with the sentinel (and padded forms) as password.
    let mut sessions = Vec::new();
    for (i, password) in [SENTINEL.to_string(), format!("{SENTINEL}{SENTINEL}")]
        .iter()
        .enumerate()
    {
        for route in ["/v1/auth/signup", "/v1/auth/users"] {
            let email = format!("u{i}-{}@example.test", route.len());
            let token = (route == "/v1/auth/users").then_some(owner.token.as_str());
            let (status, _) = call(
                &app,
                "POST",
                route,
                token,
                Some(json!({"email": email, "password": password})),
            )
            .await;
            if status.is_success() {
                let (status, body) = call(
                    &app,
                    "POST",
                    "/v1/auth/login",
                    None,
                    Some(json!({"email": email, "password": password})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{route}: {body}");
                sessions.push((
                    body["token"].as_str().unwrap().to_string(),
                    password.clone(),
                ));
            }
        }
    }

    // A password change to the sentinel.
    let (user, _) = signup(&app, "changer").await;
    let (status, body) = call(
        &app,
        "POST",
        "/v1/auth/password",
        Some(&user),
        Some(json!({"current_password": "Correct-Horse-9!", "new_password": format!("{SENTINEL}{SENTINEL}")})),
    )
    .await;
    assert!(status.is_success(), "{body}");

    let rows: i64 = wheel_api::db_scalar!(
        &state.db,
        "SELECT COUNT(*) FROM users WHERE password_hash = $1",
        SENTINEL
    )
    .unwrap();
    assert_eq!(rows, 1, "only the bootstrap owner may hold the sentinel");
    for (token, password) in &sessions {
        let (status, _) = call(&app, "GET", "/v1/admin/flags", Some(token), None).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "an account made with password {password:?} is the operator"
        );
    }
}

/// The same property, pinned in the source: the sentinel is written by exactly one function, and
/// that function has exactly one caller. A new route that wrote it would fail here.
#[test]
fn only_bootstrap_owner_writes_the_token_only_sentinel() {
    fn walk(dir: &std::path::Path, out: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push((
                    path.display().to_string(),
                    std::fs::read_to_string(&path).unwrap(),
                ));
            }
        }
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    walk(&root.join("src"), &mut files);
    walk(&root.join("../wheeld/src"), &mut files);

    let holding = |needle: &str| -> Vec<String> {
        files
            .iter()
            .filter(|(_, src)| src.contains(needle))
            .map(|(p, _)| p.rsplit("crates/").next().unwrap().to_string())
            .collect()
    };
    assert_eq!(
        holding("\"!token-only\""),
        ["wheel-api/src/auth/local.rs"],
        "the literal"
    );
    // Every use of the identifier outside tests: the definition, the one insert, and two SELECT
    // binds. An UPDATE, or a second insert, bound to the constant would be a fifth use.
    let code_uses = |src: &str| -> Vec<(usize, String)> {
        let src = src.split("#[cfg(test)]\nmod tests").next().unwrap();
        src.lines()
            .enumerate()
            .filter(|(_, l)| l.contains("TOKEN_ONLY") && !l.trim_start().starts_with("//"))
            .map(|(i, l)| (i, l.trim().to_string()))
            .collect()
    };
    for (path, src) in &files {
        if !path.ends_with("auth/local.rs") {
            assert!(code_uses(src).is_empty(), "{path} uses TOKEN_ONLY");
        }
    }
    let local = &files
        .iter()
        .find(|(p, _)| p.ends_with("auth/local.rs"))
        .unwrap()
        .1;
    let uses = code_uses(local);
    let lines: Vec<&str> = local.lines().collect();
    let statement_before = |i: usize| -> String {
        lines[..i]
            .iter()
            .rev()
            .find_map(|l| {
                let t = l.trim_start().trim_start_matches('"');
                ["SELECT", "INSERT", "UPDATE", "DELETE"]
                    .into_iter()
                    .find(|k| t.starts_with(k))
            })
            .unwrap_or("none")
            .to_string()
    };
    let kinds: Vec<String> = uses
        .iter()
        .map(|(i, l)| {
            if l.starts_with("pub const TOKEN_ONLY") {
                "definition".into()
            } else if l.starts_with("insert_user(") {
                "insert".into()
            } else {
                statement_before(*i)
            }
        })
        .collect();
    assert_eq!(
        kinds,
        ["definition", "insert", "SELECT", "SELECT"],
        "uses of TOKEN_ONLY in auth/local.rs: {uses:?}"
    );

    let mut migrations = Vec::new();
    for dir in ["migrations", "migrations_sqlite"] {
        for entry in std::fs::read_dir(root.join(dir)).unwrap() {
            let path = entry.unwrap().path();
            if std::fs::read_to_string(&path)
                .unwrap()
                .contains("token-only")
            {
                migrations.push(path.display().to_string());
            }
        }
    }
    assert!(
        migrations.is_empty(),
        "a migration writes the sentinel: {migrations:?}"
    );
    let mut callers = holding("create_token_only_user(");
    callers.sort();
    assert_eq!(
        callers,
        [
            "wheel-api/src/auth/api_token.rs",
            "wheel-api/src/auth/local.rs"
        ],
        "the definition, and bootstrap_owner"
    );
    let api_token = &files
        .iter()
        .find(|(p, _)| p.ends_with("auth/api_token.rs"))
        .unwrap()
        .1;
    assert_eq!(api_token.matches("create_token_only_user(").count(), 1);
}

/// Adversary F4 Low 2: under `jwks` (or `external`) the user id is the IdP's subject. A subject
/// equal to the token-only owner's uuid must not make its holder the operator; only the owner's own
/// `wht_` token (or a local session) proves that account.
#[tokio::test]
async fn an_idp_subject_equal_to_the_owners_uuid_is_not_the_operator() {
    const DEV_SECRET: &str = "flags-dev-secret-at-least-32-characters";
    let url = store();
    let (host_url, _host) = recording_host().await;
    let mut config = cfg(&url, &host_url, None);
    config.env = Env::Dev;
    config.auth_mode = AuthMode::Jwks;
    config.dev_secret = Some(DEV_SECRET.into());
    config.jwks_issuer = "https://idp.flags.test".into();
    let (app, state) = replica_with(config, Duration::from_secs(1)).await;
    let owner =
        wheel_api::auth::api_token::bootstrap_owner(&state.db, "op@example.test", "operator")
            .await
            .unwrap()
            .expect("an empty store bootstraps");
    let (_, me) = call(&app, "GET", "/v1/auth/me", Some(&owner.token), None).await;
    let owner_id = me["id"].as_str().expect("the owner's id").to_string();

    let now = chrono::Utc::now().timestamp();
    let forged = jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
        &json!({"sub": owner_id, "iss": "https://idp.flags.test", "exp": now + 3600, "nbf": now - 60}),
        &jsonwebtoken::EncodingKey::from_secret(DEV_SECRET.as_bytes()),
    )
    .unwrap();
    let (status, body) = call(&app, "GET", "/v1/auth/me", Some(&forged), None).await;
    assert_eq!(status, StatusCode::OK, "the IdP token is valid: {body}");
    assert_eq!(body["id"], owner_id.as_str(), "and names the owner's id");

    let (status, _) = call(&app, "GET", "/v1/admin/flags", Some(&forged), None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an IdP subject is not the token-only owner"
    );
    let (status, _) = call(&app, "GET", "/v1/admin/flags", Some(&owner.token), None).await;
    assert_eq!(status, StatusCode::OK, "the owner's own token still is");
}

/// Adversary F4 nit: the record a flag push sends carries the project's real capabilities, so a
/// host that honours them can never have a flag write switch a project's ingress off.
#[tokio::test]
async fn a_flag_push_carries_the_projects_real_capabilities() {
    let w = world().await;
    let p = &w.project;
    let (status, body) = call(
        &w.app,
        "PATCH",
        &format!("/v1/projects/{p}"),
        Some(&w.owner),
        Some(json!({"capabilities": {"http": true}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = call(
        &w.app,
        "PUT",
        &format!("/v1/projects/{p}/flags/trial"),
        Some(&w.owner),
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let record = w
        .host
        .last("PUT", &format!("/host/v1/projects/{p}"))
        .unwrap();
    assert_eq!(record["capabilities"], json!({"http": true}));
    assert_eq!(record["flags"], json!({"trial": true}));
}

/// Adversary F4 Low 1: the setting, its audit row and the push mark commit together. With the
/// audit insert made to fail, the setting must not have changed and nothing may be pending.
#[tokio::test]
async fn a_change_that_cannot_be_audited_does_not_happen() {
    let w = world().await;
    wheel_api::db_execute!(&w.state.db, "DROP TABLE flag_audit").unwrap();
    let (status, _) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/trial",
        Some(&w.operator),
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        wheel_api::flags::load_host(&w.state.db)
            .await
            .unwrap()
            .is_empty(),
        "the setting stood without its audit row"
    );
    assert!(
        !wheel_api::flags::is_pending(&w.state.db, wheel_api::flags::HOST_TARGET)
            .await
            .unwrap()
    );
    assert!(
        w.host
            .take()
            .iter()
            .all(|(method, path, _)| !(method == "PUT" && path == "/host/v1/flags")),
        "an unaudited change reached the host"
    );
}
