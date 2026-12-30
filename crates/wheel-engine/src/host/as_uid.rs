// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Ending a uid block's processes by uid, never by pid. A pid read from /proc may be reused by
//! another tenant before root's signal lands; a forked child that has become a block uid can
//! signal only that uid's own processes, so a reused pid is out of its reach (adversary L1, D-1).

use std::ops::Range;
use std::path::Path;
use std::time::{Duration, Instant};

/// How a forked child ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Ended {
    Exited(i32),
    Killed(i32),
    /// fork or waitpid failed with this errno; no other child of the host was reaped.
    NotRun(i32),
}

/// Runs `f` in a forked child; reports how it ended. `f` must make raw syscalls only.
pub fn in_child(f: impl FnOnce() -> i32) -> Ended {
    // SAFETY: the child makes raw syscalls only and leaves with `_exit`.
    in_child_with(|| unsafe { libc::fork() }, f)
}

fn in_child_with(fork: impl FnOnce() -> libc::pid_t, f: impl FnOnce() -> i32) -> Ended {
    let pid = fork();
    if pid < 0 {
        return Ended::NotRun(errno());
    }
    if pid == 0 {
        unsafe { libc::_exit(f()) };
    }
    let mut status = 0;
    // SAFETY: waits for the child just forked, by its own pid (never -1, which reaps any child).
    while unsafe { libc::waitpid(pid, &mut status, 0) } < 0 {
        let e = errno();
        if e != libc::EINTR {
            return Ended::NotRun(e);
        }
    }
    if libc::WIFEXITED(status) {
        Ended::Exited(libc::WEXITSTATUS(status))
    } else {
        Ended::Killed(libc::WTERMSIG(status))
    }
}

fn errno() -> i32 {
    // SAFETY: reads the thread's errno.
    unsafe { *libc::__errno_location() }
}

/// For a forked child: becomes `uid` and sends `sig` to every process it may signal, i.e.
/// exactly those whose real or saved uid is `uid`. Without CAP_SETUID nothing is signalled.
pub fn signal_all(uid: u32, sig: i32) -> i32 {
    // SAFETY: plain syscalls in a forked child; setresuid failing leaves us unchanged and we
    // return before any kill.
    unsafe {
        if libc::setgroups(0, std::ptr::null()) != 0 || libc::setresuid(uid, uid, uid) != 0 {
            return 1;
        }
        libc::kill(-1, sig);
    }
    0
}

