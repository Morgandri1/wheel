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
    /// Each flag layer the host holds, by target ("host" or a project id): its generation and
    /// settings. The §2.4a arbiter: newer wins, equal must match, older is `409 stale_generation`.
    held: Mutex<std::collections::BTreeMap<String, (i64, Value)>>,
    /// Project records, as provisioned and deleted.
    projects: Mutex<std::collections::BTreeSet<String>>,
    /// Hold the next flag push this long before applying it, so a later one can overtake it.
    delay_next_ms: std::sync::atomic::AtomicU64,
    /// Apply the next flag push, then answer 503 as if the response were lost on the way back.
    lose_next_response: AtomicBool,
    /// Every flag push the host ruled on: (target, generation, status), in the order decided.
    decided: Mutex<Vec<(String, i64, u16)>>,
    /// While set, apply each flag push but answer 200 with this body instead of the honest echo:
    /// a host that misreports what it applied.
    misecho: Mutex<Option<Value>>,
    /// Apply the next flag push, then hold its answer this long, so a later push's answer arrives
    /// first.
    delay_answer_next_ms: std::sync::atomic::AtomicU64,
    /// When that held answer is finally sent, start failing every flag call, so nothing after it can
    /// read the host or push again and repair a mark the late answer moved.
    fail_after_late_answer: AtomicBool,
    /// Refuse flag pushes (PUT) with 503 while reads still answer.
    fail_flag_puts: AtomicBool,
    /// Answer this many more flag reads (GET), then refuse every one with 503. `None`: never refuse.
    reads_left: Mutex<Option<u32>>,
}

#[derive(Clone, Default)]
struct Host(Arc<HostInner>);

impl Host {
    fn take(&self) -> Vec<(String, String, Value)> {
        std::mem::take(&mut *self.0.log.lock().unwrap())
    }
    /// The layer the host holds for `target`, and its generation.
    fn holds(&self, target: &str) -> Option<(i64, Value)> {
        self.0.held.lock().unwrap().get(target).cloned()
    }
    /// Put a layer on the host directly, as if pushed from a store that has since been lost.
    fn seed(&self, target: &str, generation: i64, settings: Value) {
        self.0
            .held
            .lock()
            .unwrap()
            .insert(target.to_string(), (generation, settings));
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
    fn count(&self, method: &str, path: &str) -> usize {
        self.0
            .log
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, p, _)| m == method && p == path)
            .count()
    }
    fn decided(&self, target: &str) -> Vec<(i64, u16)> {
        self.0
            .decided
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, _, _)| t == target)
            .map(|(_, g, s)| (*g, *s))
            .collect()
    }
    fn layer(&self, target: &str) -> Value {
        let (generation, settings) = self.holds(target).unwrap_or((0, json!({})));
        json!({"generation": generation, "settings": settings})
    }
}

