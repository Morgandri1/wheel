// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Backend selection and state assembly.

use wheel_engine::host::config::{Backend, Config};

fn cfg(backend: Backend, data_dir: &str) -> Config {
    Config {
        bind_addr: "127.0.0.1:0".into(),
        secret: "host-secret-at-least-16-chars".into(),
        backend,
        data_dir: data_dir.into(),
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
        engine_base_url: "http://127.0.0.1:7000".into(),
        oauth_allowed_projects: Vec::new(),
        engine_disk_env: Vec::new(),
        script_exec: Default::default(),
        scratch_dir: std::env::temp_dir()
            .join(format!("wheel-scratch-test-{}", uuid::Uuid::new_v4()))
            .display()
            .to_string(),
    }
}

fn store_in(dir: &str) -> std::sync::Arc<wheel_engine::host::store::Store> {
    std::fs::create_dir_all(dir).unwrap();
    std::sync::Arc::new(
        wheel_engine::host::store::Store::open(&format!("{dir}/host.db")).expect("open store"),
    )
}

#[test]
fn the_process_backend_addresses_its_engine_by_unix_socket() {
    // Not a host:port. On a shared kernel every loopback port is reachable by every other tenant,
    // so a TCP endpoint here would undo the isolation the backend exists to provide.
    let dir = std::env::temp_dir().join(format!("wheel-boot-{}", uuid::Uuid::new_v4()));
    let dir = dir.to_str().unwrap();
    let sandbox = wheel_engine::host::build_sandbox(&cfg(Backend::Process, dir), store_in(dir))
        .expect("process");
    let base = sandbox.engine_base(&uuid::Uuid::new_v4());
    assert!(base.starts_with("unix://"), "got {base}");
    assert!(base.ends_with("engine.sock"), "got {base}");
    assert!(
        !base.contains("127.0.0.1"),
        "a loopback address leaked into the engine base: {base}"
    );
}

#[test]
fn the_external_backend_points_at_its_configured_engine() {
    let dir = std::env::temp_dir().join(format!("wheel-boot-{}", uuid::Uuid::new_v4()));
    let dir = dir.to_str().unwrap();
    let sandbox = wheel_engine::host::build_sandbox(&cfg(Backend::External, dir), store_in(dir))
        .expect("external");
    assert_eq!(
        sandbox.engine_base(&uuid::Uuid::new_v4()),
        "http://127.0.0.1:7000"
    );
}

