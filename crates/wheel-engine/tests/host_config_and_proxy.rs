// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Host configuration validation, and the proxy's credential swap.
//!
//! The proxy test is the important one. The host sits between two different trust domains: the API
//! authenticates to it with `WHEEL_HOST_SECRET`, and it authenticates to each engine with that
//! project's own secret. Leaking the former downstream would hand any tenant's engine the key to
//! every other tenant's sandbox, so the swap is a security boundary, not plumbing.

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::get;
use axum::Router;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;
use wheel_engine::host::config::{Backend, Config};
use wheel_engine::host::sandbox::{Sandbox, Secrets, Status};
use wheel_engine::host::{build_router, store::Store, HostState};

const HOST_SECRET: &str = "host-secret-at-least-16-chars";
const ENGINE_SECRET: &str = "engine-secret-for-this-project";

// ---------------------------------------------------------------- config

/// Environment variables are process-global, so every case runs in one test, in sequence.
#[test]
fn config_validation() {
    fn base() {
        std::env::set_var("WHEEL_HOST_SECRET", HOST_SECRET);
        std::env::remove_var("SANDBOX_BACKEND");
        std::env::remove_var("WHEEL_ENV");
        std::env::remove_var("ENGINE_BASE_URL");
        std::env::remove_var("RAILWAY_PUBLIC_DOMAIN");
        std::env::remove_var("ALLOW_PUBLIC_DOMAIN");
    }

    base();
    let cfg = Config::from_env().expect("defaults should load");
    assert_eq!(
        cfg.backend,
        Backend::Docker,
        "docker is the default backend"
    );
    assert_eq!(cfg.engine_port, 7000);

    // The bearer is the only thing between this port and every tenant's sandbox.
    base();
    std::env::set_var("WHEEL_HOST_SECRET", "short");
    assert!(
        Config::from_env().is_err(),
        "a short host secret must be refused, not accepted with a warning"
    );

    base();
    std::env::remove_var("WHEEL_HOST_SECRET");
    assert!(
        Config::from_env().is_err(),
        "a missing host secret must refuse to boot"
    );

    base();
    std::env::set_var("SANDBOX_BACKEND", "process");
    assert_eq!(Config::from_env().unwrap().backend, Backend::Process);

    // The engine's disk limits pass through only when set, and only as byte counts.
    base();
    assert!(Config::from_env().unwrap().engine_disk_env.is_empty());
    std::env::set_var("WHEEL_DATA_MIN_FREE_BYTES", " 1048576 ");
    assert_eq!(
        Config::from_env().unwrap().engine_disk_env,
        vec![("WHEEL_DATA_MIN_FREE_BYTES", "1048576".to_string())]
    );
    std::env::set_var("WHEEL_DATA_MIN_FREE_BYTES", "1G");
    let refusal = Config::from_env().err().unwrap().to_string();
    assert!(refusal.contains("WHEEL_DATA_MIN_FREE_BYTES"), "{refusal}");
    std::env::remove_var("WHEEL_DATA_MIN_FREE_BYTES");

    // A range that holds only one project's block is a mistake, and the refusal names both ends.
    base();
    std::env::set_var("SANDBOX_BACKEND", "process");
    std::env::set_var("UID_RANGE_END", "20064");
    let refusal = Config::from_env().err().unwrap().to_string();
    for name in ["UID_RANGE_END", "UID_RANGE_START", "20064"] {
        assert!(refusal.contains(name), "{refusal}");
    }
    std::env::set_var("UID_RANGE_END", "20065");
    assert_eq!(Config::from_env().unwrap().uid_range_end, 20_065);
    // The boot self-probe's block sits just under the 31-bit limit and no range may reach it
    // (adversary P1).
    let probe = wheel_engine::host::config::PROBE_BLOCK_BASE;
    for reaching in ["2147483648", "2147483647", &(probe + 1).to_string()] {
        std::env::set_var("UID_RANGE_END", reaching);
        let refusal = Config::from_env().err().unwrap().to_string();
        assert!(
            refusal.contains(&format!("UID_RANGE_END ({reaching})"))
                && refusal.contains("self-probe"),
            "{refusal}"
        );
    }
    std::env::set_var("UID_RANGE_END", probe.to_string());
    assert_eq!(Config::from_env().unwrap().uid_range_end, probe);
    std::env::remove_var("UID_RANGE_END");
    assert_eq!(Config::from_env().unwrap().uid_range_end, 1 << 30);

    // The block layout and the engine's seccomp filter are both 64 uids.
    base();
    std::env::set_var("SANDBOX_BACKEND", "process");
    std::env::set_var("UID_STRIDE", "128");
    let refusal = Config::from_env().err().unwrap().to_string();
    assert!(refusal.contains("UID_STRIDE (128) must be 64"), "{refusal}");
    std::env::set_var("UID_STRIDE", "64");
    assert_eq!(Config::from_env().unwrap().uid_stride, 64);
    std::env::remove_var("UID_STRIDE");

    base();
    std::env::set_var("SANDBOX_BACKEND", "nonsense");
    assert!(
        Config::from_env().is_err(),
        "an unknown backend must refuse to boot"
    );

    // `external` performs no isolation at all, so it is dev-only by construction.
    base();
    std::env::set_var("SANDBOX_BACKEND", "external");
    assert!(
        Config::from_env().is_err(),
        "external backend outside dev would be a sandbox that is not a sandbox"
    );

    base();
    std::env::set_var("SANDBOX_BACKEND", "external");
    std::env::set_var("WHEEL_ENV", "dev");
    assert_eq!(Config::from_env().unwrap().backend, Backend::External);

    // The host must never be internet-reachable (§5b): it fronts every tenant's engine behind a
    // single bearer. Not hypothetical — a bare `railway domain` with this service linked attached
    // one by accident and nothing noticed. Refusing to boot turns a silent exposure into an
    // obvious outage, which is the right trade here.
    base();
    std::env::set_var(
        "RAILWAY_PUBLIC_DOMAIN",
        "wheel-host-production.up.railway.app",
    );
    assert!(
        Config::from_env().is_err(),
        "a public domain on the sandbox supervisor must stop the process, not be logged"
    );

    // Deliberate exposure stays possible, but only as an explicit act.
    base();
    std::env::set_var(
        "RAILWAY_PUBLIC_DOMAIN",
        "wheel-host-production.up.railway.app",
    );
    std::env::set_var("ALLOW_PUBLIC_DOMAIN", "1");
    assert!(
        Config::from_env().is_err(),
        "a public host with a short secret has nothing left between it and the internet"
    );
    std::env::set_var(
        "WHEEL_HOST_SECRET",
        "0123456789abcdef0123456789abcdef0123456789abcdef",
    );
    assert!(Config::from_env().is_ok());

    // An empty value is Railway saying "no domain", not a domain named "".
    base();
    std::env::set_var("RAILWAY_PUBLIC_DOMAIN", "");
    assert!(Config::from_env().is_ok());

    base();
    let cfg = Config::from_env().unwrap();
    let id = Uuid::new_v4();
    assert_eq!(cfg.container_name(&id), format!("wheel-p-{id}"));
    assert_eq!(cfg.volume_name(&id), format!("wheel-p-{id}-data"));
    assert!(cfg.engine_url(&id).ends_with(":7000"));
}

