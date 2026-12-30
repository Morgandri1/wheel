//! `docker/entrypoint.sh`, engine role, started unprivileged (finding 070). The script is run
//! with `echo` in place of tini, so no engine is ever started.

use std::process::{Command, Output};

fn engine_role(uid_base: Option<&str>) -> Output {
    let script = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docker/entrypoint.sh"
    ))
    .unwrap();
    assert!(script.contains("/usr/bin/tini"));
    let mut sh = Command::new("/bin/sh");
    sh.args(["-c", &script.replace("/usr/bin/tini", "echo")])
        .env_remove("WHEEL_UID_BASE")
        .env("WHEEL_ROLE", "engine");
    if let Some(base) = uid_base {
        sh.env("WHEEL_UID_BASE", base);
    }
    sh.output().unwrap()
}

/// Root is handed to `engine-entry` instead, which this cannot stand in for.
fn unprivileged() -> bool {
    // SAFETY: takes no arguments and cannot fail.
    let root = unsafe { libc::geteuid() } == 0;
    if root {
        eprintln!("skipped: needs a non-root user");
    }
    !root
}

#[test]
fn an_unprivileged_start_with_a_uid_block_is_refused() {
    if !unprivileged() {
        return;
    }
    let out = engine_role(Some("10001"));
    let why = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{why}");
    assert!(why.contains("WHEEL_UID_BASE is set"), "{why}");
    assert!(out.stdout.is_empty(), "the engine was started");
}

#[test]
fn an_unprivileged_start_without_a_block_runs_the_engine() {
    if !unprivileged() {
        return;
    }
    for base in [None, Some("")] {
        let out = engine_role(base);
        assert!(out.status.success(), "{base:?}: {out:?}");
        let started = String::from_utf8_lossy(&out.stdout);
        assert!(started.contains("wheel-engine"), "{base:?}: {started}");
    }
}
