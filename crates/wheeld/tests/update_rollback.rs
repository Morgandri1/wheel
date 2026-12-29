// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! A build that never proved healthy is put back before this daemon serves
//! anything (docs/proposals/auto-update.md, "Rollback").
//!
//! Against the real binary, because the claim is about what happens BEFORE the
//! runtime exists: the rollback runs on the way into `cli_main`, so a build that
//! would crash while starting the runtime, opening the data directory or
//! migrating the API's database still undoes itself. No function inside the
//! daemon can prove that about the daemon's own startup order.
//!
//! It also pins the exit code the native systemd unit restarts on (75), which is
//! the seam `infra/vps/systemd/wheeld.service` depends on.

use std::path::{Path, PathBuf};
use std::process::Command;

struct Box_ {
    root: PathBuf,
    data: PathBuf,
    bin: PathBuf,
}

impl Drop for Box_ {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.root).ok();
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.email=t@example.test",
            "-c",
            "user.name=t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A deployment shaped like the VPS kit's: a checkout, a bin dir holding this
/// generation and the one it replaced, and a data dir.
fn deployment() -> (Box_, String) {
    let root = std::env::temp_dir().join(format!("wheeld-rb-{}", uuid::Uuid::new_v4()));
    let (repo, bin, data, staging) = (
        root.join("src"),
        root.join("bin"),
        root.join("data"),
        root.join("staging"),
    );
    for d in [&repo, &bin, &data, &staging] {
        std::fs::create_dir_all(d).unwrap();
    }
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("Cargo.toml"), "[workspace]\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "first"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);

    // The generation that was installed, and the one it replaced.
    for name in ["wheeld", "wheel"] {
        std::fs::write(bin.join(name), format!("new {name}")).unwrap();
        std::fs::write(bin.join(format!("{name}.prev")), format!("old {name}")).unwrap();
    }
    (Box_ { root, data, bin }, head)
}

/// `attempts: 1` is a build that has booted once already without ever saying it
/// was healthy — it crashed, or it was killed, on its first try.
fn pending_marker(data: &Path, to: &str, attempts: u32) {
    let dir = data.join("update");
    std::fs::create_dir_all(&dir).unwrap();
    let marker = serde_json::json!({
        "pending": {
            "from": "c".repeat(40),
            "to": to,
            "by": {"kind": "operator"},
            "components": ["engine"],
            "attempts": attempts,
            "at": 0
        }
    });
    std::fs::write(
        dir.join("state.json"),
        serde_json::to_vec_pretty(&marker).unwrap(),
    )
    .unwrap();
}

fn spawn(b: &Box_, restart: &str) -> std::process::Child {
    daemon(b, restart, "127.0.0.1:0")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("wheeld runs")
}

fn daemon(b: &Box_, restart: &str, bind: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_wheeld"));
    command
        .args(["--data-dir", b.data.to_str().unwrap(), "--bind", bind])
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", b.root.to_str().unwrap())
        .env("WHEEL_AUTO_UPDATE", "prompt")
        .env("WHEEL_UPDATE_REPO", b.root.join("src"))
        .env("WHEEL_UPDATE_BIN_DIR", &b.bin)
        .env("WHEEL_UPDATE_STAGING", b.root.join("staging"))
        .env("WHEEL_UPDATE_RESTART", restart);
    command
}

/// Bounded, because the regression this guards against is a daemon that keeps
/// SERVING after a rollback. Waiting for it to exit would hang forever, and a
/// gate that hangs tells whoever reads CI far less than one that fails.
fn exit_code_within(mut child: std::process::Child, secs: u64) -> Option<i32> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        match child.try_wait().expect("wait") {
            Some(status) => return status.code(),
            None if std::time::Instant::now() >= deadline => {
                child.kill().ok();
                child.wait().ok();
                return None;
            }
            None => std::thread::sleep(std::time::Duration::from_millis(100)),
        }
    }
}

fn state(b: &Box_) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(b.data.join("update/state.json")).unwrap()).unwrap()
}