// ---------------------------------------------------------------- proxy

/// A sandbox that reports an engine living at a URL we control.
struct PointedSandbox(String);

#[async_trait::async_trait]
impl Sandbox for PointedSandbox {
    async fn provision(&self, _: &Uuid, _: &Secrets) -> anyhow::Result<()> {
        Ok(())
    }
    async fn start(&self, _: &Uuid, _: &Secrets) -> anyhow::Result<()> {
        Ok(())
    }
    async fn stop(&self, _: &Uuid) -> anyhow::Result<()> {
        Ok(())
    }
    async fn restart(&self, _: &Uuid, _: &Secrets) -> anyhow::Result<()> {
        Ok(())
    }
    async fn destroy(&self, _: &Uuid) -> anyhow::Result<()> {
        Ok(())
    }
    async fn status(&self, _: &Uuid) -> anyhow::Result<Status> {
        Ok(Status::Running)
    }
    fn engine_base(&self, _: &Uuid) -> String {
        self.0.clone()
    }
}

#[derive(Clone, Default)]
struct Seen {
    auth: Arc<Mutex<Option<String>>>,
    path: Arc<Mutex<Option<String>>>,
}

/// A stand-in engine that records what the host sent it.
async fn mock_engine() -> (String, Seen) {
    let seen = Seen::default();
    let app = Router::new()
        .route(
            "/{*rest}",
            get(
                |State(s): State<Seen>, headers: HeaderMap, uri: axum::http::Uri| async move {
                    *s.auth.lock().unwrap() = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    *s.path.lock().unwrap() = Some(uri.path().to_string());
                    axum::Json(serde_json::json!({"nodes": []}))
                },
            ),
        )
        .with_state(seen.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), seen)
}

