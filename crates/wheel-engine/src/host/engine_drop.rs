// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! How the host (root) becomes a project's engine between fork and exec (plan H3).
//!
//! The engine runs as `base`, the first uid of the project's block, and keeps exactly
//! `CAP_SETUID` and `CAP_SETGID` as ambient capabilities so it can drop each node's children to that
//! node's uid. [`super::seccomp`] confines those two capabilities to the block.
//!
//! Order matters and is not interchangeable:
//! 1. trim the bounding set to SETUID/SETGID while still root (`CAP_SETPCAP` goes with the uid);
//! 2. `setgroups([])`, so no host group survives;
//! 3. `PR_SET_KEEPCAPS`, then `setresgid`/`setresuid` to `base` on all three ids;
//! 4. verify the ids, then `capset` permitted, effective and inheritable to SETUID|SETGID;
//! 5. raise both as ambient, so they survive `execve` for a non-root uid;
//! 6. `no_new_privs`, which also lets an unprivileged process install the filter.
//!
//! The caller sets rlimits after this and installs the seccomp filter last.

use std::io;

const CAP_SETGID: u32 = 6;
const CAP_SETUID: u32 = 7;
const KEPT: u32 = (1 << CAP_SETGID) | (1 << CAP_SETUID);
const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
/// Upper bound on capability numbers to clear from the bounding set; unknown ones answer EINVAL.
const CAP_SCAN_LIMIT: u32 = 64;

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: libc::c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

fn check(rc: libc::c_int) -> io::Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn refuse(what: &'static str) -> io::Error {
    io::Error::other(what)
}

/// Turns the calling process (root, in a `pre_exec` closure) into the engine for the block at
/// `base`. Async-signal-safe: raw syscalls only, no allocation.
/// `CLOSE_RANGE_CLOEXEC` (linux/close_range.h): mark rather than close, so the fd std uses to
/// report an exec failure still works.
const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;

/// Every open fd from `first` up to the HARD `RLIMIT_NOFILE` gets `FD_CLOEXEC`, one `fcntl` each:
/// the fallback for kernels before 5.11, which lack `close_range` (adversary on adf02fcb). The
/// hard limit, because an fd opened before the soft limit was lowered can sit above it (FD-1);
/// the kernel caps the hard limit at `fs.nr_open`, so the loop stays finite.
/// Async-signal-safe: no `/proc` walk, no allocation.
pub(crate) fn mark_cloexec_from(first: libc::c_int) -> io::Result<()> {
    // SAFETY: raw syscalls on plain values and a stack struct.
    unsafe {
        let mut lim: libc::rlimit = std::mem::zeroed();
        check(libc::getrlimit(libc::RLIMIT_NOFILE as _, &mut lim))?;
        let end = lim.rlim_max.min(libc::c_int::MAX as libc::rlim_t) as libc::c_int;
        for fd in first..end {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags < 0 {
                continue;
            }
            check(libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC))?;
        }
    }
    Ok(())
}

