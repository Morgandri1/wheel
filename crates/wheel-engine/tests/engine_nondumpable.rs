// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! A same-uid process must not be able to read the engine's `/proc` entries: every agent is one,
//! and the engine's exec-time environment holds its secret and vault key.

#![cfg(target_os = "linux")]

use std::os::unix::{fs::MetadataExt, process::CommandExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Spawned {
    child: Child,
    dir: PathBuf,
}

impl Drop for Spawned {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Spawned {
    fn proc(&self, entry: &str) -> PathBuf {
        Path::new("/proc")
            .join(self.child.id().to_string())
            .join(entry)
    }
}

/// The real binary, started with a core limit it has to lower, and returned once it serves.
fn engine() -> Spawned {
    let dir = PathBuf::from(format!(
        "/tmp/we-nd-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    std::fs::create_dir_all(dir.join("data")).unwrap();
    let socket = dir.join("engine.sock");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wheel-engine"));
    cmd.env_clear()
        .env("WHEEL_ISOLATION", "shared_uid")
        .env("WHEEL_PROJECT_ID", uuid::Uuid::new_v4().to_string())
        .env("WHEEL_ENGINE_SECRET", "nondumpable-engine-secret")
        .env("WHEEL_DATA_DIR", dir.join("data"))
        .env("WHEEL_LISTEN", format!("unix://{}", socket.display()))
        .stdout(Stdio::null());
    // SAFETY: getrlimit and setrlimit are async-signal-safe and allocate nothing.
    unsafe {
        cmd.pre_exec(|| {
            let mut core = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            libc::getrlimit(libc::RLIMIT_CORE, &mut core);
            core.rlim_cur = core.rlim_max;
            libc::setrlimit(libc::RLIMIT_CORE, &core);
            Ok(())
        });
    }
    let mut engine = Spawned {
        child: cmd.spawn().expect("spawning wheel-engine"),
        dir,
    };

    let deadline = Instant::now() + Duration::from_secs(60);
    while std::os::unix::net::UnixStream::connect(&socket).is_err() {
        if let Some(status) = engine.child.try_wait().unwrap() {
            panic!("wheel-engine exited before serving: {status}");
        }
        assert!(Instant::now() < deadline, "wheel-engine never listened");
        std::thread::sleep(Duration::from_millis(20));
    }
    engine
}

#[test]
fn a_same_uid_process_cannot_read_the_engines_environment_or_descriptors() {
    // Root reads these whatever the engine does, so a pass or failure as root would mean nothing.
    // SAFETY: geteuid takes no arguments and cannot fail.
    assert_ne!(unsafe { libc::geteuid() }, 0, "run this test as non-root");

    let engine = engine();

    // The kernel hands a non-dumpable process's entries to root.
    let owner = std::fs::metadata(engine.proc("environ")).unwrap().uid();
    assert_eq!(owner, 0, "the engine is still dumpable");

    for refused in [
        std::fs::read(engine.proc("environ")).map(drop),
        std::fs::read_dir(engine.proc("fd")).map(drop),
        std::fs::read_link(engine.proc("fd/0")).map(drop),
        std::fs::File::open(engine.proc("mem")).map(drop),
    ] {
        let error = refused.expect_err("a same-uid read succeeded");
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    }

    let limits = std::fs::read_to_string(engine.proc("limits")).unwrap();
    let core: Vec<&str> = limits
        .lines()
        .find_map(|l| l.strip_prefix("Max core file size"))
        .expect("a core limit line")
        .split_whitespace()
        .collect();
    assert_eq!(&core[..2], ["0", "0"], "the engine can still dump core");
}

/// The control: the same read of an ordinary same-uid process succeeds, so the refusal above is
/// the engine's doing and not this host's.
#[test]
fn an_ordinary_same_uid_process_is_readable_here() {
    let other = Spawned {
        child: Command::new("sleep").arg("30").spawn().unwrap(),
        dir: PathBuf::from("/nonexistent"),
    };
    std::fs::read(other.proc("environ")).expect("same-uid environ is readable by default");
}