/// The block uids live processes run under (real, effective or saved), each once.
pub fn block_uids(proc_root: &Path, block: &Range<u32>) -> std::collections::BTreeSet<u32> {
    let Ok(dir) = std::fs::read_dir(proc_root) else {
        return Default::default();
    };
    dir.flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.parse::<i32>().is_ok())
        })
        .filter_map(|e| std::fs::read_to_string(e.path().join("status")).ok())
        .flat_map(|status| {
            status
                .lines()
                .find_map(|l| l.strip_prefix("Uid:"))
                .unwrap_or_default()
                .split_whitespace()
                .take(3)
                .filter_map(|v| v.parse::<u32>().ok())
                .filter(|u| block.contains(u))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Ends every process of `block`: SIGTERM as each block uid, up to `grace` for them to go, then
/// SIGKILL as each, rescanned, since one that forks leaves a child no earlier scan saw. Succeeds
/// only once [`super::migrate::block_process`] finds nothing; otherwise names a survivor. Root
/// and the caller's own uid are never taken on: `kill(-1)` as either would reach far beyond the
/// block.
pub fn end_block(proc_root: &Path, base: u32, stride: u32, grace: Duration) -> anyhow::Result<()> {
    let block = base..base.saturating_add(stride);
    // SAFETY: no arguments, cannot fail.
    let me = unsafe { libc::geteuid() };
    let send = |sig| {
        for uid in block_uids(proc_root, &block) {
            if uid != 0 && uid != me {
                let _ = in_child(|| signal_all(uid, sig));
            }
        }
    };
    let quiet = || super::migrate::block_process(proc_root, base, stride);
    if quiet()?.is_none() {
        return Ok(());
    }
    send(libc::SIGTERM);
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if quiet()?.is_none() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let Some(pid) = quiet()? else {
            return Ok(());
        };
        anyhow::ensure!(
            Instant::now() < deadline,
            "pid {pid} of uid block {base} survived SIGKILL"
        );
        send(libc::SIGKILL);
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_fork_reports_not_run_and_reaps_no_other_child() {
        let mut other = std::process::Command::new("sleep")
            .arg("0")
            .spawn()
            .expect("spawn");
        std::thread::sleep(Duration::from_millis(200));
        let failed = || {
            // SAFETY: sets this thread's errno as a failing fork would.
            unsafe { *libc::__errno_location() = libc::EAGAIN };
            -1
        };
        assert_eq!(in_child_with(failed, || 0), Ended::NotRun(libc::EAGAIN));
        // waitpid(-1) would have reaped it, and this wait would then fail with ECHILD.
        assert!(other.wait().expect("still ours to reap").success());
    }

    fn fake_proc(entries: &[(&str, String)]) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("as-uid-{}", uuid::Uuid::new_v4()));
        for (pid, status) in entries {
            std::fs::create_dir_all(root.join(pid)).unwrap();
            std::fs::write(root.join(pid).join("status"), status).unwrap();
        }
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn a_quiet_block_ends_at_once() {
        let proc = fake_proc(&[("10", "State:\tS\nUid:\t7\t7\t7\t7\n".into())]);
        end_block(
            &proc,
            crate::host::config::PROBE_BLOCK_BASE,
            64,
            Duration::from_secs(5),
        )
        .expect("nothing to end");
        std::fs::remove_dir_all(proc).unwrap();
    }

    /// The listed pid is this test's own; were it ever signalled by pid the test would die.
    /// Unprivileged, becoming the block uid fails, so nothing is sent and the survivor is named.
    /// As root the signals go as uids of the reserved probe block, which no tenant ever holds.
    #[test]
    fn a_survivor_is_named_and_never_signalled_by_pid() {
        let base = crate::host::config::PROBE_BLOCK_BASE;
        let me = std::process::id().to_string();
        let proc = fake_proc(&[(
            me.as_str(),
            format!("State:\tS\nUid:\t{base}\t{base}\t{base}\t{base}\n"),
        )]);
        let e = end_block(&proc, base, 64, Duration::from_millis(200)).unwrap_err();
        assert!(e.to_string().contains(&format!("pid {me}")), "{e}");
        std::fs::remove_dir_all(proc).unwrap();
    }

    /// Real processes of the block: one at a slot uid, one at the engine uid that ignores
    /// SIGTERM, as a pre-split agent could. Both end before the call returns, so nothing of the
    /// block is alive when the migration's check runs.
    #[test]
    fn as_root_every_process_of_the_block_ends_before_it_returns() {
        if crate::host::skip_unless_root() {
            return;
        }
        use std::os::unix::process::CommandExt;
        let base = 61_312;
        let spawn = |uid: u32, script: &str| {
            std::process::Command::new("sh")
                .args(["-c", script])
                .uid(uid)
                .gid(uid)
                .spawn()
                .expect("spawn as a block uid")
        };
        let mut slot = spawn(base + 2, "exec sleep 30");
        let mut stubborn = spawn(base, "trap '' TERM; exec sleep 30");
        std::thread::sleep(Duration::from_millis(300));
        let proc = Path::new("/proc");
        assert!(super::super::migrate::block_process(proc, base, 64)
            .unwrap()
            .is_some());

        end_block(proc, base, 64, Duration::from_millis(500)).expect("the block ends");

        assert_eq!(
            super::super::migrate::block_process(proc, base, 64).unwrap(),
            None
        );
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(slot.wait().unwrap().signal(), Some(libc::SIGTERM));
        assert_eq!(stubborn.wait().unwrap().signal(), Some(libc::SIGKILL));
    }
}