fn cfg() -> Config {
    Config {
        bind_addr: "127.0.0.1:0".into(),
        secret: HOST_SECRET.into(),
        backend: Backend::Docker,
        data_dir: "/tmp".into(),
        engine_image: "wheel-engine:stub".into(),
        docker_network: "wheel".into(),
        engine_port: 7000,
        memory_bytes: 1 << 30,
        nano_cpus: 1_000_000_000,
        pids_limit: 512,
        start_timeout_secs: 30,
        uid_range_start: 20_000,
        uid_stride: 64,
        uid_range_end: 60_000,
        run_dir: "/tmp/wheel-run-test".into(),
        rlimit_nproc: 4096,
        rlimit_address_space_bytes: None,
        rlimit_fsize_bytes: 8 * 1024 * 1024 * 1024,
        rlimit_nofile: 16384,
        rlimit_cpu_secs: None,
        reap_grace_secs: 1,
        disk_floor_mb: 1,
        reconcile_concurrency: 8,
        engine_base_url: "http://127.0.0.1:1".into(),
        oauth_allowed_projects: Vec::new(),
        engine_disk_env: Vec::new(),
        script_exec: Default::default(),
        scratch_dir: std::env::temp_dir()
            .join(format!("wheel-scratch-test-{}", uuid::Uuid::new_v4()))
            .display()
            .to_string(),
    }
}

async fn harness(engine_base: String) -> (Router, Uuid) {
    harness_limited(
        engine_base,
        wheel_engine::host::auth_limit::AuthLimiter::new(30),
    )
    .await
}

async fn harness_limited(
    engine_base: String,
    limiter: wheel_engine::host::auth_limit::AuthLimiter,
) -> (Router, Uuid) {
    let path = std::env::temp_dir().join(format!("wheel-host-proxy-{}.db", Uuid::new_v4()));
    let store = Arc::new(Store::open(path.to_str().unwrap()).unwrap());
    let id = Uuid::new_v4();
    store.upsert(&id, ENGINE_SECRET, "vault-key").await.unwrap();

    let state = HostState {
        cfg: cfg(),
        sandbox: Arc::new(PointedSandbox(engine_base)),
        store,
        http: reqwest::Client::new(),
        auth_limiter: std::sync::Arc::new(limiter),
        ready: wheel_engine::host::Readiness::serving_from_start(),
    };
    (build_router(state), id)
}

