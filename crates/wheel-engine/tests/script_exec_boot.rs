// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! What the binary says at boot about `WHEEL_SCRIPT_EXEC`.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

fn engine(dir: &Path, script_exec: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wheel-engine"));
    cmd.env_clear()
        .env("WHEEL_PROJECT_ID", uuid::Uuid::new_v4().to_string())
        .env("WHEEL_ENGINE_SECRET", "script-exec-boot-secret")
        .env("WHEEL_DATA_DIR", dir.join("data"))
        .env(
            "WHEEL_LISTEN",
            format!("unix://{}", dir.join("s").display()),
        )
        .env("WHEEL_SCRIPT_EXEC", script_exec)
        .env("WHEEL_ISOLATION", "shared_uid")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn scratch() -> std::path::PathBuf {
    let dir = std::path::PathBuf::from(format!(
        "/tmp/we-se-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    std::fs::create_dir_all(dir.join("data")).unwrap();
    dir
}

#[test]
fn a_junk_value_stops_the_boot_and_names_the_variable() {
    let dir = scratch();
    let out = engine(&dir, "yes").output().expect("running wheel-engine");
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("WHEEL_SCRIPT_EXEC=\"yes\""), "{said}");
}

#[test]
fn trusted_is_announced_at_warn_level_on_boot() {
    let dir = scratch();
    let mut child = engine(&dir, "trusted")
        .stderr(Stdio::null())
        .spawn()
        .expect("spawning wheel-engine");
    let stdout = child.stdout.take().unwrap();
    let (found, wait) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut seen = String::new();
        let mut lines = BufReader::new(stdout.take(1 << 20)).lines();
        while let Some(Ok(line)) = lines.next() {
            seen += &line;
            seen.push('\n');
            // The refusal follows the announcement: this engine's own uid owns its data.
            if line.contains("trusted script runs will be refused") {
                let _ = found.send(Ok(seen));
                return;
            }
        }
        let _ = found.send(Err(seen));
    });
    let line = wait.recv_timeout(Duration::from_secs(60));
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);

    let said = line.expect("no output in time").expect("both warn lines");
    let announced = said
        .lines()
        .find(|l| {
            l.contains(
                "script execution is trusted: a script can read the project's secrets and every \
                 sibling node's files, and so can any agent allowed to write scripts",
            )
        })
        .expect("the announcement");
    assert!(announced.contains("WARN"), "{announced}");
}