/// The flag layer a host path names: "host", or the project id of `/host/v1/projects/{id}/flags`.
fn flag_target(path: &str) -> Option<String> {
    if path == "/host/v1/flags" {
        return Some("host".into());
    }
    path.strip_prefix("/host/v1/projects/")?
        .strip_suffix("/flags")
        .map(str::to_string)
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
            host.0
                .log
                .lock()
                .unwrap()
                .push((method.clone(), path.clone(), body.clone()));
            let target = flag_target(&path);
            if (target.is_some() || path.starts_with("/host/v1/flags"))
                && host.0.fail_flags.load(Ordering::SeqCst)
            {
                return (StatusCode::SERVICE_UNAVAILABLE, axum::Json(json!({})))
                    .into_response_pair();
            }
            let reply =
                |status: StatusCode, body: Value| (status, axum::Json(body)).into_response_pair();
            if target.is_some() {
                if method == "PUT" && host.0.fail_flag_puts.load(Ordering::SeqCst) {
                    return reply(StatusCode::SERVICE_UNAVAILABLE, json!({}));
                }
                if method == "GET" {
                    let mut left = host.0.reads_left.lock().unwrap();
                    match left.as_mut() {
                        Some(0) => return reply(StatusCode::SERVICE_UNAVAILABLE, json!({})),
                        Some(n) => *n -= 1,
                        None => {}
                    }
                }
            }
            match (method.as_str(), target) {
                ("PUT", Some(target)) => {
                    let delay = host.0.delay_next_ms.swap(0, Ordering::SeqCst);
                    if delay > 0 {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
                    if target != "host" && !host.0.projects.lock().unwrap().contains(&target) {
                        return reply(
                            StatusCode::NOT_FOUND,
                            json!({"error": {"code": "not_found"}}),
                        );
                    }
                    let Some(n) = body["generation"]
                        .as_i64()
                        .filter(|n| (1..=1i64 << 53).contains(n))
                    else {
                        return reply(
                            StatusCode::BAD_REQUEST,
                            json!({"error": {"code": "bad_generation"}}),
                        );
                    };
                    let settings = body["settings"].clone();
                    let decide = |status: StatusCode| {
                        host.0
                            .decided
                            .lock()
                            .unwrap()
                            .push((target.clone(), n, status.as_u16()));
                    };
                    {
                    let mut held = host.0.held.lock().unwrap();
                    let g = held.get(&target).map_or(0, |(g, _)| *g);
                    if n < g {
                        decide(StatusCode::CONFLICT);
                        return reply(
                            StatusCode::CONFLICT,
                            json!({"error": {"code": "stale_generation", "message": "older than held", "current": g}}),
                        );
                    }
                    if n == g && held.get(&target).map(|(_, s)| s) != Some(&settings) {
                        decide(StatusCode::CONFLICT);
                        return reply(
                            StatusCode::CONFLICT,
                            json!({"error": {"code": "generation_conflict"}}),
                        );
                    }
                    decide(StatusCode::OK);
                    held.insert(target.clone(), (n, settings));
                    }
                    let hold_answer = host.0.delay_answer_next_ms.swap(0, Ordering::SeqCst);
                    if hold_answer > 0 {
                        tokio::time::sleep(Duration::from_millis(hold_answer)).await;
                        if host.0.fail_after_late_answer.swap(false, Ordering::SeqCst) {
                            host.0.fail_flags.store(true, Ordering::SeqCst);
                        }
                    }
                    if host.0.lose_next_response.swap(false, Ordering::SeqCst) {
                        return reply(StatusCode::SERVICE_UNAVAILABLE, json!({}));
                    }
                    if let Some(body) = host.0.misecho.lock().unwrap().clone() {
                        return reply(StatusCode::OK, body);
                    }
                    reply(StatusCode::OK, json!({"generation": n}))
                }
                ("GET", Some(target)) if target == "host" => {
                    let locked: serde_json::Map<String, Value> = host
                        .0
                        .env_locked
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|n| (n.clone(), Value::Bool(true)))
                        .collect();
                    let projects: serde_json::Map<String, Value> = host
                        .0
                        .projects
                        .lock()
                        .unwrap()
                        .clone()
                        .into_iter()
                        .map(|p| {
                            let layer = host.layer(&p);
                            (p, layer)
                        })
                        .collect();
                    let mut answer = host.layer("host");
                    answer["env_locked"] = Value::Object(locked);
                    answer["projects"] = Value::Object(projects);
                    reply(StatusCode::OK, answer)
                }
                ("GET", Some(target)) => {
                    if host.0.projects.lock().unwrap().contains(&target) {
                        reply(StatusCode::OK, host.layer(&target))
                    } else {
                        reply(StatusCode::NOT_FOUND, json!({}))
                    }
                }
                _ => {
                    if let Some(id) = path
                        .strip_prefix("/host/v1/projects/")
                        .filter(|r| !r.contains('/'))
                    {
                        match method.as_str() {
                            "PUT" => {
                                host.0.projects.lock().unwrap().insert(id.to_string());
                            }
                            "DELETE" => {
                                host.0.projects.lock().unwrap().remove(id);
                                host.0.held.lock().unwrap().remove(id);
                            }
                            _ => {}
                        }
                    }
                    if method == "GET" && path.starts_with("/host/v1/projects/") {
                        return reply(StatusCode::OK, json!({"status": "running"}));
                    }
                    reply(StatusCode::OK, json!({"ok": true}))
                }
            }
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
        engine_reads: wheel_api::config::EngineReads::DEFAULT,
        public_base_url: "https://api.wheel.test".into(),
        max_projects_per_user: 20,
        project_creates: wheel_api::config::CreateLimits::DEFAULT,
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
            mcp_reads: wheel_api::http::bounded::McpReads::new(
                &wheel_api::config::EngineReads::DEFAULT,
            ),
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
        (
            "POST",
            "/v1/admin/flags/resolve".to_string(),
            Some(json!({"keep": "stored"})),
        ),
        ("POST", "/v1/admin/flags/resolve".to_string(), junk.clone()),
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
        (
            "POST",
            format!("/v1/projects/{p}/flags/resolve"),
            Some(json!({"keep": "host"})),
        ),
        (
            "POST",
            format!("/v1/projects/{p}/flags/resolve"),
            junk.clone(),
        ),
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
    // A wrong method is a 404 too, never a 405 that would confirm the route to anyone.
    for (method, uri) in [
        ("PUT", "/v1/admin/flags".to_string()),
        ("DELETE", "/v1/admin/flags".to_string()),
        ("GET", "/v1/admin/flags/trial".to_string()),
        ("PUT", "/v1/admin/flags/apply".to_string()),
        ("GET", "/v1/admin/flags/apply".to_string()),
        ("GET", "/v1/admin/flags/resolve".to_string()),
        ("PUT", format!("/v1/projects/{p}/flags/resolve")),
        ("POST", format!("/v1/projects/{p}/flags")),
        ("GET", format!("/v1/projects/{p}/flags/trial")),
        ("PUT", format!("/v1/projects/{p}/flags/apply")),
    ] {
        for token in [None, Some(w.operator.as_str()), Some(w.owner.as_str())] {
            let (status, _) = call(&w.app, method, &uri, token, body.clone()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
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
        w.host.last("PUT", "/host/v1/flags").unwrap()["settings"],
        json!({"trial": true}),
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
        w.host.last("PUT", "/host/v1/flags").unwrap()["settings"],
        json!({"kill_switch": false, "trial": true})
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
        w.host.last("PUT", "/host/v1/flags").unwrap()["settings"],
        json!({"kill_switch": false}),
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
    assert_eq!(
        w.host
            .last("PUT", &format!("/host/v1/projects/{p}/flags"))
            .unwrap()["settings"],
        json!({"trial": true}),
        "a full replace of the project's layer"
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
            .last("PUT", &format!("/host/v1/projects/{p}/flags"))
            .unwrap()["settings"],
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
            .last("PUT", &format!("/host/v1/projects/{p}/flags"))
            .unwrap()["settings"],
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
        w.host.last("PUT", "/host/v1/flags").unwrap()["settings"],
        json!({"api_restart": true, "trial": true}),
        "the push carries the earlier, unpushed write"
    );

    // The project layer is retried in the background after any write; at boot, by sync_all.
    let deadline = Instant::now() + Duration::from_secs(5);
    while w.host.holds(p).is_none() {
        assert!(
            Instant::now() < deadline,
            "the pending project layer was never retried"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(w.host.holds(p).unwrap().1, json!({"trial": true}));
    // The host holds the layer once it has the PUT; the acknowledgement is recorded only after the
    // answer comes back, so the pending mark clears a moment later.
    loop {
        let (_, list) = call(&w.app, "GET", "/v1/admin/flags", op, None).await;
        if list["pending_push"] == false {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the retried push was never acknowledged"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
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
        w.host.last("PUT", "/host/v1/flags").unwrap()["settings"],
        json!({"trial": true})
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
    assert!(
        w.host.holds(p).is_none(),
        "a deleted project's flags reached the host"
    );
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
/// §2.4a: a flag push goes to the project's own flags route with the layer and its generation,
/// and never re-sends the project's secrets or record.
#[tokio::test]
async fn a_project_flag_push_carries_only_its_layer_and_generation() {
    let w = world().await;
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
        (StatusCode::OK, json!(true)),
        "{got}"
    );
    let body = w
        .host
        .last("PUT", &format!("/host/v1/projects/{p}/flags"))
        .expect("pushed on the flags route");
    let keys: Vec<&String> = body.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["generation", "settings"]);
    assert_eq!(body["settings"], json!({"trial": true}));
    assert_eq!(
        w.host.count("PUT", &format!("/host/v1/projects/{p}")),
        0,
        "a flag write re-sent the project record"
    );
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

// ------------------------------------------------------------------ push ordering (plan §2.4a)

/// Make a write whose push the host holds back, then a second write whose push overtakes it.
/// Returns both answers once the host has gone quiet.
async fn overtaken(
    w: &World,
    uri: &str,
    host_path: &str,
    token: &str,
    first: Option<bool>,
    second: Option<bool>,
) -> (Value, Value) {
    settle(&w.host).await;
    let before = w.host.count("PUT", host_path);
    w.host.0.delay_next_ms.store(800, Ordering::SeqCst);
    let (app, held_uri, held_token) = (w.app.clone(), uri.to_string(), token.to_string());
    let held_back = tokio::spawn(async move {
        call(
            &app,
            "PUT",
            &held_uri,
            Some(&held_token),
            Some(json!({"enabled": first})),
        )
        .await
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while w.host.count("PUT", host_path) == before {
        assert!(
            Instant::now() < deadline,
            "the first push never reached the host"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (status, second_got) = call(
        &w.app,
        "PUT",
        uri,
        Some(token),
        Some(json!({"enabled": second})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second_got}");
    let (status, first_got) = held_back.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{first_got}");
    wheel_api::flags::retries_settled(&w.state).await;
    settle(&w.host).await;
    (first_got, second_got)
}

/// Test 1 (QA's F4 blocker): a slow push overtaken by a newer one is refused by the host, which
/// keeps the newer layer. `pushed: true` on the older write means what the contract says: the
/// host acknowledged that generation or a newer one.
#[tokio::test]
async fn pushes_that_land_out_of_order_leave_the_latest_layer() {
    let w = world().await;
    let (first, second) = overtaken(
        &w,
        "/v1/admin/flags/kill_switch",
        "/host/v1/flags",
        &w.operator,
        Some(false),
        None,
    )
    .await;
    assert_eq!(second["pushed"], true, "{second}");
    assert_eq!(first["pushed"], true, "{first}");
    assert_eq!(
        w.host.decided("host"),
        [(2, 200), (1, 409)],
        "the late, older push was refused"
    );
    assert_eq!(
        w.host.holds("host"),
        Some((2, json!({}))),
        "the stale off came back"
    );
    assert!(
        !wheel_api::flags::is_pending(&w.state.db, wheel_api::flags::HOST_TARGET)
            .await
            .unwrap()
    );
}

/// Test 2: clear-then-set and set-then-clear, each with the later write's push landing first.
/// The later generation wins either way, for the host-wide layer and a project's.
#[tokio::test]
async fn a_clear_and_a_set_in_either_order_end_on_the_later_write() {
    let w = world().await;
    let op = w.operator.clone();
    let (status, _) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/trial",
        Some(&op),
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    overtaken(
        &w,
        "/v1/admin/flags/trial",
        "/host/v1/flags",
        &op,
        None,
        Some(true),
    )
    .await;
    assert_eq!(
        w.host.holds("host"),
        Some((3, json!({"trial": true}))),
        "clear, then set"
    );

    overtaken(
        &w,
        "/v1/admin/flags/trial",
        "/host/v1/flags",
        &op,
        Some(false),
        None,
    )
    .await;
    assert_eq!(
        w.host.holds("host"),
        Some((5, json!({}))),
        "set, then clear"
    );
    let decided = w.host.decided("host");
    assert_eq!(
        decided,
        [(1, 200), (3, 200), (2, 409), (5, 200), (4, 409)],
        "every decision the host made, in order: {decided:?}"
    );

    let p = w.project.clone();
    let owner = w.owner.clone();
    let uri = format!("/v1/projects/{p}/flags/trial");
    let host_path = format!("/host/v1/projects/{p}/flags");
    overtaken(&w, &uri, &host_path, &owner, Some(true), None).await;
    assert_eq!(w.host.holds(&p), Some((7, json!({}))));
    overtaken(&w, &uri, &host_path, &owner, Some(true), None).await;
    assert_eq!(w.host.holds(&p), Some((9, json!({}))));
    assert!(!wheel_api::flags::is_pending(&w.state.db, &p).await.unwrap());
}

/// Test 3: the host applied a push but its answer was lost. The retry carries the same
/// generation and contents, and the host takes it as the same push.
#[tokio::test]
async fn a_push_whose_answer_was_lost_is_retried_as_the_same_generation() {
    let w = world().await;
    w.host.0.lose_next_response.store(true, Ordering::SeqCst);
    let (status, got) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/trial",
        Some(&w.operator),
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["pushed"], true, "{got}");
    assert_eq!(w.host.decided("host"), [(1, 200), (1, 200)]);
    assert_eq!(w.host.holds("host"), Some((1, json!({"trial": true}))));
}

/// Test 4: the host holds generations past this store's counter (here, a project layer this store
/// has no row for). Boot moves the counter past them and pushes what was pending; every later
/// write outranks anything the host holds, including what it gained since boot.
#[tokio::test]
async fn a_counter_behind_the_host_is_moved_past_it() {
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
    assert_eq!(
        (status, got["pushed"].clone()),
        (StatusCode::OK, json!(false))
    );
    settle(&w.host).await;

    let stray = uuid::Uuid::new_v4().to_string();
    w.host.0.projects.lock().unwrap().insert(stray.clone());
    w.host.seed(&stray, 50, json!({"trial": true}));
    w.host.0.fail_flags.store(false, Ordering::SeqCst);

    let (_, fresh) = replica(&w.url, &w.host_url, None, Duration::from_secs(1)).await;
    wheel_api::flags::sync_all(&fresh).await;
    assert_eq!(
        w.host.holds("host"),
        Some((1, json!({"trial": true}))),
        "the pending layer"
    );

    let (status, got) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/kill_switch",
        op,
        Some(json!({"enabled": false})),
    )
    .await;
    assert_eq!(
        (status, got["pushed"].clone()),
        (StatusCode::OK, json!(true)),
        "{got}"
    );
    assert_eq!(
        w.host.holds("host"),
        Some((51, json!({"kill_switch": false, "trial": true})))
    );

    // Generations are taken at write time; the host gaining one since then still loses to the
    // next write, because every push first moves the counter past what the host holds.
    settle(&w.host).await;
    w.host.seed(&stray, 80, json!({}));
    let (status, got) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/kill_switch",
        op,
        Some(json!({"enabled": null})),
    )
    .await;
    assert_eq!(
        (status, got["pushed"].clone()),
        (StatusCode::OK, json!(true)),
        "{got}"
    );
    assert_eq!(w.host.holds("host"), Some((52, json!({"trial": true}))));
    let (status, got) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/trial",
        op,
        Some(json!({"enabled": false})),
    )
    .await;
    assert_eq!(
        (status, got["pushed"].clone()),
        (StatusCode::OK, json!(true)),
        "{got}"
    );
    assert_eq!(w.host.holds("host"), Some((81, json!({"trial": false}))));
}

/// Test 6: a project deleted while its flag push is in flight. The push lands on the project's
/// flags route, which answers 404 and creates nothing: no record, no secrets, no layer.
#[tokio::test]
async fn a_flag_push_that_lands_after_its_project_was_deleted_recreates_nothing() {
    let w = world().await;
    let p = w.project.clone();
    let flags_path = format!("/host/v1/projects/{p}/flags");
    w.host.0.delay_next_ms.store(800, Ordering::SeqCst);
    let (app, owner, uri) = (
        w.app.clone(),
        w.owner.clone(),
        format!("/v1/projects/{p}/flags/trial"),
    );
    let write = tokio::spawn(async move {
        call(
            &app,
            "PUT",
            &uri,
            Some(&owner),
            Some(json!({"enabled": true})),
        )
        .await
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while w.host.count("PUT", &flags_path) == 0 {
        assert!(Instant::now() < deadline, "the push never reached the host");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (status, _) = call(
        &w.app,
        "DELETE",
        &format!("/v1/projects/{p}"),
        Some(&w.owner),
        None,
    )
    .await;
    assert!(status.is_success(), "{status}");

    let (status, got) = write.await.unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "the write stood when it was made: {got}"
    );
    assert_eq!(got["pushed"], false, "{got}");
    settle(&w.host).await;
    wheel_api::flags::sync_all(&w.state).await;

    assert!(
        w.host.decided(&p).is_empty(),
        "the host applied a deleted project's flags"
    );
    assert!(w.host.holds(&p).is_none());
    assert!(
        !w.host.0.projects.lock().unwrap().contains(&p),
        "the record came back"
    );
    assert_eq!(
        w.host.count("PUT", &format!("/host/v1/projects/{p}")),
        0,
        "secrets were re-sent"
    );
    assert!(!wheel_api::flags::is_pending(&w.state.db, &p).await.unwrap());
}

/// Every log line at ERROR, for asserting a test produced one.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Captured;
    fn make_writer(&'a self) -> Captured {
        self.clone()
    }
}

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

/// Test 7: the store is restored from a backup older than what the host holds. Boot notices,
/// audits each differing flag as `system:restore`, logs an error, marks the layer diverged and
/// pushes nothing; ordinary writes wait. The operator keeps the host's settings, which is an
/// ordinary write at a new generation; a project admin keeps the store's for a project layer.
#[tokio::test]
async fn a_restored_store_diverges_and_nothing_is_pushed_until_someone_chooses() {
    let w = world().await;
    let op = Some(w.operator.as_str());
    let (status, _) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/trial",
        op,
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    wheel_api::flags::retries_settled(&w.state).await;
    settle(&w.host).await;
    w.host
        .seed("host", 9, json!({"trial": false, "dark": true}));
    w.host.take();

    let errors = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(errors.clone())
        .with_max_level(tracing::Level::ERROR)
        .with_ansi(false)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    let (_, fresh) = replica(
        &w.url,
        &w.host_url,
        Some(&w.operator_id),
        Duration::from_secs(1),
    )
    .await;
    wheel_api::flags::sync_all(&fresh).await;
    wheel_api::flags::sync_all(&fresh).await;
    drop(guard);
    // Concurrent syncs may each notice the one divergence and log it; what must happen exactly
    // once is the audit, asserted on the history below.
    let log = errors.text();
    assert!(log.contains("flag layer diverged"), "{log}");
    assert!(
        log.contains("target_layer=\"host\"") || log.contains("target_layer=host"),
        "{log}"
    );

    assert!(
        w.host.take().iter().all(|(m, _, _)| m != "PUT"),
        "a diverged layer was pushed"
    );
    assert_eq!(
        w.host.holds("host"),
        Some((9, json!({"trial": false, "dark": true})))
    );

    let (_, list) = call(&w.app, "GET", "/v1/admin/flags", op, None).await;
    assert_eq!(
        list["diverged"],
        json!({"host_generation": 9, "host_settings": {"dark": true, "trial": false},
               "host_copy_changed": false})
    );
    assert_eq!(list["pending_push"], false);
    let trial = &find(&list, "trial")["history"];
    assert_eq!(trial.as_array().unwrap().len(), 2, "audited once: {trial}");
    assert_eq!(
        (
            trial[0]["actor"].clone(),
            trial[0]["from"].clone(),
            trial[0]["to"].clone()
        ),
        (json!("system:restore"), json!(false), json!(true))
    );
    let dark = &find(&list, "dark")["history"];
    assert_eq!(dark.as_array().unwrap().len(), 1, "audited once: {dark}");
    let dark = &dark[0];
    assert_eq!(
        (
            dark["actor"].clone(),
            dark["from"].clone(),
            dark["to"].clone()
        ),
        (json!("system:restore"), json!(true), Value::Null)
    );

    let (status, got) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/kill_switch",
        op,
        Some(json!({"enabled": false})),
    )
    .await;
    assert_eq!(
        (status, got["error"]["code"].clone()),
        (StatusCode::CONFLICT, json!("diverged"))
    );

    let (status, got) = call(
        &w.app,
        "POST",
        "/v1/admin/flags/resolve",
        op,
        Some(json!({"keep": "host", "confirm_experimental": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["pushed"], true);
    assert_eq!(got["differing"], json!(["dark", "trial"]));
    assert_eq!(
        w.host.holds("host"),
        Some((10, json!({"dark": true, "trial": false})))
    );
    let (_, list) = call(&w.app, "GET", "/v1/admin/flags", op, None).await;
    assert_eq!(list["diverged"], Value::Null);
    assert_eq!(find(&list, "trial")["saved"], false);
    assert_eq!(find(&list, "dark")["saved"], true);
    assert_eq!(find(&list, "trial")["history"][0]["actor"], w.operator_id);
    let (status, got) = call(
        &w.app,
        "POST",
        "/v1/admin/flags/resolve",
        op,
        Some(json!({"keep": "host"})),
    )
    .await;
    assert_eq!(
        (status, got["error"]["code"].clone()),
        (StatusCode::CONFLICT, json!("not_diverged"))
    );

    // A project layer: the admin keeps the store's settings, sent at a generation past the host's.
    // (Keeping the host's turned trial off host-wide, which would cap a project opt-in; clear it.)
    let (status, _) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/trial",
        op,
        Some(json!({"enabled": null})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let p = w.project.clone();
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
    w.host.seed(&p, 30, json!({}));
    wheel_api::flags::sync_all(&fresh).await;
    let (_, panel) = call(
        &w.app,
        "GET",
        &format!("/v1/projects/{p}/flags"),
        Some(&w.owner),
        None,
    )
    .await;
    assert_eq!(
        panel["diverged"],
        json!({"host_generation": 30, "host_settings": {}, "host_copy_changed": false})
    );
    let (status, got) = call(
        &w.app,
        "POST",
        &format!("/v1/projects/{p}/flags/resolve"),
        Some(&w.owner),
        Some(json!({"keep": "stored"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["pushed"], true);
    assert_eq!(w.host.holds(&p), Some((31, json!({"trial": true}))));
    let (_, panel) = call(
        &w.app,
        "GET",
        &format!("/v1/projects/{p}/flags"),
        Some(&w.owner),
        None,
    )
    .await;
    assert_eq!(panel["diverged"], Value::Null);
    let history = &find(&panel, "trial")["history"];
    assert_ne!(history[0]["actor"], "system:restore", "{history}");
    assert_eq!(
        (history[0]["from"].clone(), history[0]["to"].clone()),
        (Value::Null, json!(true))
    );

    // Keeping the host's adopts only what an ordinary write could set today: not an unknown
    // name, not an env-locked flag, not a project opt-in to an `on` flag. Those keep the store's.
    w.host.seed(
        &p,
        40,
        json!({"nope": true, "pinned": false, "shipped": true}),
    );
    wheel_api::flags::sync_all(&fresh).await;
    let (status, got) = call(
        &w.app,
        "POST",
        &format!("/v1/projects/{p}/flags/resolve"),
        Some(&w.owner),
        Some(json!({"keep": "host"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    let dropped: Vec<&str> = got["dropped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["flag"].as_str().unwrap())
        .collect();
    assert_eq!(dropped, ["nope", "pinned", "shipped"], "{got}");
    assert_eq!(
        got["differing"],
        json!(["nope", "pinned", "shipped", "trial"])
    );
    assert_eq!(
        w.host.holds(&p),
        Some((41, json!({}))),
        "trial's clear was adopted; nothing dropped reached the store"
    );
    assert!(
        wheel_api::flags::load_project(&w.state.db, &uuid::Uuid::parse_str(&p).unwrap())
            .await
            .unwrap()
            .is_empty()
    );
}

/// PM's case: set, clear, set again. A clear is just another generation, so the host ends on the
/// final setting, and the host's `409 stale_generation` for a replay is read as overtaken.
#[tokio::test]
async fn set_clear_set_ends_on_the_last_and_a_stale_answer_is_not_a_failure() {
    let w = world().await;
    let op = Some(w.operator.as_str());
    for on in [Some(true), None, Some(true)] {
        let (status, got) = call(
            &w.app,
            "PUT",
            "/v1/admin/flags/trial",
            op,
            Some(json!({"enabled": on})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{got}");
        assert_eq!(got["pushed"], true, "{on:?}: {got}");
    }
    settle(&w.host).await;
    assert_eq!(w.host.holds("host"), Some((3, json!({"trial": true}))));

    let http = reqwest::Client::new();
    let client = HostClient::new(http, w.host_url.clone(), Secret::new("host-secret"));
    let outcome = client
        .put_host_flags(&std::collections::BTreeMap::new(), 2)
        .await
        .expect("a stale push is not an error");
    assert_eq!(
        outcome,
        wheel_api::orchestrator::Pushed::Stale { current: 3 }
    );
    assert_eq!(
        w.host.holds("host"),
        Some((3, json!({"trial": true}))),
        "unchanged"
    );
    let conflict = client
        .put_host_flags(&std::collections::BTreeMap::new(), 3)
        .await;
    assert!(
        conflict.is_err(),
        "the same generation with other contents is an error"
    );
    let gone = client
        .put_project_flags(&uuid::Uuid::new_v4(), &std::collections::BTreeMap::new(), 4)
        .await
        .unwrap();
    assert_eq!(gone, wheel_api::orchestrator::Pushed::Gone);
}

/// A push answered `409 stale_generation` is overtaken, not delivered: the API looks again. Here
/// the host jumped ahead of this store while the push was in flight (a restore elsewhere), so the
/// write is reported as not pushed and the layer diverges, rather than being taken as acknowledged.
#[tokio::test]
async fn a_stale_answer_from_a_host_ahead_of_the_store_is_not_a_delivery() {
    let w = world().await;
    w.host.0.delay_next_ms.store(600, Ordering::SeqCst);
    let (app, op) = (w.app.clone(), w.operator.clone());
    let write = tokio::spawn(async move {
        call(
            &app,
            "PUT",
            "/v1/admin/flags/trial",
            Some(&op),
            Some(json!({"enabled": true})),
        )
        .await
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while w.host.count("PUT", "/host/v1/flags") == 0 {
        assert!(Instant::now() < deadline, "the push never reached the host");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    w.host.seed("host", 100, json!({"trial": false}));
    let (status, got) = write.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["pushed"], false, "{got}");
    assert_eq!(w.host.decided("host"), [(1, 409)]);
    assert_eq!(
        wheel_api::flags::divergence(&w.state.db, wheel_api::flags::HOST_TARGET)
            .await
            .unwrap(),
        Some(100)
    );
}

/// The generation the store records as acknowledged for a layer.
async fn pushed_generation(state: &AppState, target: &str) -> i64 {
    let (g,): (i64,) = wheel_api::db_fetch_one!(
        &state.db,
        "SELECT pushed_generation FROM flag_layers WHERE target = $1",
        target
    )
    .unwrap();
    g
}

/// Test 1, one process: a write's own push and a background retry of the same layer race. The
/// retry carries the older generation and is held at the host until the write's newer push has
/// landed. The host ends on the newer layer, and the store never marks the older as delivered.
#[tokio::test]
async fn a_writes_push_and_a_background_retry_of_one_layer_race_in_one_process() {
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
    assert_eq!(
        (status, got["pushed"].clone()),
        (StatusCode::OK, json!(false))
    );
    settle(&w.host).await;
    w.host.0.fail_flags.store(false, Ordering::SeqCst);
    w.host.take();

    w.host.0.delay_next_ms.store(800, Ordering::SeqCst);
    let state = w.state.clone();
    let retry = tokio::spawn(async move { wheel_api::flags::sync_all(&state).await });
    let deadline = Instant::now() + Duration::from_secs(5);
    while w.host.count("PUT", "/host/v1/flags") == 0 {
        assert!(
            Instant::now() < deadline,
            "the retry never reached the host"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(pushed_generation(&w.state, "host").await, 0);

    let (status, got) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/kill_switch",
        op,
        Some(json!({"enabled": false})),
    )
    .await;
    assert_eq!(
        (status, got["pushed"].clone()),
        (StatusCode::OK, json!(true)),
        "{got}"
    );
    assert_eq!(
        pushed_generation(&w.state, "host").await,
        2,
        "the write's own echo"
    );
    retry.await.unwrap();
    settle(&w.host).await;

    assert_eq!(w.host.decided("host"), [(2, 200), (1, 409)]);
    assert_eq!(
        w.host.holds("host"),
        Some((2, json!({"kill_switch": false, "trial": true})))
    );
    assert_eq!(
        pushed_generation(&w.state, "host").await,
        2,
        "never back to the older one"
    );
    assert!(!wheel_api::flags::is_pending(&w.state.db, "host")
        .await
        .unwrap());
}

/// A write is reported `pushed: true` only when the host's 200 echoes its generation or a newer
/// one. A 200 that echoes an older generation, none, or a non-number is not a delivery, and the
/// response says `pushed: false`. (A later honest read of the host may still find the layer there
/// and record it; that is the host's state, not this answer.)
#[tokio::test]
async fn pushed_is_true_only_on_an_echo_of_the_generation_sent_or_newer() {
    let w = world().await;
    let op = Some(w.operator.as_str());
    for (round, misecho) in [
        json!({"generation": 0}),
        json!({}),
        json!({"generation": "1"}),
    ]
    .into_iter()
    .enumerate()
    {
        *w.host.0.misecho.lock().unwrap() = Some(misecho);
        let (status, got) = call(
            &w.app,
            "PUT",
            "/v1/admin/flags/trial",
            op,
            Some(json!({"enabled": round % 2 == 0})),
        )
        .await;
        settle(&w.host).await;
        *w.host.0.misecho.lock().unwrap() = None;
        assert_eq!(status, StatusCode::OK, "{got}");
        assert_eq!(got["pushed"], false, "round {round}: {got}");
    }
    // An honest echo: the same layer is now delivered, at its latest generation.
    let (status, got) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/kill_switch",
        op,
        Some(json!({"enabled": false})),
    )
    .await;
    assert_eq!(
        (status, got["pushed"].clone()),
        (StatusCode::OK, json!(true)),
        "{got}"
    );
    assert_eq!(pushed_generation(&w.state, "host").await, 4);
}

/// Plan tests 4 and 11 (adversary A1): a store restored with its counter behind the host takes a
/// write before any sync,
/// so the write reissues a generation the host already holds, for other contents. Same number,
/// different layer: that is a restore, surfaced as diverged, never recorded as delivered. Also N2:
/// keeping the host's copy is refused once the host no longer holds the copy that was shown.
#[tokio::test]
async fn a_reissued_generation_with_other_contents_is_a_restore_not_a_delivery() {
    let w = world().await;
    let op = Some(w.operator.as_str());
    // The host holds generation 1 from a write this (restored) store no longer has.
    w.host.seed("host", 1, json!({"trial": false}));

    let (status, got) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/trial",
        op,
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["pushed"], false, "{got}");
    settle(&w.host).await;
    assert!(w.host.decided("host").is_empty(), "a push reached the host");
    assert_eq!(
        w.host.holds("host"),
        Some((1, json!({"trial": false}))),
        "nothing pushed over it"
    );
    assert_eq!(
        wheel_api::flags::divergence(&w.state.db, wheel_api::flags::HOST_TARGET)
            .await
            .unwrap(),
        Some(1)
    );
    let (_, list) = call(&w.app, "GET", "/v1/admin/flags", op, None).await;
    assert_eq!(list["pending_push"], false);
    let restore = &find(&list, "trial")["history"][0];
    assert_eq!(
        (
            restore["actor"].clone(),
            restore["from"].clone(),
            restore["to"].clone()
        ),
        (json!("system:restore"), json!(false), json!(true))
    );

    // The host loses the layer before anyone decides: what was shown is gone.
    w.host.0.held.lock().unwrap().remove("host");
    let (_, list) = call(&w.app, "GET", "/v1/admin/flags", op, None).await;
    assert_eq!(
        list["diverged"],
        json!({"host_generation": 1, "host_settings": null, "host_copy_changed": true})
    );
    let (status, got) = call(
        &w.app,
        "POST",
        "/v1/admin/flags/resolve",
        op,
        Some(json!({"keep": "host"})),
    )
    .await;
    assert_eq!(
        (status, got["error"]["code"].clone()),
        (StatusCode::CONFLICT, json!("host_copy_changed"))
    );
    let (status, got) = call(
        &w.app,
        "POST",
        "/v1/admin/flags/resolve",
        op,
        Some(json!({"keep": "stored"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["pushed"], true, "{got}");
    let (generation, layer) = w.host.holds("host").unwrap();
    assert!(generation > 1, "{generation}");
    assert_eq!(layer, json!({"trial": true}));
}

/// A host that lost a layer it had acknowledged (a rebuilt volume) gets it again from the next
/// reconcile, though the store already counts it delivered.
#[tokio::test]
async fn a_host_that_lost_an_acknowledged_layer_is_sent_it_again() {
    let w = world().await;
    let (status, got) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/trial",
        Some(&w.operator),
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(
        (status, got["pushed"].clone()),
        (StatusCode::OK, json!(true))
    );
    settle(&w.host).await;
    w.host.0.held.lock().unwrap().remove("host");

    wheel_api::flags::sync_all(&w.state).await;
    assert_eq!(w.host.holds("host"), Some((1, json!({"trial": true}))));
    assert_eq!(pushed_generation(&w.state, "host").await, 1);
}

/// Plan test 10: keeping the host's adopts each value only through the write checks. Env-locked
/// values (this API's lock and the host's) are never adopted; an `off`-stage flag turned on is
/// adopted only with `confirm_experimental`. Every drop is audited under the person resolving.
#[tokio::test]
async fn keeping_the_hosts_settings_adopts_only_what_a_write_could_set() {
    let w = world().await;
    let op = Some(w.operator.as_str());
    w.host
        .0
        .env_locked
        .lock()
        .unwrap()
        .push("host_locked".into());
    let host = json!({"api_restart": true, "dark": true, "host_locked": true, "pinned": true});
    w.host.seed("host", 5, host.clone());
    wheel_api::flags::sync_all(&w.state).await;

    let (status, got) = call(
        &w.app,
        "POST",
        "/v1/admin/flags/resolve",
        op,
        Some(json!({"keep": "host"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    let dropped: Vec<(String, String)> = got["dropped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| {
            (
                d["flag"].as_str().unwrap().into(),
                d["reason"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(
        dropped,
        [
            ("dark".to_string(), "experimental_unconfirmed".to_string()),
            ("host_locked".to_string(), "env_locked".to_string()),
            ("pinned".to_string(), "env_locked".to_string()),
        ]
    );
    assert_eq!(
        wheel_api::flags::load_host(&w.state.db).await.unwrap(),
        std::collections::BTreeMap::from([("api_restart".to_string(), true)])
    );
    let (generation, layer) = w.host.holds("host").unwrap();
    assert!(generation > 5, "{generation}");
    assert_eq!(layer, json!({"api_restart": true}));
    let (_, list) = call(&w.app, "GET", "/v1/admin/flags", op, None).await;
    for name in ["dark", "host_locked", "pinned"] {
        let row = &find(&list, name)["history"][0];
        assert_eq!(
            (row["actor"].clone(), row["from"].clone(), row["to"].clone()),
            (json!(w.operator_id), json!(true), Value::Null),
            "{name}"
        );
    }

    // With the confirmation, the experimental value is adopted; the locked ones still are not.
    w.host.seed("host", generation + 10, host);
    wheel_api::flags::sync_all(&w.state).await;
    let (status, got) = call(
        &w.app,
        "POST",
        "/v1/admin/flags/resolve",
        op,
        Some(json!({"keep": "host", "confirm_experimental": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["dropped"].as_array().unwrap().len(), 2, "{got}");
    assert_eq!(
        wheel_api::flags::load_host(&w.state.db).await.unwrap(),
        std::collections::BTreeMap::from([
            ("api_restart".to_string(), true),
            ("dark".to_string(), true)
        ])
    );

    // A project route has no experimental confirmation to give.
    let p = &w.project;
    let (status, _) = call(
        &w.app,
        "POST",
        &format!("/v1/projects/{p}/flags/resolve"),
        Some(&w.owner),
        Some(json!({"keep": "host", "confirm_experimental": true})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// Plan §2.4a: the API's counter stops at 2^53. A write past it is a 500 and changes nothing; it
/// never wraps to a generation the host would take as old.
#[tokio::test]
async fn the_generation_counter_refuses_to_pass_its_bound() {
    let w = world().await;
    wheel_api::db_execute!(
        &w.state.db,
        "UPDATE flag_counter SET value = 9007199254740992"
    )
    .unwrap();
    let (status, _) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/trial",
        Some(&w.operator),
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(wheel_api::flags::load_host(&w.state.db)
        .await
        .unwrap()
        .is_empty());
    let (value,): (i64,) =
        wheel_api::db_fetch_one!(&w.state.db, "SELECT value FROM flag_counter").unwrap();
    assert_eq!(value, 9007199254740992);
    assert!(w.host.decided("host").is_empty());
}

/// QA (F4 8208f22): two pushes of one layer whose answers come back in the opposite order. The host
/// applies generation N and holds its answer; N+1 is applied and acknowledged; then N's honest
/// "applied N" arrives. The acknowledged mark must stay at N+1. The host is unreachable from then
/// on, so nothing can read it again and quietly repair a mark the late answer moved back.
#[tokio::test]
async fn a_late_answer_for_an_older_push_never_moves_the_acknowledged_mark_back() {
    let w = world().await;
    settle(&w.host).await;
    let before = w.host.decided("host").len();
    w.host.0.delay_answer_next_ms.store(800, Ordering::SeqCst);
    w.host
        .0
        .fail_after_late_answer
        .store(true, Ordering::SeqCst);
    let (app, token) = (w.app.clone(), w.operator.clone());
    let older = tokio::spawn(async move {
        call(
            &app,
            "PUT",
            "/v1/admin/flags/kill_switch",
            Some(&token),
            Some(json!({"enabled": false})),
        )
        .await
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while w.host.decided("host").len() == before {
        assert!(
            Instant::now() < deadline,
            "the first push never reached the host"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let (status, newer) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/kill_switch",
        Some(&w.operator),
        Some(json!({"enabled": null})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{newer}");
    assert_eq!(newer["pushed"], true, "{newer}");
    let acknowledged = pushed_generation(&w.state, "host").await;
    let (status, _) = older.await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert!(
        w.host.0.fail_flags.load(Ordering::SeqCst),
        "the late answer was never sent"
    );

    assert_eq!(
        pushed_generation(&w.state, "host").await,
        acknowledged,
        "the late answer moved the acknowledged mark back"
    );
    assert!(
        !wheel_api::flags::is_pending(&w.state.db, wheel_api::flags::HOST_TARGET)
            .await
            .unwrap()
    );
    let (_, list) = call(&w.app, "GET", "/v1/admin/flags", Some(&w.operator), None).await;
    assert_eq!(list["pending_push"], false, "{list}");
    w.host.0.fail_flags.store(false, Ordering::SeqCst);
}

/// QA (F4 36def7f): a resend is settled only by an answer at or past the acknowledged mark. The
/// host acknowledges N+1 and then loses the layer, so the layer is marked for a resend. A late
/// answer for the older N must not settle it: it says nothing about whether the host holds the
/// layer now. The host fails every flag call from the loss on, so nothing else can settle it.
#[tokio::test]
async fn a_late_answer_for_an_older_push_does_not_settle_a_resend() {
    let w = world().await;
    settle(&w.host).await;
    let before = w.host.decided("host").len();
    w.host.0.delay_answer_next_ms.store(800, Ordering::SeqCst);
    w.host
        .0
        .fail_after_late_answer
        .store(true, Ordering::SeqCst);
    let (app, token) = (w.app.clone(), w.operator.clone());
    let older = tokio::spawn(async move {
        call(
            &app,
            "PUT",
            "/v1/admin/flags/kill_switch",
            Some(&token),
            Some(json!({"enabled": false})),
        )
        .await
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while w.host.decided("host").len() == before {
        assert!(
            Instant::now() < deadline,
            "the first push never reached the host"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (status, newer) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/kill_switch",
        Some(&w.operator),
        Some(json!({"enabled": null})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{newer}");
    assert_eq!(newer["pushed"], true, "{newer}");
    let acknowledged = pushed_generation(&w.state, "host").await;

    // The host loses the layer and stops answering flag calls, so no re-send can land and settle
    // it; a view said so before the older answer, already decided, comes back.
    w.host.0.held.lock().unwrap().remove("host");
    w.host.0.fail_flags.store(true, Ordering::SeqCst);
    wheel_api::db_execute!(
        &w.state.db,
        "UPDATE flag_layers SET resend = $2 WHERE target = $1",
        "host",
        true
    )
    .unwrap();

    let (status, _) = older.await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert!(
        w.host.0.fail_flags.load(Ordering::SeqCst),
        "the late answer was never sent"
    );
    assert!(
        resend(&w.state, "host").await,
        "the late answer settled the resend"
    );
    assert_eq!(pushed_generation(&w.state, "host").await, acknowledged);
    let (_, list) = call(&w.app, "GET", "/v1/admin/flags", Some(&w.operator), None).await;
    assert_eq!(list["pending_push"], true, "{list}");

    // Once the host answers again, the next reconcile sends the layer and settles it.
    w.host.0.fail_flags.store(false, Ordering::SeqCst);
    wheel_api::flags::sync_all(&w.state).await;
    assert!(!resend(&w.state, "host").await);
    assert_eq!(
        w.host.holds("host").map(|(g, _)| g),
        Some(acknowledged),
        "the host holds the acknowledged layer again"
    );
    let (_, list) = call(&w.app, "GET", "/v1/admin/flags", Some(&w.operator), None).await;
    assert_eq!(list["pending_push"], false, "{list}");
}

/// The other half: a view never settles a resend, so a host that does hold the layer must get a push
/// whose answer settles it, rather than the layer reading as pending forever.
#[tokio::test]
async fn a_resend_against_a_host_that_holds_the_layer_settles_by_a_push() {
    let w = world().await;
    let (status, got) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/trial",
        Some(&w.operator),
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(
        (status, got["pushed"].clone()),
        (StatusCode::OK, json!(true))
    );
    settle(&w.host).await;
    wheel_api::db_execute!(
        &w.state.db,
        "UPDATE flag_layers SET resend = $2 WHERE target = $1",
        "host",
        true
    )
    .unwrap();
    let pushes = w.host.decided("host").len();

    wheel_api::flags::sync_all(&w.state).await;
    assert!(!resend(&w.state, "host").await, "the resend never settled");
    assert_eq!(
        w.host.decided("host").len(),
        pushes + 1,
        "settled by a push, not by the view"
    );
}

async fn resend(state: &AppState, target: &str) -> bool {
    let (r,): (bool,) = wheel_api::db_fetch_one!(
        &state.db,
        "SELECT resend FROM flag_layers WHERE target = $1",
        target
    )
    .unwrap();
    r
}

/// Keeping the host's copy writes what it adopts: a host-wide flag the host no longer holds is
/// cleared from the store, and a project's opt-in the host holds is set in it.
#[tokio::test]
async fn keeping_the_hosts_settings_clears_and_sets_what_it_adopts() {
    let w = world().await;
    let op = Some(w.operator.as_str());
    let (status, _) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/api_restart",
        op,
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    settle(&w.host).await;
    w.host.seed("host", 500, json!({}));
    wheel_api::flags::sync_all(&w.state).await;
    let (status, got) = call(
        &w.app,
        "POST",
        "/v1/admin/flags/resolve",
        op,
        Some(json!({"keep": "host"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert!(
        wheel_api::flags::load_host(&w.state.db)
            .await
            .unwrap()
            .is_empty(),
        "the host's cleared setting was not adopted"
    );

    let p = w.project.clone();
    let id: uuid::Uuid = p.parse().unwrap();
    settle(&w.host).await;
    w.host.seed(&p, 600, json!({"web_new": true}));
    wheel_api::flags::sync_all(&w.state).await;
    let (status, got) = call(
        &w.app,
        "POST",
        &format!("/v1/projects/{p}/flags/resolve"),
        Some(&w.owner),
        Some(json!({"keep": "host"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["dropped"], json!([]), "{got}");
    assert_eq!(
        wheel_api::flags::load_project(&w.state.db, &id)
            .await
            .unwrap(),
        std::collections::BTreeMap::from([("web_new".to_string(), true)])
    );
    let (generation, layer) = w.host.holds(&p).unwrap();
    assert!(generation > 600, "{generation}");
    assert_eq!(layer, json!({"web_new": true}));
}

/// Starting a project re-provisions its host record and sends its flag layer back, so a host that
/// rebuilt the record (and lost the layer) has it again before the engine starts.
#[tokio::test]
async fn starting_a_project_sends_its_flag_layer_again() {
    let w = world().await;
    let p = w.project.clone();
    let (status, got) = call(
        &w.app,
        "PUT",
        &format!("/v1/projects/{p}/flags/trial"),
        Some(&w.owner),
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    settle(&w.host).await;
    let (generation, _) = w.host.holds(&p).expect("the opt-in was pushed");
    w.host.0.held.lock().unwrap().remove(&p);

    let (status, got) = call(
        &w.app,
        "POST",
        &format!("/v1/projects/{p}/start"),
        Some(&w.owner),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(
        w.host.holds(&p),
        Some((generation, json!({"trial": true}))),
        "the start did not send the layer back"
    );
}

/// QA (F4): a host that lost a layer it had acknowledged, and then can't take the resend. The layer
/// must read as pending (not delivered) without the acknowledged mark moving back, and the next
/// reconcile must resend it. (With a real host a reconcile never runs without a view: a failed read
/// aborts it, so "retry without a view" only arises with no host at all.)
#[tokio::test]
async fn a_layer_the_host_lost_stays_pending_until_a_resend_lands() {
    let w = world().await;
    let op = Some(w.operator.as_str());
    let (status, got) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/kill_switch",
        op,
        Some(json!({"enabled": false})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    settle(&w.host).await;
    let acknowledged = pushed_generation(&w.state, "host").await;
    assert_eq!(
        w.host.holds("host"),
        Some((acknowledged, json!({"kill_switch": false})))
    );

    w.host.0.held.lock().unwrap().remove("host");
    w.host.0.fail_flag_puts.store(true, Ordering::SeqCst);
    wheel_api::flags::sync_all(&w.state).await;
    assert!(
        wheel_api::flags::is_pending(&w.state.db, wheel_api::flags::HOST_TARGET)
            .await
            .unwrap(),
        "a layer the host lost read as delivered"
    );
    let (_, list) = call(&w.app, "GET", "/v1/admin/flags", op, None).await;
    assert_eq!(list["pending_push"], true, "{list}");
    assert_eq!(
        pushed_generation(&w.state, "host").await,
        acknowledged,
        "the acknowledged mark moved back"
    );

    w.host.0.fail_flag_puts.store(false, Ordering::SeqCst);
    wheel_api::flags::sync_all(&w.state).await;
    assert_eq!(
        w.host.holds("host"),
        Some((acknowledged, json!({"kill_switch": false}))),
        "the next reconcile did not resend the lost layer"
    );
    assert!(
        !wheel_api::flags::is_pending(&w.state.db, wheel_api::flags::HOST_TARGET)
            .await
            .unwrap()
    );
}

/// QA (F4 36def7f): the likelier loss is a host with no record of the project at all (a rebuilt
/// host.db), not one holding an older generation of its layer. A host that knows a project answers a
/// layer it never received as generation 0; one that lost the project leaves it out of its view.
/// Same rule: pending until a push is acknowledged, after the project is provisioned again, and the
/// acknowledged mark never moved back.
#[tokio::test]
async fn a_project_layer_the_host_has_no_record_of_stays_pending_until_a_resend_lands() {
    let w = world().await;
    let p = w.project.clone();
    let (status, got) = call(
        &w.app,
        "PUT",
        &format!("/v1/projects/{p}/flags/trial"),
        Some(&w.owner),
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    settle(&w.host).await;
    let acknowledged = pushed_generation(&w.state, &p).await;
    assert_eq!(
        w.host.holds(&p),
        Some((acknowledged, json!({"trial": true})))
    );

    w.host.0.held.lock().unwrap().remove(&p);
    w.host.0.projects.lock().unwrap().remove(&p);
    wheel_api::flags::sync_all(&w.state).await;
    assert!(
        wheel_api::flags::is_pending(&w.state.db, &p).await.unwrap(),
        "a layer the host has no record of read as delivered"
    );
    assert_eq!(pushed_generation(&w.state, &p).await, acknowledged);

    w.host.0.projects.lock().unwrap().insert(p.clone());
    wheel_api::flags::sync_all(&w.state).await;
    assert_eq!(
        w.host.holds(&p),
        Some((acknowledged, json!({"trial": true}))),
        "the next reconcile did not resend it"
    );
    assert!(!wheel_api::flags::is_pending(&w.state.db, &p).await.unwrap());
}

/// Adversary (Low on ecbb55b): keep=host decides the host's env lock from resolve's own read of the
/// host. A second read that fails must not turn a host-locked value into an adoptable one.
#[tokio::test]
async fn keeping_the_hosts_settings_uses_the_lock_it_read_not_a_second_ask() {
    let w = world().await;
    let op = Some(w.operator.as_str());
    w.host
        .0
        .env_locked
        .lock()
        .unwrap()
        .push("host_locked".into());
    w.host.seed("host", 5, json!({"host_locked": true}));
    wheel_api::flags::sync_all(&w.state).await;
    settle(&w.host).await;

    *w.host.0.reads_left.lock().unwrap() = Some(1);
    let (status, got) = call(
        &w.app,
        "POST",
        "/v1/admin/flags/resolve",
        op,
        Some(json!({"keep": "host"})),
    )
    .await;
    *w.host.0.reads_left.lock().unwrap() = None;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(
        got["dropped"],
        json!([{"flag": "host_locked", "reason": "env_locked"}]),
        "{got}"
    );
    assert!(
        wheel_api::flags::load_host(&w.state.db)
            .await
            .unwrap()
            .is_empty(),
        "a host-locked value was adopted"
    );
}

/// Adversary, after task 32 E1: on a hosted deployment an operator API token can READ host flags
/// but never WRITE them (set, resolve, apply), because operator tokens end up in board vaults. The
/// same operator signed in interactively still can. wheeld's token-only owner keeps its token.
#[tokio::test]
async fn host_flag_writes_take_an_operator_session_never_an_operator_api_token() {
    let w = world().await;
    let (status, minted) = call(
        &w.app,
        "POST",
        "/v1/auth/tokens",
        Some(&w.operator),
        Some(json!({"name": "automation"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{minted}");
    let token = minted["token"].as_str().unwrap().to_string();

    let (status, _) = call(&w.app, "GET", "/v1/admin/flags", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK, "reads stay token-capable");
    let writes = [
        ("PUT", "/v1/admin/flags/trial", json!({"enabled": true})),
        ("POST", "/v1/admin/flags/resolve", json!({"keep": "stored"})),
        ("POST", "/v1/admin/flags/apply", json!({})),
    ];
    for (method, uri, body) in &writes {
        let (status, got) = call(&w.app, method, uri, Some(&token), Some(body.clone())).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}: {got}");
    }
    assert!(
        wheel_api::flags::load_host(&w.state.db)
            .await
            .unwrap()
            .is_empty(),
        "a refused token wrote a flag"
    );
    assert_eq!(w.host.count("POST", "/host/v1/flags/apply"), 0);

    let (status, got) = call(
        &w.app,
        "PUT",
        "/v1/admin/flags/trial",
        Some(&w.operator),
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the operator's session writes: {got}"
    );

    let url = store();
    let (host_url, _host) = recording_host().await;
    let (app, state) = replica(&url, &host_url, None, Duration::from_secs(1)).await;
    let owner =
        wheel_api::auth::api_token::bootstrap_owner(&state.db, "op@example.test", "operator")
            .await
            .unwrap()
            .expect("an empty store bootstraps");
    let (status, got) = call(
        &app,
        "PUT",
        "/v1/admin/flags/trial",
        Some(&owner.token),
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "wheeld's owner has only a token: {got}"
    );
}