async fn send(app: &Router, path: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method("GET")
        .uri(path)
        .header("authorization", format!("Bearer {HOST_SECRET}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

#[tokio::test]
async fn proxy_swaps_the_host_bearer_for_the_project_engine_secret() {
    let (engine, seen) = mock_engine().await;
    let (app, id) = harness(engine).await;

    let (status, body) = send(&app, &format!("/host/v1/projects/{id}/engine/v1/board")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");

    let auth = seen
        .auth
        .lock()
        .unwrap()
        .clone()
        .expect("engine saw no authorization header");
    assert_eq!(auth, format!("Bearer {ENGINE_SECRET}"));
    assert!(
        !auth.contains(HOST_SECRET),
        "the API's host secret must never be forwarded to a tenant's engine"
    );
}

#[tokio::test]
async fn engine_path_is_forwarded_verbatim() {
    // Re-prefixing `v1/` here once produced /v1/v1/board and a 404 from the engine.
    let (engine, seen) = mock_engine().await;
    let (app, id) = harness(engine).await;
    send(&app, &format!("/host/v1/projects/{id}/engine/v1/board")).await;
    assert_eq!(seen.path.lock().unwrap().clone().unwrap(), "/v1/board");
}

#[tokio::test]
async fn ingress_is_forwarded_under_the_ingress_prefix() {
    let (engine, seen) = mock_engine().await;
    let (app, id) = harness(engine).await;
    send(&app, &format!("/host/v1/projects/{id}/ingress/hook/abc")).await;
    assert_eq!(
        seen.path.lock().unwrap().clone().unwrap(),
        "/ingress/hook/abc"
    );
}

#[tokio::test]
async fn proxying_an_unknown_project_is_an_enveloped_404() {
    let (engine, _) = mock_engine().await;
    let (app, _) = harness(engine).await;
    let (status, body) = send(
        &app,
        &format!("/host/v1/projects/{}/engine/v1/board", Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let v: serde_json::Value = serde_json::from_str(&body).expect("body should be JSON");
    assert_eq!(v["error"]["code"], "not_found");
}

#[tokio::test]
async fn an_unreachable_engine_is_an_enveloped_502() {
    // Port 1 refuses immediately, standing in for an engine that has died.
    let (app, id) = harness("http://127.0.0.1:1".into()).await;
    let (status, body) = send(&app, &format!("/host/v1/projects/{id}/engine/v1/board")).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let v: serde_json::Value =
        serde_json::from_str(&body).expect("body should be JSON, not a bare string");
    assert_eq!(v["error"]["code"], "engine_unreachable");
}

#[tokio::test]
async fn traversal_in_the_proxy_path_is_refused() {
    let (engine, seen) = mock_engine().await;
    let (app, id) = harness(engine).await;
    let (status, _) = send(
        &app,
        &format!("/host/v1/projects/{id}/engine/v1/../../secret"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        seen.path.lock().unwrap().is_none(),
        "a traversal attempt must never reach the engine"
    );
}

// ---------------------------------------------------------------- external sandbox

/// The dev-only backend that points at an engine somebody else started.
///
/// It isolates nothing, which is why `Config` refuses it outside dev. What it must still get right
/// is status: reporting `running` for an engine that is not there would make the API tell a user
/// their project is up when it is not.
mod external {
    use super::*;
    use wheel_engine::host::sandbox::external::ExternalSandbox;

    #[tokio::test]
    async fn status_is_running_only_when_the_engine_answers_healthz() {
        let healthy = Router::new().route(
            "/healthz",
            get(|| async { axum::Json(serde_json::json!({"ok": true})) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, healthy).await.unwrap() });

        let s = ExternalSandbox::new(format!("http://{addr}"));
        assert_eq!(s.status(&Uuid::new_v4()).await.unwrap(), Status::Running);
    }

    #[tokio::test]
    async fn an_engine_that_is_not_there_reads_as_stopped() {
        let s = ExternalSandbox::new("http://127.0.0.1:1".into());
        assert_eq!(s.status(&Uuid::new_v4()).await.unwrap(), Status::Stopped);
    }

    #[tokio::test]
    async fn lifecycle_calls_are_no_ops_and_engine_base_is_the_configured_url() {
        // Nothing here owns the engine's existence, so start/stop must succeed without pretending
        // to have done anything.
        let s = ExternalSandbox::new("http://127.0.0.1:7000/".into());
        let id = Uuid::new_v4();
        let secrets = Secrets {
            engine_secret: "s".into(),
            vault_key: "v".into(),
        };
        s.provision(&id, &secrets).await.unwrap();
        s.start(&id, &secrets).await.unwrap();
        s.restart(&id, &secrets).await.unwrap();
        s.stop(&id).await.unwrap();
        s.destroy(&id).await.unwrap();
        // The trailing slash is trimmed so callers can join paths without doubling it.
        assert_eq!(s.engine_base(&id), "http://127.0.0.1:7000");
    }

    #[test]
    fn secrets_debug_is_redacted() {
        let s = Secrets {
            engine_secret: "super-secret-engine-value".into(),
            vault_key: "super-secret-vault-value".into(),
        };
        let rendered = format!("{s:?}");
        assert!(!rendered.contains("super-secret-engine-value"));
        assert!(!rendered.contains("super-secret-vault-value"));
    }
}

// ---------------------------------------------------------------- bearer brute-force

/// A constant-time compare stops the secret leaking through timing; it does nothing about an
/// attacker simply trying secrets until one works. ADVERSARY asked for both on `:7100`.
#[tokio::test]
async fn repeated_bad_bearers_are_eventually_refused_outright() {
    let (engine, _) = mock_engine().await;
    let (app, id) = harness(engine).await;

    let mut saw_429 = false;
    for _ in 0..80 {
        let req = Request::builder()
            .method("GET")
            .uri(format!("/host/v1/projects/{id}"))
            .header("authorization", "Bearer definitely-not-the-secret")
            .body(Body::empty())
            .unwrap();
        let status = app.clone().oneshot(req).await.unwrap().status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            saw_429 = true;
            break;
        }
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "a wrong bearer must not be accepted"
        );
    }
    assert!(saw_429, "guessing the host bearer was never rate limited");
}

/// One request as a given TCP peer, optionally naming a client in `X-Forwarded-For`.
async fn as_peer(
    app: &Router,
    id: Uuid,
    bearer: &str,
    peer: &str,
    forwarded_for: Option<&str>,
) -> StatusCode {
    let mut req = Request::builder()
        .method("GET")
        .uri(format!("/host/v1/projects/{id}"))
        .header("authorization", format!("Bearer {bearer}"));
    if let Some(v) = forwarded_for {
        req = req.header("x-forwarded-for", v);
    }
    let mut req = req.body(Body::empty()).unwrap();
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::new(
            peer.parse().unwrap(),
            4000,
        )));
    app.clone().oneshot(req).await.unwrap().status()
}

/// The lock-out lever: behind a shared edge, a hostile caller and the API are the same peer, and a
/// throttle that also refuses a CORRECT bearer past the budget hands the hostile caller the API's
/// access to the host. The correct bearer must pass however many failures the peer has racked up.
#[tokio::test]
async fn a_correct_bearer_passes_even_from_an_address_that_is_over_its_budget() {
    let (engine, _) = mock_engine().await;
    let (app, id) =
        harness_limited(engine, wheel_engine::host::auth_limit::AuthLimiter::new(3)).await;

    for _ in 0..3 {
        assert_eq!(
            as_peer(&app, id, "wrong", "203.0.113.9", None).await,
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        as_peer(&app, id, "wrong", "203.0.113.9", None).await,
        StatusCode::TOO_MANY_REQUESTS,
        "the budget was never spent, so this test proves nothing"
    );
    assert_eq!(
        as_peer(&app, id, HOST_SECRET, "203.0.113.9", None).await,
        StatusCode::OK,
        "a correct bearer was refused because its address had failed too often"
    );
}

/// Behind a named edge every caller shares the TCP peer; failures must be charged to the client the
/// edge saw, so one hostile client exhausts only its own budget.
#[tokio::test]
async fn behind_a_trusted_edge_failures_are_charged_to_the_client_not_the_edge() {
    let (engine, _) = mock_engine().await;
    let limiter = wheel_engine::host::auth_limit::AuthLimiter::new(3)
        .behind(wheel_board::client_ip::TrustedProxies::parse("10.0.0.0/8").unwrap());
    let (app, id) = harness_limited(engine, limiter).await;
    let edge = "10.1.1.1";

    for _ in 0..3 {
        as_peer(&app, id, "wrong", edge, Some("203.0.113.9")).await;
    }
    assert_eq!(
        as_peer(&app, id, "wrong", edge, Some("203.0.113.9")).await,
        StatusCode::TOO_MANY_REQUESTS,
        "the hostile client should have spent its own budget"
    );
    assert_eq!(
        as_peer(&app, id, "wrong", edge, Some("198.51.100.7")).await,
        StatusCode::UNAUTHORIZED,
        "a different client behind the same edge was throttled for the first one's failures"
    );
}

/// Without a named proxy the header is a claim anyone can make; believing it would let a guesser
/// pick a fresh key per attempt and never spend a budget.
#[tokio::test]
async fn an_unnamed_peer_cannot_dodge_the_throttle_by_forging_forwarded_for() {
    let (engine, _) = mock_engine().await;
    let (app, id) =
        harness_limited(engine, wheel_engine::host::auth_limit::AuthLimiter::new(3)).await;

    let mut refused = false;
    for i in 0..10 {
        let forged = format!("198.51.100.{i}");
        if as_peer(&app, id, "wrong", "203.0.113.9", Some(&forged)).await
            == StatusCode::TOO_MANY_REQUESTS
        {
            refused = true;
            break;
        }
    }
    assert!(
        refused,
        "a forged X-Forwarded-For bought the guesser a fresh budget each time"
    );
}

/// The budget must be spent by failures only — a correct caller is never throttled.
#[tokio::test]
async fn a_correct_bearer_is_never_throttled() {
    let (engine, _) = mock_engine().await;
    let (app, id) = harness(engine).await;

    for i in 0..80 {
        let (status, _) = send(&app, &format!("/host/v1/projects/{id}")).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "legitimate request {i} was throttled"
        );
    }
}

// ---------------------------------------------------------------- unix-socket transport

/// The process backend gives the engine no TCP endpoint at all, so the proxy has to speak HTTP
/// over a unix socket. These prove the socket path is actually dialled, and that the credential
/// swap and the verbatim-path rule hold there too — the properties are the same, the transport is
/// not.
mod unix_transport {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct SocketSandbox(String);

    #[async_trait::async_trait]
    impl Sandbox for SocketSandbox {
        async fn provision(&self, _: &Uuid, _: &Secrets) -> anyhow::Result<()> {
            Ok(())
        }
        async fn start(&self, _: &Uuid, _: &Secrets) -> anyhow::Result<()> {
            Ok(())
        }
        async fn stop(&self, _: &Uuid) -> anyhow::Result<()> {
            Ok(())
        }
        async fn restart(&self, _: &Uuid, _: &Secrets) -> anyhow::Result<()> {
            Ok(())
        }
        async fn destroy(&self, _: &Uuid) -> anyhow::Result<()> {
            Ok(())
        }
        async fn status(&self, _: &Uuid) -> anyhow::Result<Status> {
            Ok(Status::Running)
        }
        fn engine_base(&self, _: &Uuid) -> String {
            format!("unix://{}", self.0)
        }
    }

    /// A minimal engine on a unix socket that records what it was sent.
    async fn socket_engine(path: String) -> Seen {
        let seen = Seen::default();
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        // Same posture SDK sets on the real engine: 0600, explicit, not inherited from a umask.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let s = seen.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let s = s.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut stream = stream;
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let text = String::from_utf8_lossy(&buf[..n]).to_string();

                    if let Some(first) = text.lines().next() {
                        if let Some(p) = first.split_whitespace().nth(1) {
                            *s.path.lock().unwrap() = Some(p.to_string());
                        }
                    }
                    for line in text.lines() {
                        if let Some(v) = line.strip_prefix("authorization: ") {
                            *s.auth.lock().unwrap() = Some(v.trim().to_string());
                        }
                    }
                    let body = br#"{"nodes":[]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                    let _ = stream.flush().await;
                });
            }
        });
        seen
    }

    async fn harness_socket(sock: String) -> (Router, Uuid) {
        let path = std::env::temp_dir().join(format!("wheel-usock-{}.db", Uuid::new_v4()));
        let store = Arc::new(Store::open(path.to_str().unwrap()).unwrap());
        let id = Uuid::new_v4();
        store.upsert(&id, ENGINE_SECRET, "vault-key").await.unwrap();

        let state = HostState {
            cfg: cfg(),
            sandbox: Arc::new(SocketSandbox(sock)),
            store,
            http: reqwest::Client::new(),
            auth_limiter: Arc::new(wheel_engine::host::auth_limit::AuthLimiter::new(1000)),
            ready: wheel_engine::host::Readiness::serving_from_start(),
        };
        (build_router(state), id)
    }

    #[tokio::test]
    async fn proxies_over_a_unix_socket_and_still_swaps_the_bearer() {
        // A fixed short directory, not `temp_dir()`: a unix socket path must fit in `sun_path`
        // (~104 bytes), and a sandbox's TMPDIR alone can exceed that.
        let sock = format!(
            "/tmp/wh-eng-{}.sock",
            &Uuid::new_v4().simple().to_string()[..8]
        );
        let seen = socket_engine(sock.clone()).await;
        let (app, id) = harness_socket(sock).await;

        let (status, body) = send(&app, &format!("/host/v1/projects/{id}/engine/v1/board")).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert!(body.contains("nodes"), "body: {body}");

        assert_eq!(
            seen.auth.lock().unwrap().clone().unwrap(),
            format!("Bearer {ENGINE_SECRET}"),
            "the engine secret must be injected over the socket too"
        );
        assert_eq!(
            seen.path.lock().unwrap().clone().unwrap(),
            "/v1/board",
            "the path must be forwarded verbatim over the socket as well"
        );
    }

    #[tokio::test]
    async fn a_missing_socket_is_an_enveloped_502() {
        let (app, id) = harness_socket("/tmp/wheel-does-not-exist.sock".into()).await;
        let (status, body) = send(&app, &format!("/host/v1/projects/{id}/engine/v1/board")).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        let v: serde_json::Value = serde_json::from_str(&body).expect("JSON, not a bare string");
        assert_eq!(v["error"]["code"], "engine_unreachable");
    }
}