pub fn become_engine(base: u32) -> io::Result<()> {
    // SAFETY: raw syscalls on plain values and stack structs.
    unsafe {
        // Nothing the host holds open reaches the engine, whatever flags it was opened with; and
        // no core dump of the engine, which holds the project's secrets (adversary notes).
        if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, CLOSE_RANGE_CLOEXEC) != 0 {
            if *libc::__errno_location() != libc::ENOSYS {
                return Err(io::Error::last_os_error());
            }
            mark_cloexec_from(3)?;
        }
        let no_core = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        check(libc::setrlimit(libc::RLIMIT_CORE as _, &no_core))?;
        for cap in 0..CAP_SCAN_LIMIT {
            if cap == CAP_SETUID || cap == CAP_SETGID {
                continue;
            }
            if libc::prctl(libc::PR_CAPBSET_DROP, cap as libc::c_ulong, 0, 0, 0) != 0
                && *libc::__errno_location() != libc::EINVAL
            {
                return Err(io::Error::last_os_error());
            }
        }
        check(libc::setgroups(0, std::ptr::null()))?;
        check(libc::prctl(libc::PR_SET_KEEPCAPS, 1, 0, 0, 0))?;
        check(libc::setresgid(base, base, base))?;
        check(libc::setresuid(base, base, base))?;

        let (mut r, mut e, mut s) = (0, 0, 0);
        check(libc::getresuid(&mut r, &mut e, &mut s))?;
        if (r, e, s) != (base, base, base) {
            return Err(refuse("uid did not drop to the engine's"));
        }
        check(libc::getresgid(&mut r, &mut e, &mut s))?;
        if (r, e, s) != (base, base, base) {
            return Err(refuse("gid did not drop to the engine's"));
        }
        let mut groups = [0 as libc::gid_t; 1];
        if libc::getgroups(1, groups.as_mut_ptr()) != 0 {
            return Err(refuse("supplementary groups survived the drop"));
        }

        let mut header = CapHeader {
            version: LINUX_CAPABILITY_VERSION_3,
            pid: 0,
        };
        let data = [
            CapData {
                effective: KEPT,
                permitted: KEPT,
                inheritable: KEPT,
            },
            CapData::default(),
        ];
        check(libc::syscall(libc::SYS_capset, &mut header, data.as_ptr()) as libc::c_int)?;
        for cap in [CAP_SETUID, CAP_SETGID] {
            check(libc::prctl(
                libc::PR_CAP_AMBIENT,
                libc::PR_CAP_AMBIENT_RAISE as libc::c_ulong,
                cap as libc::c_ulong,
                0,
                0,
            ))?;
        }
        check(libc::prctl(libc::PR_SET_KEEPCAPS, 0, 0, 0, 0))?;
        check(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    /// The pre-5.11 fallback marks an fd opened without close-on-exec, and skips gaps. In a
    /// child, at fixed fds, so it neither depends on the order other test threads open and close
    /// fds nor marks theirs.
    #[test]
    fn the_close_range_fallback_marks_every_open_fd_close_on_exec() {
        // SAFETY: the child runs only raw, async-signal-safe syscalls and _exits; the parent
        // waits on that child's own pid.
        unsafe {
            let pid = libc::fork();
            assert!(pid >= 0);
            if pid == 0 {
                let (a, gap, b) = (900, 901, 902);
                let mut lim: libc::rlimit = std::mem::zeroed();
                libc::getrlimit(libc::RLIMIT_NOFILE as _, &mut lim);
                lim.rlim_cur = lim.rlim_max;
                libc::setrlimit(libc::RLIMIT_NOFILE as _, &lim);
                let plain = |fd| libc::dup2(1, fd) == fd && libc::fcntl(fd, libc::F_SETFD, 0) == 0;
                let marked = |fd| libc::fcntl(fd, libc::F_GETFD) & libc::FD_CLOEXEC != 0;
                let ok = plain(a)
                    && plain(b)
                    && libc::fcntl(gap, libc::F_GETFD) == -1
                    && !marked(a)
                    && !marked(b)
                    && mark_cloexec_from(a).is_ok()
                    && marked(a)
                    && marked(b);
                libc::_exit(if ok { 0 } else { 1 });
            }
            let mut status = 0;
            assert_eq!(libc::waitpid(pid, &mut status, 0), pid);
            assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
        }
    }

    /// An fd above the soft limit, opened before the limit was lowered, is marked too (FD-1).
    /// In a child, so the lowered limit touches no other test.
    #[test]
    fn the_fallback_reaches_an_fd_above_a_lowered_soft_limit() {
        // SAFETY: the child runs only raw, async-signal-safe syscalls and _exits; the parent
        // waits on that child's own pid.
        unsafe {
            let pid = libc::fork();
            assert!(pid >= 0);
            if pid == 0 {
                let high = 200;
                let mut low: libc::rlimit = std::mem::zeroed();
                libc::getrlimit(libc::RLIMIT_NOFILE as _, &mut low);
                low.rlim_cur = 64;
                let ok = libc::dup2(1, high) == high
                    && libc::fcntl(high, libc::F_SETFD, 0) == 0
                    && libc::setrlimit(libc::RLIMIT_NOFILE as _, &low) == 0
                    && mark_cloexec_from(3).is_ok()
                    && libc::fcntl(high, libc::F_GETFD) & libc::FD_CLOEXEC != 0;
                libc::_exit(if ok { 0 } else { 1 });
            }
            let mut status = 0;
            assert_eq!(libc::waitpid(pid, &mut status, 0), pid);
            assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
        }
    }

    /// With CAP_SETUID the engine can send SCM credentials naming any uid, so nothing in the
    /// workspace may authenticate a peer that way (adversary U2). SO_PEERCRED, taken by the
    /// kernel at connect, is the only peer identity used.
    #[test]
    fn nothing_trusts_credentials_a_peer_sends() {
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let banned = ["SCM_", "CREDENTIALS", "SO_", "PASSCRED"]
            .chunks(2)
            .map(|p| p.concat());
        let banned: Vec<String> = banned.collect();
        let mut stack = vec![crates];
        let mut hits = Vec::new();
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                let name = entry.file_name();
                if path.is_dir() && name != "target" && !name.to_string_lossy().starts_with('.') {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap_or_default();
                    hits.extend(
                        banned
                            .iter()
                            .filter(|b| text.contains(b.as_str()))
                            .map(|b| format!("{}: {b}", path.display())),
                    );
                }
            }
        }
        assert!(hits.is_empty(), "{hits:?}");
    }

    fn status_field(status: &str, name: &str) -> String {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
            .unwrap_or_default()
            .trim()
            .to_string()
    }

    /// Root only (QA's process-backend job and the S0 probe run it as root). What the EXEC'd
    /// engine holds is what counts, so this reads a child's own `/proc/self/status`.
    #[test]
    fn an_execd_engine_holds_its_block_uid_and_exactly_setuid_setgid() {
        if crate::host::skip_unless_root() {
            return;
        }
        let base = 61_000;
        let filter = crate::host::seccomp::block_filter(base).unwrap();
        let mut cmd = std::process::Command::new("cat");
        cmd.arg("/proc/self/status");
        // SAFETY: become_engine and install are async-signal-safe; the filter was built before fork.
        unsafe {
            cmd.pre_exec(move || {
                become_engine(base)?;
                crate::host::seccomp::install(&filter)
            });
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let status = String::from_utf8(out.stdout).unwrap();
        let ids = format!("{base}\t{base}\t{base}\t{base}");
        assert_eq!(status_field(&status, "Uid"), ids);
        assert_eq!(status_field(&status, "Gid"), ids);
        assert_eq!(status_field(&status, "Groups"), "");
        let kept = format!("{KEPT:016x}");
        for field in ["CapPrm", "CapEff", "CapAmb", "CapBnd"] {
            assert_eq!(status_field(&status, field), kept, "{field}");
        }
        assert_eq!(status_field(&status, "CapInh"), kept);
        assert_eq!(status_field(&status, "NoNewPrivs"), "1");
        assert_eq!(status_field(&status, "Seccomp"), "2");
    }

    /// Root only. The engine may move a child into a node slot and nowhere else.
    #[test]
    fn the_engine_reaches_node_slots_and_nothing_outside_its_block() {
        if crate::host::skip_unless_root() {
            return;
        }
        let base = 61_064;
        let filter = crate::host::seccomp::block_filter(base).unwrap();
        let script = format!(
            "import os\n\
             def tries(u):\n\
             \x20   try:\n\
             \x20       os.setresuid(u, u, u) if u == {slot} else os.setuid(u)\n\
             \x20       return 'ok'\n\
             \x20   except PermissionError:\n\
             \x20       return 'denied'\n\
             print([tries(u) for u in (0, {agent}, {outside}, {other})])\n\
             print(tries({slot}))\n",
            slot = base + 2,
            agent = base + 1,
            outside = base + 64,
            other = base - 64,
        );
        let mut cmd = std::process::Command::new("python3");
        cmd.args(["-I", "-c", &script]);
        // SAFETY: as above.
        unsafe {
            cmd.pre_exec(move || {
                become_engine(base)?;
                crate::host::seccomp::install(&filter)
            });
        }
        let out = cmd.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            stdout.lines().collect::<Vec<_>>(),
            ["['denied', 'denied', 'denied', 'denied']", "ok"]
        );
    }

    /// Root only. Residual-tracking test for plan G1 option 3: the filter cannot see the gid list,
    /// so the engine CAN join another project's agent group today. This asserts that it can, so
    /// adopting the per-project user namespace (option 1) flips this test and the residual cannot
    /// silently outlive the follow-up.
    #[test]
    fn g1_residual_the_engine_can_still_join_another_projects_group() {
        if crate::host::skip_unless_root() {
            return;
        }
        let base = 61_128;
        let other_agent_group = base + 64 + 1;
        let filter = crate::host::seccomp::block_filter(base).unwrap();
        let script = format!(
            "import os\n\
             try:\n\
             \x20   os.setgroups([{other_agent_group}])\n\
             \x20   print('joined')\n\
             except PermissionError:\n\
             \x20   print('denied')\n"
        );
        let mut cmd = std::process::Command::new("python3");
        cmd.args(["-I", "-c", &script]);
        // SAFETY: as above.
        unsafe {
            cmd.pre_exec(move || {
                become_engine(base)?;
                crate::host::seccomp::install(&filter)
            });
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "joined");
    }
}
