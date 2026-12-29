// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Feature flags in the host, over fixture flags while the real registry is empty.

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tower::ServiceExt;
use uuid::Uuid;
use wheel_core::flags::{Apply, FlagDef, FlagKey, Scope, Stage, Version};
use wheel_engine::host::config::{Backend, Config};
use wheel_engine::host::flags::{readable_part, HostFlags, Push};
use wheel_engine::host::sandbox::{Sandbox, Secrets, Status};
use wheel_engine::host::{build_router, reconcile_on_boot, store::Store, HostState, Readiness};

const SECRET: &str = "test-host-secret-at-least-16";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fixture {
    Old,
    Fresh,
}

impl FlagKey for Fixture {
    const ALL: &'static [Self] = &[Self::Old, Self::Fresh];

    fn name(self) -> &'static str {
        match self {
            Self::Old => "old_one",
            Self::Fresh => "fresh_one",
        }
    }
}

const fn def(flag: Fixture, stage: Stage) -> FlagDef<Fixture> {
    FlagDef {
        flag,
        introduced_in: Version::new(0, 1, 0),
        stage,
        default_on_in: None,
        owner: "sdk-runtime",
        scope: Scope::Project,
        apply: Apply::Restart,
        gates_features: &[],
        summary: "fixture",
    }
}

const FIXTURES: &[FlagDef<Fixture>] = &[
    def(Fixture::Old, Stage::On),
    def(Fixture::Fresh, Stage::Beta),
];

#[derive(Default)]
struct Spawns {
    /// (operation, project, flags) for everything that was handed secrets.
    seen: Vec<(&'static str, Uuid, String)>,
    stopped: Vec<Uuid>,
    destroyed: Vec<Uuid>,
    running: HashSet<Uuid>,
}

#[derive(Clone, Default)]
struct Recorder {
    spawns: Arc<Mutex<Spawns>>,
    fail_restart: bool,
    /// When set, a restart reports that it has begun and waits to be released.
    hold: Arc<Mutex<Option<Arc<Gate>>>>,
}

#[derive(Default)]
struct Gate {
    entered: Notify,
    release: Notify,
}

impl Recorder {
    fn note(&self, what: &'static str, id: &Uuid, s: &Secrets) {
        self.spawns
            .lock()
            .unwrap()
            .seen
            .push((what, *id, s.flags.clone()));
    }