#[test]
fn a_build_that_never_proved_healthy_is_put_back_before_the_daemon_serves() {
    let (b, head) = deployment();
    // This process IS the build the marker installed: an unstamped cargo build
    // reads its own commit from the checkout, which is the documented fallback.
    pending_marker(&b.data, &head, 1);

    let code = exit_code_within(spawn(&b, "exit"), 60);

    assert_eq!(
        code,
        Some(75),
        "a rolled-back daemon must exit 75 for the unit to restart it, not carry on serving the \
         build it just put back"
    );
    assert_eq!(
        std::fs::read_to_string(b.bin.join("wheeld")).unwrap(),
        "old wheeld",
        "the binary that never proved healthy is still installed"
    );
    assert_eq!(
        std::fs::read_to_string(b.bin.join("wheel")).unwrap(),
        "old wheel"
    );

    let state = state(&b);
    assert!(state["pending"].is_null(), "no marker survives a rollback");
    assert_eq!(
        state["bad"][0], head,
        "and that commit is never offered again"
    );
    assert_eq!(state["history"][0]["outcome"]["outcome"], "rolled_back");
}

/// The first boot of a new build is not a rollback: it gets its chance, and the
/// attempt is counted so a second boot without a confirm is.
#[test]
fn a_first_boot_is_given_its_chance_rather_than_rolled_back() {
    let (b, head) = deployment();
    pending_marker(&b.data, &head, 0);

    // Nothing to serve against here, so the daemon is stopped once it has made
    // its boot decision; what matters is that it did not roll back.
    let mut child = spawn(&b, "exit");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let counted = loop {
        if std::time::Instant::now() >= deadline {
            break false;
        }
        if state(&b)["pending"]["attempts"] == 1 {
            break true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    child.kill().ok();
    child.wait().ok();

    assert!(
        counted,
        "this boot was not counted, so a crash now would not be seen as one"
    );
    assert_eq!(
        std::fs::read_to_string(b.bin.join("wheeld")).unwrap(),
        "new wheeld",
        "a first boot must not roll back"
    );
}

const NEWER: &str = "+from_a_newer_build";

fn write_state(data: &Path, state: serde_json::Value) {
    let dir = data.join("update");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("state.json"), serde_json::to_vec(&state).unwrap()).unwrap();
}

/// The newer build's environment names a flag the older one has never heard of.
#[test]
fn a_rollback_starts_the_previous_build_with_the_flags_it_last_served_with() {
    use std::os::unix::fs::PermissionsExt;
    let (b, head) = deployment();
    let previous = b.bin.join("wheeld.prev");
    std::fs::write(
        &previous,
        "#!/bin/sh\nprintf %s \"$WHEEL_FLAGS\" > \"$HOME/got\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&previous, std::fs::Permissions::from_mode(0o755)).unwrap();
    pending_marker(&b.data, &head, 1);
    let mut state_file = state(&b);
    state_file["last_start"] =
        serde_json::json!({"sha": "c".repeat(40), "wheel_flags": "-kept_value"});
    write_state(&b.data, state_file);

    let child = daemon(&b, "exec", "127.0.0.1:0")
        .env("WHEEL_FLAGS", NEWER)
        .spawn()
        .expect("wheeld runs");

    assert_eq!(exit_code_within(child, 60), Some(0));
    assert_eq!(
        std::fs::read_to_string(b.root.join("got")).unwrap(),
        "-kept_value"
    );
    assert_eq!(state(&b)["rolled_back_over"], NEWER);
}

/// Under systemd the restored build gets the unit's environment, newer value and all.
#[test]
fn a_restored_build_serves_although_the_environment_still_names_the_newer_flag() {
    let (b, head) = deployment();
    write_state(
        &b.data,
        serde_json::json!({
            "rolled_back_over": NEWER,
            "last_start": {"sha": head, "wheel_flags": ""},
        }),
    );
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut child = daemon(&b, "exit", &format!("127.0.0.1:{port}"))
        .env("WHEEL_FLAGS", NEWER)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("wheeld runs");

    // A start is recorded once the daemon answers its own health check.
    let recorded = serde_json::json!({"sha": head, "wheel_flags": ""});
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let mut served = false;
    while !served && std::time::Instant::now() < deadline && child.try_wait().unwrap().is_none() {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let now = state(&b);
        served = now["last_start"] == recorded && !now["checked_at"].is_null();
    }
    let alive = child.try_wait().unwrap().is_none();
    child.kill().ok();
    child.wait().ok();
    assert!(alive, "the restored build did not stay up");

    // A value changed since the rollback is the operator's, and fails as typed.
    let child = daemon(&b, "exit", "127.0.0.1:0")
        .env("WHEEL_FLAGS", "+typed_since")
        .spawn()
        .expect("wheeld runs");
    let code = exit_code_within(child, 60);
    assert!(code.is_some_and(|c| c != 0 && c != 75), "got {code:?}");
}
