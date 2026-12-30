//! The `wheel-engine` binary's own answers when it is given a uid block.
#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::process::{Command, Output};

/// A data directory whose database exists, and the uid this test runs as.
struct Sandbox {
    data: PathBuf,
    uid: u32,
}

impl Sandbox {
    /// `None` as root: no block starts at uid 0.
    fn new() -> Option<Self> {
        // SAFETY: takes no arguments and cannot fail.
        let uid = unsafe { libc::geteuid() };
        if uid == 0 {
            eprintln!("skipped: needs to run as a non-root user");
            return None;
        }
        let data = std::env::temp_dir().join(format!("wheel-boot-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(data.join("engine-tmp")).unwrap();
        let data = data.canonicalize().unwrap();
        drop(wheel_kernel::db::open(&data.join("wheel.db")).unwrap());
        Some(Self { data, uid })
    }

    /// The engine with a block of this test's uid and nothing else in its environment.
    fn engine(&self) -> Command {
        let mut engine = Command::new(env!("CARGO_BIN_EXE_wheel-engine"));
        engine
            .env_clear()
            .env("WHEEL_DATA_DIR", &self.data)
            .env("WHEEL_UID_BASE", self.uid.to_string())
            .env("WHEEL_UID_STRIDE", "64");
        engine
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.data).ok();
    }
}

fn said(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Without SETUID and SETGID it could not run a node as anyone else, so it does not run at all.
#[test]
fn a_split_engine_without_the_capabilities_refuses_to_boot() {
    let Some(sandbox) = Sandbox::new() else {
        return;
    };
    let out = sandbox
        .engine()
        .env("WHEEL_PROJECT_ID", uuid::Uuid::new_v4().to_string())
        .env("WHEEL_ENGINE_SECRET", "0123456789abcdef0123")
        .env(
            "WHEEL_LISTEN",
            format!("unix://{}", sandbox.data.join("engine.sock").display()),
        )
        .env("WHEEL_SCRATCH_DIR", sandbox.data.join("scratch"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", said(&out));
    let said = said(&out);
    assert!(said.contains("capabilities_wrong"), "{said}");
    assert_eq!(
        said.lines()
            .filter(|l| l.starts_with("wheel-engine:"))
            .count(),
        1
    );
}

#[test]
fn the_migration_check_needs_no_secret_and_no_vault_key() {
    let Some(sandbox) = Sandbox::new() else {
        return;
    };
    let out = sandbox
        .engine()
        .args(["--migrate-uids", "--check"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", said(&out));
}

/// This test's own process holds the block's uid, so the run stops at the quiet-block check,
/// which is past everything it reads from the environment.
#[test]
fn the_migration_needs_no_secret_and_no_vault_key() {
    let Some(sandbox) = Sandbox::new() else {
        return;
    };
    let out = sandbox.engine().arg("--migrate-uids").output().unwrap();
    let said = said(&out);
    assert!(said.contains("uid_block_busy"), "{said}");
}
