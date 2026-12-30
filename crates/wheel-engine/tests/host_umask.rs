// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Whatever the host creates later, with or without a mode of its own, is not readable by tenants.

#![cfg(target_os = "linux")]

use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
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
        script_exec: Default::default(),
        scratch_dir: format!("{data_dir}/scratch"),
        engine_disk_env: Vec::new(),
    }
}

/// Sets this test binary's own umask, which the other test here does not depend on: it gives its
/// child one explicitly.
#[tokio::test]
async fn a_file_created_after_boot_is_closed_to_group_and_other() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("wheel-host-umask-{}", uuid::Uuid::new_v4()));
    wheel_engine::host::close_new_files();
    let _state = wheel_engine::host::build_state(cfg(Backend::External, dir.to_str().unwrap()))
        .expect("state assembles");

    let later = dir.join("later");
    std::fs::write(&later, "").unwrap();
    let mode = std::fs::metadata(&later).unwrap().permissions().mode();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn the_running_host_creates_files_closed_to_group_and_other() {
    let dir = std::env::temp_dir().join(format!("wheel-host-umask-{}", uuid::Uuid::new_v4()));
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wheel-host"));
    cmd.env_clear()
        .env("WHEEL_HOST_SECRET", "umask-test-host-secret")
        .env("SANDBOX_BACKEND", "external")
        .env("WHEEL_ENV", "dev")
        .env("WHEEL_DATA_DIR", &dir)
        .env("BIND_ADDR", "127.0.0.1:0")
        .stdout(Stdio::null());
    // Start it open, so the mask it ends with is its own doing.
    // SAFETY: one async-signal-safe call between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            libc::umask(0o022);
            Ok(())
        });
    }
    let mut host = cmd.spawn().expect("spawning wheel-host");

    let deadline = Instant::now() + Duration::from_secs(60);
    while !dir.join("host.db").exists() && Instant::now() < deadline {
        if host.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let status = std::fs::read_to_string(format!("/proc/{}/status", host.id()));
    let booted = dir.join("host.db").exists();
    let _ = host.kill();
    let _ = host.wait();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(booted, "wheel-host never opened its database");
    let status = status.unwrap();
    let umask = status
        .lines()
        .find_map(|l| l.strip_prefix("Umask:"))
        .expect("a Umask line");
    assert_eq!(umask.trim(), "0077");
}