    fn of(&self, what: &str) -> Vec<(Uuid, String)> {
        let spawns = self.spawns.lock().unwrap();
        spawns
            .seen
            .iter()
            .filter(|(w, ..)| *w == what)
            .map(|(_, id, f)| (*id, f.clone()))
            .collect()
    }
}

#[async_trait]
impl Sandbox for Recorder {
    async fn provision(&self, id: &Uuid, s: &Secrets) -> anyhow::Result<()> {
        self.note("provision", id, s);
        Ok(())
    }
    async fn start(&self, id: &Uuid, s: &Secrets) -> anyhow::Result<()> {
        self.note("start", id, s);
        self.spawns.lock().unwrap().running.insert(*id);
        Ok(())
    }
    async fn stop(&self, id: &Uuid) -> anyhow::Result<()> {
        let mut spawns = self.spawns.lock().unwrap();
        spawns.stopped.push(*id);
        spawns.running.remove(id);
        Ok(())
    }
    async fn restart(&self, id: &Uuid, s: &Secrets) -> anyhow::Result<()> {
        self.note("restart", id, s);
        anyhow::ensure!(!self.fail_restart, "no");
        let gate = self.hold.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
        self.spawns.lock().unwrap().running.insert(*id);
        Ok(())
    }
    async fn destroy(&self, id: &Uuid) -> anyhow::Result<()> {
        let mut spawns = self.spawns.lock().unwrap();
        spawns.destroyed.push(*id);
        spawns.running.remove(id);
        Ok(())
    }
    async fn status(&self, _: &Uuid) -> anyhow::Result<Status> {
        Ok(Status::Running)
    }
    fn engine_base(&self, _: &Uuid) -> String {
        "http://127.0.0.1:1".into()
    }
}

struct Host {
    app: axum::Router,
    state: HostState,
    sandbox: Recorder,
    dir: std::path::PathBuf,
}

impl Drop for Host {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

fn config(data_dir: &std::path::Path) -> Config {
    Config {
        bind_addr: "127.0.0.1:0".into(),
        secret: SECRET.into(),
        backend: Backend::Docker,
        data_dir: data_dir.display().to_string(),
        scratch_dir: data_dir.join("scratch").display().to_string(),
        engine_image: "wheel-engine:stub".into(),
        docker_network: "wheel".into(),
        engine_port: 7000,
        memory_bytes: 1024 * 1024 * 1024,
        nano_cpus: 1_000_000_000,
        pids_limit: 512,
        start_timeout_secs: 30,
        uid_range_start: 20_000,
        uid_stride: 64,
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
    }
}

fn host(env: &str, sandbox: Recorder) -> Host {
    let dir = std::env::temp_dir().join(format!("wheel-flags-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(Store::open(dir.join("host.db").to_str().unwrap()).unwrap());
    let state = HostState {
        cfg: config(&dir),
        sandbox: Arc::new(sandbox.clone()),
        store,
        http: reqwest::Client::new(),
        auth_limiter: Arc::new(wheel_engine::host::auth_limit::AuthLimiter::new(30)),
        ready: Readiness::serving_from_start(),
        flags: HostFlags::parse(FIXTURES, &["gone_one"], env).unwrap(),
    };
    Host {
        app: build_router(state.clone()),
        state,
        sandbox,
        dir,
    }
}

impl Host {
    async fn call(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {SECRET}"));
        let req = match body {
            Some(b) => req
                .header("content-type", "application/json")
                .body(Body::from(b.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn put_project(&self, id: Uuid) {
        let body = json!({"engine_secret": "engine-secret-0123456789", "vault_key": "a2V5"});
        let (status, _) = self
            .call("PUT", &format!("/host/v1/projects/{id}"), Some(body))
            .await;
        assert_eq!(status, StatusCode::OK);
    }

    async fn push(&self, uri: &str, generation: u64, settings: Value) -> (StatusCode, Value) {
        let body = json!({"generation": generation, "settings": settings});
        self.call("PUT", uri, Some(body)).await
    }

    async fn accepted(&self, uri: &str, generation: u64, settings: Value) {
        assert_eq!(
            self.push(uri, generation, settings).await,
            (StatusCode::OK, json!({ "generation": generation }))
        );
    }

    async fn start(&self, id: Uuid) {
        let (status, _) = self
            .call("POST", &format!("/host/v1/projects/{id}/start"), None)
            .await;
        assert_eq!(status, StatusCode::OK);
    }

    async fn applied(&self, id: Uuid) -> String {
        for _ in 0..500 {
            let (_, body) = self
                .call("GET", &format!("/host/v1/projects/{id}"), None)
                .await;
            match body["flags_apply"].as_str() {
                Some("queued" | "restarting") | None => {
                    tokio::time::sleep(Duration::from_millis(10)).await
                }
                Some(done) => return done.to_string(),
            }
        }
        panic!("apply never finished");
    }
}

const HOST: &str = "/host/v1/flags";

fn layer_of(id: Uuid) -> String {
    format!("/host/v1/projects/{id}/flags")
}

#[tokio::test]
async fn an_engine_starts_with_the_layers_resolved_in_order() {
    let host = host("-old_one,+gone_one", Recorder::default());
    let id = Uuid::new_v4();
    host.put_project(id).await;
    host.accepted(&layer_of(id), 1, json!({"fresh_one": true}))
        .await;
    host.start(id).await;
    assert_eq!(
        host.sandbox.of("start"),
        [(id, "+fresh_one,-old_one".to_string())]
    );

    // The host layer turning it off caps the project's opt-in.
    host.accepted(
        HOST,
        2,
        json!({"fresh_one": false, "from_a_newer_api": true}),
    )
    .await;
    host.start(id).await;
    assert_eq!(host.sandbox.of("start")[1].1, "-fresh_one,-old_one");

    let (_, body) = host.call("GET", HOST, None).await;
    let mut projects = serde_json::Map::new();
    projects.insert(
        id.to_string(),
        json!({"generation": 1, "settings": {"fresh_one": true}}),
    );
    assert_eq!(
        body,
        json!({
            "generation": 2,
            "settings": {"fresh_one": false, "from_a_newer_api": true},
            "env_locked": {"old_one": false},
            "projects": projects,
        })
    );
}

#[tokio::test]
async fn a_layer_never_pushed_reads_as_generation_zero() {
    let host = host("", Recorder::default());
    let id = Uuid::new_v4();
    let empty = json!({"generation": 0, "settings": {}});
    let (_, body) = host.call("GET", HOST, None).await;
    assert_eq!(
        body,
        json!({"generation": 0, "settings": {}, "env_locked": {}, "projects": {}})
    );
    let (status, _) = host.call("GET", &layer_of(id), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    host.put_project(id).await;
    assert_eq!(
        host.call("GET", &layer_of(id), None).await,
        (StatusCode::OK, empty)
    );
}

/// Plan §2.4a tests 1 to 3, for each kind of layer.
#[tokio::test]
async fn a_push_that_lands_late_never_overwrites_a_newer_one() {
    let host = host("", Recorder::default());
    let id = Uuid::new_v4();
    host.put_project(id).await;
    for uri in [HOST.to_string(), layer_of(id)] {
        // Set then clear, arriving in either order: the later generation wins.
        host.accepted(&uri, 2, json!({})).await;
        let (status, body) = host.push(&uri, 1, json!({"old_one": false})).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "stale_generation");
        assert_eq!(body["error"]["current"], 2);

        // Clear then set.
        host.accepted(&uri, 4, json!({"old_one": false, "newer": true}))
            .await;
        assert_eq!(host.push(&uri, 3, json!({})).await.0, StatusCode::CONFLICT);

        // A retry, whatever order the object's members arrive in.
        host.accepted(&uri, 4, json!({"newer": true, "old_one": false}))
            .await;
        let (status, body) = host.push(&uri, 4, json!({"old_one": false})).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "generation_conflict");
        assert_eq!(body["error"]["current"], 4);

        let (_, body) = host.call("GET", &uri, None).await;
        assert_eq!(body["generation"], 4);
        assert_eq!(body["settings"], json!({"newer": true, "old_one": false}));
    }
}

/// Plan §2.4a test 5.
#[tokio::test]
async fn generations_outlive_the_host_process() {
    let host = host("", Recorder::default());
    host.accepted(HOST, 5, json!({"old_one": false})).await;
    let reopened = Store::open(host.dir.join("host.db").to_str().unwrap()).unwrap();
    let pushed = reopened.push_flags(None, 4, &Default::default()).await;
    assert_eq!(pushed.unwrap(), Push::Stale { current: 5 });
}

/// Plan §2.4a test 6.
#[tokio::test]
async fn a_late_push_after_a_delete_recreates_nothing() {
    let host = host("", Recorder::default());
    let id = Uuid::new_v4();
    host.put_project(id).await;
    host.accepted(&layer_of(id), 1, json!({"old_one": false}))
        .await;
    let (status, _) = host
        .call("DELETE", &format!("/host/v1/projects/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, body) = host.push(&layer_of(id), 2, json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");
    assert!(host.state.store.get(&id).await.unwrap().is_none());
    let (_, body) = host.call("GET", HOST, None).await;
    assert_eq!(body["projects"], json!({}));
}

/// Plan §2.4a test 8, and the shape of what is pushed.
#[tokio::test]
async fn a_push_of_the_wrong_shape_is_refused_and_nothing_is_stored() {
    let host = host("", Recorder::default());
    let id = Uuid::new_v4();
    host.put_project(id).await;
    let good = json!({"old_one": true});
    let mut bodies = vec![json!({"settings": good}), json!({"generation": 1})];
    for generation in [
        json!(0),
        json!(-1),
        json!(1.5),
        json!("1"),
        json!((1u64 << 53) + 1),
    ] {
        bodies.push(json!({"generation": generation, "settings": good}));
    }
    for settings in [
        json!([]),
        json!("old_one"),
        json!({"old_one": "true"}),
        json!({"old_one": null}),
        json!({"Old_one": true}),
        json!({"ab": true}),
        json!({"old_one ": true}),
        json!({"newer_a,-newer_b": true}),
        json!({"+old_one": true}),
    ] {
        bodies.push(json!({"generation": 1, "settings": settings}));
    }
    for uri in [HOST.to_string(), layer_of(id)] {
        for body in &bodies {
            let (status, answer) = host.call("PUT", &uri, Some(body.clone())).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} {body}");
            assert_eq!(answer["error"]["code"], "bad_flags", "{uri} {body}");
        }
        let (_, body) = host.call("GET", &uri, None).await;
        assert_eq!(body["generation"], 0);
    }
    host.accepted(HOST, 1 << 53, good).await;
}

/// The create-or-update route carries secrets, so flag pushes have their own. A caller that has
/// not moved over is told, and nothing it sent is stored.
#[tokio::test]
async fn the_create_route_refuses_flags() {
    let host = host("", Recorder::default());
    let id = Uuid::new_v4();
    for flags in [json!({"old_one": false}), json!(null)] {
        let body = json!({
            "engine_secret": "engine-secret-0123456789",
            "vault_key": "a2V5",
            "flags": flags,
        });
        let (status, answer) = host
            .call("PUT", &format!("/host/v1/projects/{id}"), Some(body))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{flags}");
        assert_eq!(answer["error"]["code"], "bad_flags");
    }
    assert!(host.state.store.get(&id).await.unwrap().is_none());
    assert!(host.sandbox.of("provision").is_empty());
}

#[tokio::test]
async fn saving_does_not_restart_and_apply_does_for_running_projects_only() {
    let host = host("", Recorder::default());
    let (running, other, stopped) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    for id in [running, other, stopped] {
        host.put_project(id).await;
    }
    host.start(running).await;
    host.start(other).await;
    host.accepted(HOST, 1, json!({"old_one": false})).await;
    assert!(host.sandbox.of("restart").is_empty());

    let (status, body) = host
        .call(
            "POST",
            "/host/v1/flags/apply",
            Some(json!({"project_id": running})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body, json!({"queued": [running]}));
    assert_eq!(host.applied(running).await, "done");
    assert_eq!(
        host.sandbox.of("restart"),
        [(running, "-fresh_one,-old_one".to_string())]
    );

    let (_, body) = host
        .call("POST", "/host/v1/flags/apply", Some(json!({})))
        .await;
    assert_eq!(body["queued"].as_array().unwrap().len(), 2);
    assert_eq!(host.applied(running).await, "done");
    assert_eq!(host.applied(other).await, "done");
    assert!(host.sandbox.of("restart").iter().all(|r| r.0 != stopped));

    // A stopped project is not started by applying to it.
    let (_, body) = host
        .call(
            "POST",
            "/host/v1/flags/apply",
            Some(json!({"project_id": stopped})),
        )
        .await;
    assert_eq!(body, json!({"queued": []}));

    let (status, _) = host
        .call(
            "POST",
            "/host/v1/flags/apply",
            Some(json!({"project_id": Uuid::new_v4()})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_failed_restart_is_reported_as_failed() {
    let host = host(
        "",
        Recorder {
            fail_restart: true,
            ..Recorder::default()
        },
    );
    let id = Uuid::new_v4();
    host.put_project(id).await;
    host.start(id).await;
    host.call("POST", "/host/v1/flags/apply", Some(json!({})))
        .await;
    assert_eq!(host.applied(id).await, "failed");
}

#[tokio::test]
async fn restart_and_reconcile_resolve_again() {
    let host = host("", Recorder::default());
    let id = Uuid::new_v4();
    host.put_project(id).await;
    host.start(id).await;
    host.accepted(&layer_of(id), 1, json!({"old_one": false}))
        .await;
    let (status, _) = host
        .call("POST", &format!("/host/v1/projects/{id}/restart"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    reconcile_on_boot(&host.state).await;

    let off = "-fresh_one,-old_one".to_string();
    assert_eq!(host.sandbox.of("restart"), [(id, off.clone())]);
    assert_eq!(host.sandbox.of("start")[1], (id, off));
}

#[tokio::test]
async fn liveness_names_the_build_and_no_flags() {
    let host = host("-old_one", Recorder::default());
    let (status, body) = host.call("GET", "/healthz", None).await;
    assert_eq!(status, StatusCode::OK);
    let mut keys: Vec<&String> = body.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["build", "ok", "version"]);
}

#[test]
fn a_host_does_not_start_on_a_flag_value_it_cannot_read() {
    for bad in ["old_one", "+typo_one", "+old_one,-old_one"] {
        let refused = HostFlags::parse(FIXTURES, &[], bad).err().unwrap();
        assert!(!refused.to_string().contains('\n'), "{bad:?}");
    }
}

/// A kill switch stored here must not be skipped because it could not be read.
#[tokio::test]
async fn settings_that_cannot_be_read_fail_the_request_rather_than_start_without_them() {
    let host = host("", Recorder::default());
    let id = Uuid::new_v4();
    host.put_project(id).await;
    host.start(id).await;
    rusqlite::Connection::open(host.dir.join("host.db"))
        .unwrap()
        .execute("DROP TABLE flag_settings", [])
        .unwrap();

    let project = format!("/host/v1/projects/{id}");
    for (method, uri, body) in [
        ("GET", "/host/v1/flags".to_string(), None),
        (
            "PUT",
            HOST.to_string(),
            Some(json!({"generation": 1, "settings": {}})),
        ),
        ("GET", format!("{project}/flags"), None),
        ("POST", format!("{project}/start"), None),
        ("POST", format!("{project}/restart"), None),
    ] {
        let (status, body) = host.call(method, &uri, body).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{method} {uri}");
        assert_eq!(body["error"]["code"], "internal", "{method} {uri}");
    }
    let body = json!({"engine_secret": "engine-secret-0123456789", "vault_key": "a2V5"});
    let (status, _) = host.call("PUT", &project, Some(body)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    reconcile_on_boot(&host.state).await;
    host.call("POST", "/host/v1/flags/apply", Some(json!({})))
        .await;
    assert_eq!(host.applied(id).await, "failed");
    assert_eq!(host.sandbox.of("start").len(), 1);
    assert!(host.sandbox.of("restart").is_empty());
}

#[test]
fn the_environment_is_read_and_refused_when_unreadable() {
    use std::os::unix::ffi::OsStringExt;
    let read = |value: std::ffi::OsString| {
        std::env::set_var("WHEEL_FLAGS", value);
        HostFlags::from_env().map(|f| f.env_locked())
    };
    assert!(read("".into()).unwrap().is_empty());
    assert!(read("+no_such_flag".into()).is_err());
    assert!(read(std::ffi::OsString::from_vec(vec![0xff])).is_err());
    std::env::remove_var("WHEEL_FLAGS");
    assert!(HostFlags::from_env().is_ok());
}

/// Neither may run while a restart is under way, or the restart would bring the engine back.
#[tokio::test]
async fn a_stop_or_delete_during_an_apply_waits_for_it() {
    for (method, suffix, deletes) in [("POST", "/stop", false), ("DELETE", "", true)] {
        let host = host("", Recorder::default());
        let id = Uuid::new_v4();
        host.put_project(id).await;
        host.start(id).await;
        let gate = Arc::new(Gate::default());
        *host.sandbox.hold.lock().unwrap() = Some(gate.clone());
        host.call("POST", "/host/v1/flags/apply", Some(json!({})))
            .await;
        gate.entered.notified().await;

        let uri = format!("/host/v1/projects/{id}{suffix}");
        let mut request = Box::pin(host.call(method, &uri, None));
        let early = tokio::time::timeout(Duration::from_millis(200), &mut request).await;
        assert!(early.is_err(), "{method} did not wait for the restart");
        gate.release.notify_one();
        assert!(request.await.0.is_success());

        assert!(!host.sandbox.spawns.lock().unwrap().running.contains(&id));
        assert_eq!(host.state.store.get(&id).await.unwrap().is_none(), deletes);
    }
}

#[tokio::test]
async fn a_project_stopped_while_queued_for_an_apply_is_skipped() {
    let host = host("", Recorder::default());
    let ids = [Uuid::new_v4(), Uuid::new_v4()];
    for id in ids {
        host.put_project(id).await;
        host.start(id).await;
    }
    let gate = Arc::new(Gate::default());
    *host.sandbox.hold.lock().unwrap() = Some(gate.clone());
    host.call("POST", "/host/v1/flags/apply", Some(json!({})))
        .await;
    gate.entered.notified().await;

    let first = host.sandbox.of("restart")[0].0;
    let queued = ids.into_iter().find(|id| *id != first).unwrap();
    let uri = format!("/host/v1/projects/{queued}/stop");
    assert!(host.call("POST", &uri, None).await.0.is_success());
    gate.release.notify_one();

    assert_eq!(host.applied(queued).await, "skipped");
    assert_eq!(host.sandbox.of("restart").len(), 1);
}

/// An update rollback leaves a value naming a newer flag: only that name may go.
#[test]
fn what_a_build_cannot_read_is_dropped_and_its_kill_switches_stay() {
    let part = |v: &str| readable_part(FIXTURES, &["gone_one"], v);
    assert_eq!(
        part("-old_one, +from_newer,+gone_one"),
        Some(("-old_one,+gone_one".into(), vec!["from_newer".to_string()]))
    );
    assert_eq!(
        part("+from_newer"),
        Some((String::new(), vec!["from_newer".into()]))
    );
    for unreadable in ["old_one", "-old_one,+old_one"] {
        assert_eq!(part(unreadable), None, "{unreadable:?}");
    }
    assert_eq!(
        HostFlags::readable_part(""),
        Some((String::new(), Vec::new()))
    );
}
