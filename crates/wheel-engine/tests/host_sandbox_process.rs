// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The process sandbox backend.
//!
//! The privilege drop itself needs root to exercise, and CI does not have it. What these cover is
//! everything that is observable without it: the paths, the modes, and — most importantly — the
//! properties whose violation would be silent. A TCP endpoint creeping into `engine_base`, or a
//! socket landing outside a 0700 directory, would not fail any build; it would just quietly stop
//! isolating tenants.

use std::sync::Arc;
use uuid::Uuid;
use wheel_engine::host::config::{Backend, Config, DEFAULT_RUN_DIR};
use wheel_engine::host::sandbox::process::ProcessSandbox;
use wheel_engine::host::sandbox::{Sandbox, Secrets, Status};
use wheel_engine::host::store::Store;

fn scratch() -> String {
    let d = std::env::temp_dir().join(format!("wheel-proc-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&d).unwrap();
    d.to_str().unwrap().to_string()
}

fn cfg(data_dir: &str, run_dir: &str) -> Config {
    Config {
        bind_addr: "127.0.0.1:0".into(),
        secret: "host-secret-at-least-16-chars".into(),
        backend: Backend::Process,
        data_dir: data_dir.into(),
        engine_image: "unused".into(),
        docker_network: "unused".into(),
        engine_port: 7000,
        memory_bytes: 1 << 30,
        nano_cpus: 1_000_000_000,
        pids_limit: 512,
        start_timeout_secs: 2,
        uid_range_start: 20_000,
        uid_stride: 64,
        uid_range_end: 60_000,
        run_dir: run_dir.into(),
        rlimit_nproc: 4096,
        rlimit_address_space_bytes: None,
        rlimit_fsize_bytes: 8 * 1024 * 1024 * 1024,
        rlimit_nofile: 16384,
        rlimit_cpu_secs: None,
        reap_grace_secs: 1,
        disk_floor_mb: 1,
        reconcile_concurrency: 8,
        engine_base_url: "unused".into(),
        oauth_allowed_projects: Vec::new(),
        scratch_dir: std::env::temp_dir()
            .join(format!("wheel-scratch-test-{}", uuid::Uuid::new_v4()))
            .display()
            .to_string(),
    }
}

/// Under `/tmp` and short, because a project's socket path has to fit in `sockaddr_un`.
fn short_run_dir() -> String {
    let d = format!("/tmp/wp-{}", &Uuid::new_v4().simple().to_string()[..8]);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn sandbox() -> (ProcessSandbox, Arc<Store>, String, String) {
    let data = scratch();
    let run = short_run_dir();
    let store = Arc::new(Store::open(&format!("{data}/host.db")).unwrap());
    (
        ProcessSandbox::new(cfg(&data, &run), store.clone()),
        store,
        data,
        run,
    )
}

/// Directory ownership is the whole mechanism, and only root can hand a directory to another uid.
/// Skipped off-root so a laptop run stays useful; hard-failed where root was promised, so this
/// cannot quietly stop covering the thing it exists to cover.
macro_rules! require_root {
    () => {
        #[cfg(unix)]
        {
            let is_root = unsafe { libc::geteuid() } == 0;
            if !is_root {
                if std::env::var("WHEEL_CI_HAS_ROOT").as_deref() == Ok("1") {
                    panic!("WHEEL_CI_HAS_ROOT=1 but this process is not root");
                }
                eprintln!("skipping: the process backend needs root to chown project directories");
                return;
            }
        }
    };
}

fn secrets() -> Secrets {
    Secrets {
        engine_secret: "engine-secret-at-least-16-chars".into(),
        vault_key: "dmF1bHQta2V5".into(),
    }
}

#[tokio::test]
async fn engine_is_addressed_by_pathname_socket_never_tcp() {
    // Two failures this rules out. A TCP endpoint would be reachable by every other tenant on a
    // shared kernel. An abstract socket (a leading NUL, rendered as `@`) ignores filesystem
    // permissions entirely, so any uid could connect regardless of directory mode.
    let (s, _store, _d, _r) = sandbox();
    let id = Uuid::new_v4();
    let base = s.engine_base(&id);

    assert!(base.starts_with("unix://"), "got {base}");
    assert!(base.ends_with("engine.sock"), "got {base}");
    assert!(
        !base.contains("127.0.0.1") && !base.contains("0.0.0.0"),
        "got {base}"
    );
    assert!(
        !base.contains("://@") && !base.contains('\0'),
        "abstract-namespace socket: filesystem permissions would not apply — {base}"
    );
}

/// Checked without root, so a path too long for a socket does not wait for the root job to show.
#[tokio::test]
async fn socket_paths_fit_in_sockaddr_un() {
    let (s, store, data, _r) = sandbox();
    let production = ProcessSandbox::new(cfg(&data, DEFAULT_RUN_DIR), store);
    for sandbox in [&s, &production] {
        let socket = sandbox.socket_path(&Uuid::new_v4());
        let len = socket.as_os_str().len();
        assert!(len < 100, "{len} bytes: {}", socket.display());
    }
}

#[tokio::test]
async fn provision_creates_private_dirs_and_is_idempotent() {
    require_root!();
    let (s, store, _d, _r) = sandbox();
    let id = Uuid::new_v4();
    // provision allocates this project's uid, so the row has to exist — the same order the host
    // uses in put_project.
    store.upsert(&id, "s", "v").await.unwrap();

    s.provision(&id, &secrets()).await.expect("provision");
    s.provision(&id, &secrets())
        .await
        .expect("provision is called on every PUT; must be a no-op");
    let uid = store.get(&id).await.unwrap().unwrap().uid_base.unwrap();
    assert!(s.scratch_dir(uid).is_dir(), "no scratch directory was made");

    for dir in [s.project_dir(&id), s.tmp_dir(&id), s.run_dir(&id)] {
        assert!(dir.is_dir(), "{} was not created", dir.display());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{} is {mode:o}, must be 0700", dir.display());
        }
    }
}

/// The two scratch preparations on the way to a spawn: what they make, and what they refuse.
#[cfg(unix)]
#[tokio::test]
async fn provision_secures_the_scratch_dirs_or_refuses() {
    require_root!();
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let (s, store, _d, _r) = sandbox();
    let id = Uuid::new_v4();
    store.upsert(&id, "s", "v").await.unwrap();
    let any = s.scratch_dir(0);
    let parent = any.parent().unwrap();
    let set_mode = |p: &std::path::Path, mode| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap()
    };
    let owner_and_mode = |p: &std::path::Path| {
        let meta = std::fs::metadata(p).unwrap();
        (meta.uid(), meta.mode() & 0o777)
    };
    std::fs::create_dir_all(parent).unwrap();
    set_mode(parent, 0o777);

    s.provision(&id, &secrets()).await.expect("provision");

    let uid = store.get(&id).await.unwrap().unwrap().uid_base.unwrap();
    let dir = s.scratch_dir(uid);
    assert_eq!(owner_and_mode(parent), (0, 0o711));
    assert_eq!(owner_and_mode(&dir), (uid, 0o700));

    set_mode(&dir, 0o755);
    assert!(
        s.provision(&id, &secrets()).await.is_err(),
        "an open project directory"
    );
    set_mode(&dir, 0o700);

    std::os::unix::fs::chown(parent, Some(uid), None).unwrap();
    assert!(
        s.provision(&id, &secrets()).await.is_err(),
        "a parent a tenant owns"
    );
}

#[tokio::test]
async fn each_project_gets_a_private_tmpdir_inside_its_own_tree() {
    // A shared /tmp is a cross-tenant channel: predictable names and readable metadata. The temp
    // directory has to live inside the project's 0700 tree, not beside it.
    let (s, _store, _d, _r) = sandbox();
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();

    // Inside the project's own 0700 tree, and distinct per project. Those two are the property.
    assert!(s.tmp_dir(&a).starts_with(s.project_dir(&a)));
    assert_ne!(s.tmp_dir(&a), s.tmp_dir(&b));

    // Not the process-wide temp directory. Checked against `env::temp_dir()` rather than the
    // literal "/tmp": on Linux `env::temp_dir()` *is* /tmp, so this test's own scratch directory
    // lives under it, and a literal check failed in CI for a reason that had nothing to do with
    // the code — it was asserting something about the fixture, not about the sandbox.
    assert_ne!(s.tmp_dir(&a), std::env::temp_dir());
}

#[tokio::test]
async fn projects_never_share_a_directory_or_a_uid() {
    require_root!();
    let (s, store, _d, _r) = sandbox();
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    store.upsert(&a, "s", "v").await.unwrap();
    store.upsert(&b, "s", "v").await.unwrap();

    s.provision(&a, &secrets()).await.unwrap();
    s.provision(&b, &secrets()).await.unwrap();

    assert_ne!(s.project_dir(&a), s.project_dir(&b));
    assert_ne!(s.run_dir(&a), s.run_dir(&b));
    let (ua, ub) = (
        store.get(&a).await.unwrap().unwrap().uid_base,
        store.get(&b).await.unwrap().unwrap().uid_base,
    );
    assert!(
        ua.is_some() && ub.is_some(),
        "provision must allocate a uid"
    );
    assert_ne!(ua, ub, "two projects were given the same uid");
}

#[tokio::test]
async fn status_is_stopped_before_anything_is_started() {
    let (s, _store, _d, _r) = sandbox();
    assert_eq!(s.status(&Uuid::new_v4()).await.unwrap(), Status::Stopped);
}

#[tokio::test]
async fn stop_and_destroy_converge_on_a_project_that_was_never_started() {
    // Both have to be safe to call on nothing: the API calls stop before delete, and delete has to
    // succeed even when the sandbox is already gone or never existed.
    let (s, _store, _d, _r) = sandbox();
    let id = Uuid::new_v4();
    s.stop(&id).await.expect("stop on a stopped project");
    s.destroy(&id).await.expect("destroy on an absent project");
    s.destroy(&id).await.expect("destroy must be idempotent");
}

#[tokio::test]
async fn destroy_removes_the_project_tree() {
    require_root!();
    let (s, store, _d, _r) = sandbox();
    let id = Uuid::new_v4();
    store.upsert(&id, "s", "v").await.unwrap();
    s.provision(&id, &secrets()).await.unwrap();
    assert!(s.project_dir(&id).is_dir());

    s.destroy(&id).await.unwrap();
    assert!(
        !s.project_dir(&id).exists(),
        "project data outlived the project"
    );
    assert!(
        !s.run_dir(&id).exists(),
        "socket directory outlived the project"
    );
}

#[tokio::test]
async fn a_destroyed_project_keeps_its_uid_reserved() {
    require_root!();
    // The uid must not return to the pool: a later project receiving it would inherit ownership of
    // anything the old one left behind on disk.
    let (s, store, _d, _r) = sandbox();
    let id = Uuid::new_v4();
    store.upsert(&id, "s", "v").await.unwrap();
    s.provision(&id, &secrets()).await.unwrap();
    let uid = store.get(&id).await.unwrap().unwrap().uid_base.unwrap();

    s.destroy(&id).await.unwrap();
    store.delete(&id).await.unwrap();

    let next = Uuid::new_v4();
    store.upsert(&next, "s", "v").await.unwrap();
    s.provision(&next, &secrets()).await.unwrap();
    let next_uid = store.get(&next).await.unwrap().unwrap().uid_base.unwrap();
    assert_ne!(next_uid, uid, "a deleted project's uid was recycled");
}

#[tokio::test]
async fn starting_without_an_engine_binary_fails_rather_than_reporting_running() {
    // There is no `wheel-engine` on PATH in the test environment. The interesting property is that
    // this surfaces as an error: a spawn failure reported as success would leave the API telling a
    // user their project is up.
    let (s, store, _d, _r) = sandbox();
    let id = Uuid::new_v4();
    store.upsert(&id, "s", "v").await.unwrap();

    let started = s.start(&id, &secrets()).await;
    assert!(
        started.is_err(),
        "start succeeded with no engine binary present"
    );
    assert_eq!(
        s.status(&id).await.unwrap(),
        Status::Stopped,
        "a project that failed to start must not read as running"
    );
}

/// The two limits that silently kill a build.
///
/// Agents developing Wheel run cargo and pnpm inside these sandboxes, so this is not a theoretical
/// concern — it is the workload. Both defaults were wrong before and both failures are the kind
/// nobody traces back to an rlimit: an allocation error deep inside a dependency, or a SIGKILL
/// days into a long-lived sandbox.
#[test]
fn build_killing_limits_are_off_by_default() {
    let (data, run) = (scratch(), scratch());
    let limits = wheel_engine::host::sandbox::process::Rlimits::from(&cfg(&data, &run));

    assert!(
        limits.address_space.is_none(),
        "RLIMIT_AS caps virtual address space, not resident memory. rustc reserves far more than \
         it commits, so any finite value here fails as an allocation error inside a dependency. \
         Real memory containment belongs to the cgroup."
    );
    assert!(
        limits.cpu.is_none(),
        "RLIMIT_CPU is cumulative CPU seconds, not a rate: a sandbox building for days would be \
         SIGKILLed with nothing connecting the death to the cause."
    );

    // Still bounded where bounding is safe.
    assert!(
        limits.nproc >= 2048,
        "cargo -j needs headroom, got {}",
        limits.nproc
    );
    assert!(
        limits.nofile >= 8192,
        "builds open many files, got {}",
        limits.nofile
    );
    assert!(
        limits.fsize >= 4 * 1024 * 1024 * 1024,
        "got {}",
        limits.fsize
    );
}