#[tokio::test]
async fn build_state_opens_its_store_under_the_data_dir() {
    let dir = std::env::temp_dir().join(format!("wheel-host-boot-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();

    let state = wheel_engine::host::build_state(cfg(Backend::External, dir.to_str().unwrap()))
        .expect("state assembles");

    assert!(
        dir.join("host.db").exists(),
        "the store should be created under data_dir"
    );

    // And it is a working store, not just a file.
    let id = uuid::Uuid::new_v4();
    state
        .store
        .upsert(&id, "engine-secret", "vault")
        .await
        .unwrap();
    assert!(state.store.get(&id).await.unwrap().is_some());
}

#[cfg(unix)]
fn mode_of(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

#[cfg(unix)]
#[test]
fn boot_closes_a_database_an_earlier_host_left_readable() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("wheel-host-boot-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let files = ["host.db", "host.db-wal", "host.db-shm"].map(|name| dir.join(name));

    // Held open across the boot, as a host that died without checkpointing would leave the WAL.
    let earlier = rusqlite::Connection::open(&files[0]).unwrap();
    earlier.pragma_update(None, "journal_mode", "WAL").unwrap();
    earlier.execute_batch("CREATE TABLE kept (a TEXT)").unwrap();
    let chmod = |path: &std::path::Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
    };
    chmod(&dir, 0o755);
    for file in &files {
        chmod(file, 0o644);
    }

    wheel_engine::host::build_state(cfg(Backend::External, dir.to_str().unwrap()))
        .expect("state assembles");

    for file in &files {
        assert_eq!(mode_of(file), 0o600, "{}", file.display());
    }
    assert_eq!(mode_of(&dir), 0o711);
    drop(earlier);
    std::fs::remove_dir_all(&dir).ok();
}

#[cfg(unix)]
#[test]
fn boot_stops_tenants_listing_the_directories_their_own_sit_in() {
    use std::os::unix::fs::PermissionsExt;
    let root = std::env::temp_dir().join(format!("wheel-host-boot-{}", uuid::Uuid::new_v4()));
    let data = root.join("data");
    let run = root.join("run");
    let shared = [data.clone(), data.join("projects"), run.clone()];
    let mut config = cfg(Backend::Process, data.to_str().unwrap());
    config.run_dir = run.to_str().unwrap().into();

    // First boot, then a boot over directories an earlier host left listable.
    for left_open in [false, true] {
        if left_open {
            for dir in &shared {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        wheel_engine::host::build_state(config.clone()).expect("state assembles");
        for dir in &shared {
            assert_eq!(mode_of(dir), 0o711, "{}", dir.display());
        }
    }
    std::fs::remove_dir_all(&root).ok();
}

#[cfg(unix)]
#[test]
fn boot_closes_tenant_directories_an_earlier_host_left_open() {
    use std::os::unix::fs::PermissionsExt;
    let root = std::env::temp_dir().join(format!("wheel-host-boot-{}", uuid::Uuid::new_v4()));
    let data = root.join("data");
    let run = root.join("run");
    let mut config = cfg(Backend::Process, data.to_str().unwrap());
    config.run_dir = run.to_str().unwrap().into();

    let left_open = [
        (data.join("projects").join("listable"), 0o755),
        (data.join("projects").join("passable"), 0o711),
        (run.join("listable"), 0o755),
    ];
    for (dir, mode) in &left_open {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(*mode)).unwrap();
    }

    wheel_engine::host::build_state(config).expect("state assembles");

    for (dir, _) in &left_open {
        assert_eq!(mode_of(dir), 0o700, "{}", dir.display());
    }
    std::fs::remove_dir_all(&root).ok();
}

#[cfg(unix)]
#[test]
fn boot_closes_a_stray_copy_of_the_database_that_others_can_read() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("wheel-host-boot-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let copies = ["host.db.bak", "host.db-old", "host.db.migrating"].map(|name| dir.join(name));
    for copy in &copies {
        std::fs::write(copy, "kept").unwrap();
        std::fs::set_permissions(copy, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    wheel_engine::host::build_state(cfg(Backend::External, dir.to_str().unwrap()))
        .expect("a stray copy must not stop the host");

    for copy in &copies {
        assert_eq!(mode_of(copy), 0o600, "{}", copy.display());
        assert_eq!(std::fs::read_to_string(copy).unwrap(), "kept");
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[cfg(unix)]
#[tokio::test]
async fn a_first_boot_creates_the_database_closed() {
    // A umask that would leave new files readable, so it is the host that closes them.
    // SAFETY: umask only swaps a process attribute; it cannot fail.
    unsafe { libc::umask(0o022) };
    let dir = std::env::temp_dir().join(format!("wheel-host-boot-{}", uuid::Uuid::new_v4()));

    let state = wheel_engine::host::build_state(cfg(Backend::External, dir.to_str().unwrap()))
        .expect("state assembles");
    state
        .store
        .upsert(&uuid::Uuid::new_v4(), "engine-secret", "vault")
        .await
        .unwrap();

    for name in ["host.db", "host.db-wal", "host.db-shm"] {
        assert_eq!(mode_of(&dir.join(name)), 0o600, "{name}");
    }
    assert_eq!(mode_of(&dir), 0o711);
    std::fs::remove_dir_all(&dir).ok();
}

#[cfg(unix)]
#[test]
fn a_planted_scratch_parent_stops_the_host_at_boot() {
    let dir = std::env::temp_dir().join(format!("wheel-host-boot-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
    let mut config = cfg(Backend::Process, dir.to_str().unwrap());
    config.scratch_dir = dir.join("scratch").display().to_string();
    std::os::unix::fs::symlink(dir.join("elsewhere"), &config.scratch_dir).unwrap();

    let error = wheel_engine::host::build_state(config)
        .map(drop)
        .expect_err("a link where the parent belongs");

    assert!(format!("{error:#}").contains("scratch"), "{error:#}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn an_unwritable_data_dir_fails_loudly() {
    let err = wheel_engine::host::build_state(cfg(Backend::External, "/proc/nonexistent/nope"));
    assert!(
        err.is_err(),
        "an unopenable store must fail at boot, not at first write"
    );
}
