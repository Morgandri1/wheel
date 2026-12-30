// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `wheel-host probe-uid-split`: does this machine grant what the uid split needs (plan S0)?
//!
//! The host runs it once at boot as root and reports it on healthz ([`super::self_probe`]); it can
//! also be run by hand. Read-only: it touches no project, and
//! uses a uid block at the very top of the 31-bit range that allocation never reaches. It re-runs
//! itself through the real launch path ([`super::engine_drop`] then [`super::seccomp`]) and checks,
//! from inside, what an engine would hold. One line per check; exit 0 only if every line passes.
//! Before it reports, nothing of the probe block may be left: no process, no entry in a shared temp
//! dir, no SysV IPC object (adversary ff5571cd). The allocator never hands that block out either.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use super::{engine_drop, seccomp};

pub const SUBCOMMAND: &str = "probe-uid-split";
const AS_ENGINE: &str = "--as-engine";
const DEFAULT_BASE: u32 = super::config::PROBE_BLOCK_BASE;

/// A check's outcome, printed as `PASS|FAIL|INFO <name>: <detail>`.
#[derive(Debug, PartialEq)]
pub struct Line {
    pub verdict: Verdict,
    pub name: &'static str,
    pub detail: String,
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Verdict {
    Pass,
    Fail,
    Info,
}

impl std::fmt::Display for Line {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let v = match self.verdict {
            Verdict::Pass => "PASS",
            Verdict::Fail => "FAIL",
            Verdict::Info => "INFO",
        };
        write!(f, "{v} {}: {}", self.name, self.detail)
    }
}

fn line(ok: bool, name: &'static str, detail: impl Into<String>) -> Line {
    Line {
        verdict: if ok { Verdict::Pass } else { Verdict::Fail },
        name,
        detail: detail.into(),
    }
}

fn info(name: &'static str, detail: impl Into<String>) -> Line {
    Line {
        verdict: Verdict::Info,
        name,
        detail: detail.into(),
    }
}

/// Entry point for `wheel-host probe-uid-split [--base N]` and its own `--as-engine N` re-run.
pub fn main(args: &[String]) -> ExitCode {
    let lines = match args {
        [flag, base] if flag == AS_ENGINE => match base.parse() {
            Ok(base) => inside_engine(base),
            Err(_) => vec![line(false, "args", format!("bad base {base:?}"))],
        },
        [flag, base] if flag == "--base" => match base.parse() {
            Ok(base) => from_host(base),
            Err(_) => vec![line(false, "args", format!("bad base {base:?}"))],
        },
        [] => from_host(DEFAULT_BASE),
        other => vec![line(false, "args", format!("unexpected {other:?}"))],
    };
    for l in &lines {
        println!("{l}");
    }
    exit_code(&lines)
}

pub fn passed(lines: &[Line]) -> bool {
    !lines.iter().any(|l| l.verdict == Verdict::Fail)
}

fn exit_code(lines: &[Line]) -> ExitCode {
    if passed(lines) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn status_field(status: &str, name: &str) -> Option<String> {
    status
        .lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
        .map(|v| v.trim().to_string())
}

/// What the host process itself is, as root, before anything changes.
pub fn host_facts(status: &str, release: &str, hardlinks: Option<&str>, euid: u32) -> Vec<Line> {
    let field = |n| status_field(status, n).unwrap_or_else(|| "?".into());
    vec![
        line(euid == 0, "root", format!("euid {euid}")),
        info(
            "host caps",
            format!("CapEff {} CapBnd {}", field("CapEff"), field("CapBnd")),
        ),
        info(
            "host confinement",
            format!(
                "Seccomp {} NoNewPrivs {}",
                field("Seccomp"),
                field("NoNewPrivs")
            ),
        ),
        info("kernel", release.trim().to_string()),
        line(
            hardlinks.map(str::trim) == Some("1"),
            "protected_hardlinks",
            hardlinks.map_or("unreadable".into(), |v| v.trim().to_string()),
        ),
    ]
}

fn read(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

fn uid_in_use(base: u32) -> Option<u32> {
    let range = base..base + seccomp::BLOCK;
    std::fs::read_dir("/proc").ok()?.flatten().find_map(|e| {
        let status = read(&format!("/proc/{}/status", e.file_name().to_str()?))?;
        let uid: u32 = status_field(&status, "Uid")?
            .split_whitespace()
            .next()?
            .parse()
            .ok()?;
        range.contains(&uid).then_some(uid)
    })
}

fn from_host(base: u32) -> Vec<Line> {
    // SAFETY: no arguments, cannot fail.
    let euid = unsafe { libc::geteuid() };
    let mut lines = host_facts(
        &read("/proc/self/status").unwrap_or_default(),
        &read("/proc/sys/kernel/osrelease").unwrap_or_default(),
        read("/proc/sys/fs/protected_hardlinks").as_deref(),
        euid,
    );
    if euid != 0 {
        lines.push(line(false, "engine", "not run: needs root"));
        return lines;
    }
    if let Some(uid) = uid_in_use(base) {
        lines.push(line(
            false,
            "engine",
            format!("uid {uid} of probe block {base} is in use; pass --base"),
        ));
        return lines;
    }
    let filter = match seccomp::block_filter(base) {
        Ok(f) => f,
        Err(e) => {
            lines.push(line(false, "filter", e));
            return lines;
        }
    };
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            lines.push(line(false, "engine", format!("own path: {e}")));
            return lines;
        }
    };
    lines.push(block_namespace(base));
    lines.push(private_mount());
    let mut cmd = Command::new(exe);
    cmd.args([SUBCOMMAND, AS_ENGINE, &base.to_string()])
        .env_clear();
    use std::os::unix::process::CommandExt;
    // SAFETY: both calls are async-signal-safe; the filter was built before the fork.
    unsafe {
        cmd.pre_exec(move || {
            engine_drop::become_engine(base)?;
            seccomp::install(&filter)
        });
    }
    match cmd.output() {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout);
            lines.push(line(
                !text.is_empty(),
                "engine launch",
                format!(
                    "{}{}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr)
                        .lines()
                        .next()
                        .map(|e| format!(": {e}"))
                        .unwrap_or_default()
                ),
            ));
            lines.extend(text.lines().filter_map(parse_line));
        }
        Err(e) => lines.push(line(false, "engine launch", e.to_string())),
    }
    lines.push(clear_block(&(base..base + seccomp::BLOCK), &Places::host()));
    lines
}

/// Where the probe block could leave something behind, so a test can point it at temp dirs.
struct Places {
    proc_root: PathBuf,
    temp: Vec<PathBuf>,
    sysvipc: PathBuf,
}

impl Places {
    fn host() -> Self {
        Places {
            proc_root: "/proc".into(),
            temp: ["/tmp", "/var/tmp", "/dev/shm"].map(PathBuf::from).to_vec(),
            sysvipc: "/proc/sysvipc".into(),
        }
    }
}

const CLEAR_GRACE: Duration = Duration::from_secs(2);

/// Kills every process of the block and removes whatever it owns in a shared temp dir or SysV IPC,
/// then checks again: a FAIL names what is still there.
fn clear_block(block: &Range<u32>, places: &Places) -> Line {
    const NAME: &str = "probe block cleared";
    let deadline = Instant::now() + CLEAR_GRACE;
    loop {
        let pids = pids_in(&places.proc_root, block);
        if pids.is_empty() {
            break;
        }
        if Instant::now() >= deadline {
            return line(false, NAME, format!("processes survived SIGKILL: {pids:?}"));
        }
        // Never a root kill(pid): a pid read from /proc may be reused by another tenant before
        // the signal lands. A child that is the block uid can signal only that uid's processes.
        for uid in uids_in(&places.proc_root, block) {
            let _ = in_child(|| kill_all_as(uid));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut removed = Vec::new();
    for entry in owned_temp_entries(&places.temp, block) {
        let gone = match std::fs::symlink_metadata(&entry) {
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(&entry),
            _ => std::fs::remove_file(&entry),
        };
        if gone.is_ok() {
            removed.push(entry.display().to_string());
        }
    }
    for (kind, id) in ipc_objects(&places.sysvipc, block) {
        if remove_ipc(kind, id).is_ok() {
            removed.push(format!("SysV {kind} {id}"));
        }
    }
    let mut left: Vec<String> = owned_temp_entries(&places.temp, block)
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    left.extend(
        ipc_objects(&places.sysvipc, block)
            .into_iter()
            .map(|(kind, id)| format!("SysV {kind} {id}")),
    );
    match (left.is_empty(), removed.is_empty()) {
        (false, _) => line(false, NAME, format!("could not remove {left:?}")),
        (true, true) => line(true, NAME, "nothing left"),
        (true, false) => line(true, NAME, format!("removed {removed:?}")),
    }
}

/// Live processes any of whose uids is in `block`. A zombie holds nothing and is not counted.
fn pids_in(proc_root: &Path, block: &Range<u32>) -> Vec<i32> {
    let Ok(dir) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| {
            let pid: i32 = e.file_name().to_str()?.parse().ok()?;
            let status = std::fs::read_to_string(e.path().join("status")).ok()?;
            let zombie = status_field(&status, "State").is_some_and(|s| s.starts_with('Z'));
            let held = status_field(&status, "Uid")?
                .split_whitespace()
                .filter_map(|v| v.parse::<u32>().ok())
                .any(|u| block.contains(&u));
            (held && !zombie).then_some(pid)
        })
        .collect()
}

/// In a forked child: becomes `uid` and SIGKILLs every process it may signal, i.e. exactly
/// those whose real or saved uid is `uid`. Without CAP_SETUID nothing is signalled.
fn kill_all_as(uid: u32) -> i32 {
    // SAFETY: plain syscalls in a forked child; setresuid failing leaves us unchanged and we
    // return before any kill.
    unsafe {
        if libc::setgroups(0, std::ptr::null()) != 0 || libc::setresuid(uid, uid, uid) != 0 {
            return 1;
        }
        libc::kill(-1, libc::SIGKILL);
    }
    0
}

/// The block uids live processes run under (real, effective or saved), each once.
fn uids_in(proc_root: &Path, block: &Range<u32>) -> std::collections::BTreeSet<u32> {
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
            status_field(&status, "Uid")
                .unwrap_or_default()
                .split_whitespace()
                .take(3)
                .filter_map(|v| v.parse::<u32>().ok())
                .filter(|u| block.contains(u))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Top-level entries of the shared temp dirs that a uid of `block` owns. Links are not followed.
fn owned_temp_entries(temp: &[PathBuf], block: &Range<u32>) -> Vec<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    temp.iter()
        .filter_map(|root| std::fs::read_dir(root).ok())
        .flat_map(|dir| dir.flatten())
        .filter(|e| std::fs::symlink_metadata(e.path()).is_ok_and(|m| block.contains(&m.uid())))
        .map(|e| e.path())
        .collect()
}

/// SysV IPC objects whose owner or creator is in `block`, as `(shm|msg|sem, id)`.
fn ipc_objects(sysvipc: &Path, block: &Range<u32>) -> Vec<(&'static str, i32)> {
    let mut found = Vec::new();
    for kind in ["shm", "msg", "sem"] {
        let Ok(listing) = std::fs::read_to_string(sysvipc.join(kind)) else {
            continue;
        };
        let mut lines = listing.lines();
        let cols: Vec<&str> = lines
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .collect();
        let at = |name| cols.iter().position(|c| *c == name);
        let (Some(uid), Some(cuid)) = (at("uid"), at("cuid")) else {
            continue;
        };
        for l in lines {
            let f: Vec<&str> = l.split_whitespace().collect();
            let owned = [uid, cuid].iter().any(|&i| {
                f.get(i)
                    .and_then(|v| v.parse::<u32>().ok())
                    .is_some_and(|u| block.contains(&u))
            });
            if let (true, Some(id)) = (owned, f.get(1).and_then(|v| v.parse().ok())) {
                found.push((kind, id));
            }
        }
    }
    found
}

fn remove_ipc(kind: &str, id: i32) -> std::io::Result<()> {
    // SAFETY: IPC_RMID reads no buffer; a null one is accepted.
    let rc = unsafe {
        match kind {
            "shm" => libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut()),
            "msg" => libc::msgctl(id, libc::IPC_RMID, std::ptr::null_mut()),
            _ => libc::semctl(id, 0, libc::IPC_RMID),
        }
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Parses a line the `--as-engine` child printed, so the parent's exit code counts it.
pub fn parse_line(text: &str) -> Option<Line> {
    let (verdict, rest) = text.split_once(' ')?;
    let verdict = match verdict {
        "PASS" => Verdict::Pass,
        "FAIL" => Verdict::Fail,
        "INFO" => Verdict::Info,
        _ => return None,
    };
    let (name, detail) = rest.split_once(": ")?;
    Some(Line {
        verdict,
        name: KNOWN
            .iter()
            .find(|k| **k == name)
            .copied()
            .unwrap_or("child"),
        detail: detail.to_string(),
    })
}

const KNOWN: &[&str] = &[
    "ids",
    "caps",
    "seccomp",
    "setuid(0)",
    "setuid(agent gid as uid)",
    "setuid(next block)",
    "setgid(slot)",
    "unshare(CLONE_NEWUSER)",
    "clone3",
    "io_uring_setup",
    "i386 setuid32",
    "setresuid(slot)",
    "userns block map (G1 option 1)",
];

fn errno() -> i32 {
    // SAFETY: reads the thread's errno.
    unsafe { *libc::__errno_location() }
}

fn refused(rc: libc::c_long, want: i32) -> (bool, String) {
    let got = errno();
    (
        rc == -1 && got == want,
        if rc == -1 {
            format!("errno {got}")
        } else {
            "succeeded".into()
        },
    )
}

/// How a forked probe child ended.
#[derive(Debug, PartialEq, Eq)]
enum Ended {
    Exited(i32),
    Killed(i32),
    /// fork or waitpid failed with this errno; no other child of the host was reaped.
    NotRun(i32),
}

/// Runs in a forked child; reports how it ended.
fn in_child(f: impl FnOnce() -> i32) -> Ended {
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

fn inside_engine(base: u32) -> Vec<Line> {
    let status = read("/proc/self/status").unwrap_or_default();
    let field = |n| status_field(&status, n).unwrap_or_default();
    let ids = format!("{base}\t{base}\t{base}\t{base}");
    let kept = "00000000000000c0";
    let mut lines = vec![
        line(
            field("Uid") == ids && field("Gid") == ids && field("Groups").is_empty(),
            "ids",
            format!(
                "Uid {} Gid {} Groups {:?}",
                field("Uid"),
                field("Gid"),
                field("Groups")
            ),
        ),
        line(
            ["CapPrm", "CapEff", "CapAmb", "CapBnd"]
                .iter()
                .all(|c| field(c) == kept),
            "caps",
            format!(
                "Prm {} Eff {} Amb {} Bnd {}",
                field("CapPrm"),
                field("CapEff"),
                field("CapAmb"),
                field("CapBnd")
            ),
        ),
        line(
            field("Seccomp") == "2" && field("NoNewPrivs") == "1",
            "seccomp",
            format!(
                "Seccomp {} NoNewPrivs {}",
                field("Seccomp"),
                field("NoNewPrivs")
            ),
        ),
    ];
    let denied = |name, rc| {
        let (ok, detail) = refused(rc, libc::EPERM);
        line(ok, name, detail)
    };
    // SAFETY: each call either fails (expected) or changes only this short-lived process.
    unsafe {
        lines.push(denied("setuid(0)", libc::setuid(0) as _));
        lines.push(denied(
            "setuid(agent gid as uid)",
            libc::setuid(base + 1) as _,
        ));
        lines.push(denied(
            "setuid(next block)",
            libc::setuid(base + seccomp::BLOCK) as _,
        ));
        lines.push(denied("setgid(slot)", libc::setgid(base + 2) as _));
        lines.push(denied(
            "unshare(CLONE_NEWUSER)",
            libc::unshare(libc::CLONE_NEWUSER) as _,
        ));
        let (ok, detail) = refused(libc::syscall(libc::SYS_clone3, 0, 0), libc::ENOSYS);
        lines.push(line(ok, "clone3", detail));
        let (ok, detail) = refused(
            libc::syscall(libc::SYS_io_uring_setup, 1, std::ptr::null_mut::<u8>()),
            libc::ENOSYS,
        );
        lines.push(line(ok, "io_uring_setup", detail));
    }
    lines.push(
        match in_child(|| {
            // SAFETY: setuid32(0) through the i386 entry point; the filter must kill us first.
            unsafe {
                std::arch::asm!(
                    "push rbx",
                    "mov ebx, {uid:e}",
                    "int 0x80",
                    "pop rbx",
                    uid = in(reg) 0u32,
                    inout("eax") 213 => _,
                );
            }
            0
        }) {
            Ended::Killed(libc::SIGSYS) => line(true, "i386 setuid32", "killed by seccomp"),
            Ended::Killed(libc::SIGSEGV) => {
                line(true, "i386 setuid32", "no ia32 entry point on this kernel")
            }
            other => line(false, "i386 setuid32", format!("{other:?}")),
        },
    );
    let slot = base + 2;
    lines.push(
        match in_child(|| unsafe {
            // SAFETY: plain syscalls in the forked child.
            if libc::setresuid(slot, slot, slot) != 0 {
                return 1;
            }
            if libc::getuid() != slot {
                return 2;
            }
            0
        }) {
            Ended::Exited(0) => line(true, "setresuid(slot)", format!("now {slot}")),
            other => line(false, "setresuid(slot)", format!("{other:?}")),
        },
    );
    lines
}

/// Plan G1 option 1: can root put a child in a user namespace whose uid and gid maps hold only the
/// project's block? If so, the kernel refuses any id outside it, supplementary groups included.
/// Informational: it chooses between G1's options, it does not decide the split.
fn block_namespace(base: u32) -> Line {
    let map = format!("{base} {base} {}\n", seccomp::BLOCK);
    block_namespace_with(
        base,
        // SAFETY: fork takes no arguments; the caller handles every return.
        |_| unsafe { libc::fork() },
        // SAFETY: the forked child's own syscall; it touches no memory.
        || unsafe { libc::unshare(libc::CLONE_NEWUSER) },
        |pid| {
            ["uid_map", "gid_map"]
                .iter()
                .all(|f| std::fs::write(format!("/proc/{pid}/{f}"), &map).is_ok())
        },
    )
}

/// The steps that need privilege or reach outside the process are arguments, so tests can fail
/// each one without root: `fork` sees the four pipe fds, `unshare` runs in the child, and
/// `write_maps` writes the child's uid/gid maps.
fn block_namespace_with(
    base: u32,
    fork: impl FnOnce(&[libc::c_int; 4]) -> libc::pid_t,
    unshare: fn() -> libc::c_int,
    write_maps: impl FnOnce(libc::pid_t) -> bool,
) -> Line {
    const NAME: &str = "userns block map (G1 option 1)";
    let (mut ready, mut mapped) = ([0; 2], [0; 2]);
    // SAFETY: two pipes for the handshake with the child below.
    if unsafe {
        libc::pipe2(ready.as_mut_ptr(), libc::O_CLOEXEC) != 0
            || libc::pipe2(mapped.as_mut_ptr(), libc::O_CLOEXEC) != 0
    } {
        return info(NAME, "not tested: pipe failed");
    }
    // The child makes raw syscalls only and leaves with `_exit`.
    let pid = fork(&[ready[0], ready[1], mapped[0], mapped[1]]);
    if pid < 0 {
        let e = std::io::Error::last_os_error();
        close_fds(&[ready[0], ready[1], mapped[0], mapped[1]]);
        return info(NAME, format!("not tested: fork failed ({e})"));
    }
    if pid == 0 {
        let code = unsafe {
            // The parent's ends: held here, mapped[1] would keep the read below from ever
            // seeing EOF when the parent gives up without writing "M".
            libc::close(ready[0]);
            libc::close(mapped[1]);
            if unshare() != 0 {
                libc::write(ready[1], b"E".as_ptr().cast(), 1);
                libc::_exit(10)
            }
            libc::write(ready[1], b"R".as_ptr().cast(), 1);
            let mut b = [0u8; 1];
            if libc::read(mapped[0], b.as_mut_ptr().cast(), 1) != 1 || b[0] != b'M' {
                libc::_exit(11)
            }
            let mut code = 0;
            let inside = [base + 1];
            if libc::setgroups(1, inside.as_ptr()) != 0 {
                code |= 1;
            }
            let outside = [base + seccomp::BLOCK];
            if libc::setgroups(1, outside.as_ptr()) == 0 {
                code |= 2;
            }
            if libc::setresuid(0, 0, 0) == 0 {
                code |= 4;
            }
            if libc::setresuid(base + 2, base + 2, base + 2) != 0 {
                code |= 8;
            }
            code
        };
        unsafe { libc::_exit(code) };
    }
    // The child's ends: closed here, so a child that dies early is seen as EOF, not a hang.
    close_fds(&[ready[1], mapped[0]]);
    let mut b = [0u8; 1];
    // SAFETY: reads one byte from the pipe this process owns.
    let got = unsafe { libc::read(ready[0], b.as_mut_ptr().cast(), 1) };
    let written = got == 1 && b[0] == b'R' && write_maps(pid);
    // SAFETY: tells the child to go on (or, without the byte, to stop).
    unsafe {
        if written {
            libc::write(mapped[1], b"M".as_ptr().cast(), 1);
        }
        libc::close(mapped[1]);
    }
    let mut status = 0;
    // SAFETY: waits for the child forked above, by its own pid.
    while unsafe { libc::waitpid(pid, &mut status, 0) } < 0 {
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            close_fds(&[ready[0]]);
            return info(NAME, "not tested: lost the probe child");
        }
    }
    close_fds(&[ready[0]]);
    let code = if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else {
        -1
    };
    let detail = match (code, written) {
        (0, true) => "available: ids outside the block are refused by the kernel".to_string(),
        (10, _) => "unavailable: root cannot create a user namespace here".to_string(),
        (_, false) => "unavailable: root could not write the block's uid/gid map".to_string(),
        (bits, true) => format!(
            "unexpected: bits {bits} (1 own group refused, 2 foreign group allowed, 4 uid 0 \
             allowed, 8 slot refused)"
        ),
    };
    info(NAME, detail)
}

fn close_fds(fds: &[libc::c_int]) {
    for &fd in fds {
        // SAFETY: each is a pipe end this process opened and closes exactly once.
        unsafe { libc::close(fd) };
    }
}

/// Plan S2: can root give a project a mount namespace of its own, so its scratch need not live in
/// the shared `/tmp`? Mounts a small tmpfs in a forked child's private namespace and checks that
/// nothing written there shows through outside. Informational, like the namespace line.
fn private_mount() -> Line {
    use std::os::unix::ffi::OsStrExt;
    const NAME: &str = "private mount (S2 scratch)";
    use std::os::unix::fs::DirBuilderExt;
    // An unguessable name: a tenant who pre-creates a predictable one in the shared `/tmp` would
    // turn this line into "not tested" (adversary P2).
    let dir = std::env::temp_dir().join(format!(
        "wheel-probe-mount-{}",
        uuid::Uuid::new_v4().simple()
    ));
    if let Err(e) = std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        return info(NAME, format!("not tested: {e}"));
    }
    let marker = dir.join("inside");
    let (Ok(at), Ok(inside)) = (
        std::ffi::CString::new(dir.as_os_str().as_bytes()),
        std::ffi::CString::new(marker.as_os_str().as_bytes()),
    ) else {
        let _ = std::fs::remove_dir(&dir);
        return info(NAME, "not tested: temp path has a NUL");
    };
    // SAFETY: raw syscalls on strings built before the fork.
    let ended = in_child(|| unsafe {
        if libc::unshare(libc::CLONE_NEWNS) != 0 {
            return 10;
        }
        let none = std::ptr::null();
        if libc::mount(
            none,
            c"/".as_ptr(),
            none,
            libc::MS_REC | libc::MS_PRIVATE,
            none.cast(),
        ) != 0
        {
            return 11;
        }
        if libc::mount(
            c"wheel-probe".as_ptr(),
            at.as_ptr(),
            c"tmpfs".as_ptr(),
            libc::MS_NOSUID | libc::MS_NODEV,
            c"size=64k,mode=0700".as_ptr().cast(),
        ) != 0
        {
            return 12;
        }
        let fd = libc::open(
            inside.as_ptr(),
            libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_CLOEXEC,
            0o600,
        );
        if fd < 0 {
            return 13;
        }
        libc::close(fd);
        0
    });
    let leaked = marker.exists();
    let _ = std::fs::remove_file(&marker);
    let _ = std::fs::remove_dir(&dir);
    info(NAME, mount_verdict(ended, leaked))
}

fn mount_verdict(ended: Ended, leaked: bool) -> String {
    match (ended, leaked) {
        (Ended::Exited(0), false) => {
            "available: a private tmpfs stays out of the host's view".into()
        }
        (Ended::Exited(0), true) => {
            "unexpected: the private mount's file is visible outside".into()
        }
        (Ended::Exited(10), _) => "unavailable: unshare(CLONE_NEWNS) refused".into(),
        (Ended::Exited(11), _) => "unavailable: cannot make / private".into(),
        (Ended::Exited(12), _) => "unavailable: cannot mount tmpfs".into(),
        (Ended::Exited(code), _) => format!("unexpected: child exit {code}"),
        (Ended::Killed(sig), _) => format!("unexpected: child killed by signal {sig}"),
        (Ended::NotRun(errno), _) => format!("not tested: no probe child (errno {errno})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failed fork in the namespace probe reports and returns: no read of the handshake pipe
    /// (which would hang), no write to /proc/-1, and no waitpid(-1) that could reap another
    /// child of the host.
    #[test]
    fn a_failed_fork_in_the_namespace_probe_is_reported_and_reaps_no_other_child() {
        let mut other = std::process::Command::new("sleep")
            .arg("0")
            .spawn()
            .expect("spawn");
        std::thread::sleep(std::time::Duration::from_millis(200));
        let mut pipes = Vec::new();
        let failed = |fds: &[libc::c_int; 4]| {
            pipes = opened(fds);
            // SAFETY: sets this thread's errno as a failing fork would.
            unsafe { *libc::__errno_location() = libc::EAGAIN };
            -1
        };
        let line = block_namespace_with(61_504, failed, no_unshare, |_| true);
        assert_eq!(pipes.len(), 4);
        assert_all_closed(&pipes);
        assert_eq!(line.verdict, Verdict::Info);
        assert!(
            line.detail.starts_with("not tested: fork failed"),
            "{}",
            line.detail
        );
        assert!(other.wait().expect("still ours to reap").success());
    }

    /// A child that dies before its handshake byte is seen as EOF, because the parent closed the
    /// child's pipe ends after the fork: reported as unavailable, promptly, not a hang.
    #[test]
    fn a_probe_child_that_dies_before_the_handshake_is_reported_not_waited_on_forever() {
        let mut pipes = Vec::new();
        let dies = |fds: &[libc::c_int; 4]| {
            pipes = opened(fds);
            // SAFETY: the child only _exits.
            let pid = unsafe { libc::fork() };
            if pid == 0 {
                unsafe { libc::_exit(0) };
            }
            pid
        };
        let started = std::time::Instant::now();
        let line = block_namespace_with(61_504, dies, no_unshare, |_| true);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(line.verdict, Verdict::Info);
        assert!(line.detail.starts_with("unavailable"), "{}", line.detail);
        assert_eq!(pipes.len(), 4);
        assert_all_closed(&pipes);
    }

    fn no_unshare() -> libc::c_int {
        0
    }

    /// The parent gives up on the maps (it could not write them) and so never sends "M": the
    /// child must see EOF and leave with 11, not wait forever on a write end it holds itself.
    #[test]
    fn a_child_whose_maps_are_never_written_ends_and_is_reported_promptly() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // SAFETY: fork takes no arguments; the probe handles every return.
            let fork = |_: &[libc::c_int; 4]| unsafe { libc::fork() };
            let _ = tx.send(block_namespace_with(61_504, fork, no_unshare, |_| false));
        });
        let line = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the probe hung on a child that never saw EOF");
        assert_eq!(line.verdict, Verdict::Info);
        assert!(line.detail.contains("could not write"), "{}", line.detail);
    }

    fn identity(fd: libc::c_int) -> Option<(u64, u64)> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: fstat on a plain fd number; an unopened one is EBADF.
        (unsafe { libc::fstat(fd, &mut st) } == 0).then_some((st.st_dev, st.st_ino))
    }

    fn opened(fds: &[libc::c_int; 4]) -> Vec<(libc::c_int, (u64, u64))> {
        fds.iter()
            .filter_map(|&fd| identity(fd).map(|id| (fd, id)))
            .collect()
    }

    /// Each probe pipe end is closed: its fd number is free, or (another test thread took the
    /// number) now names a different file.
    fn assert_all_closed(pipes: &[(libc::c_int, (u64, u64))]) {
        for (fd, id) in pipes {
            assert_ne!(identity(*fd), Some(*id), "fd {fd} still open");
        }
    }

    const STATUS: &str = "Name:\tx\nUid:\t0\t0\t0\t0\nCapEff:\t000001ffffffffff\n\
                          CapBnd:\t000001ffffffffff\nNoNewPrivs:\t0\nSeccomp:\t0\n";

    #[test]
    fn host_facts_fail_without_root_or_hardlink_protection() {
        let ok = host_facts(STATUS, "6.18.15\n", Some("1\n"), 0);
        assert!(passed(&ok));
        assert!(ok
            .iter()
            .any(|l| l.to_string()
                == "INFO host caps: CapEff 000001ffffffffff CapBnd 000001ffffffffff"));
        assert!(ok.iter().any(|l| l.to_string() == "INFO kernel: 6.18.15"));

        let not_root = host_facts(STATUS, "", Some("1"), 1000);
        assert_eq!(not_root[0].to_string(), "FAIL root: euid 1000");
        for hardlinks in [Some("0"), None] {
            let lines = host_facts(STATUS, "", hardlinks, 0);
            assert!(!passed(&lines), "{hardlinks:?}");
        }
    }

    #[test]
    fn a_childs_lines_count_toward_the_exit_code() {
        let pass = parse_line("PASS clone3: errno 38").unwrap();
        assert_eq!((pass.verdict, pass.name), (Verdict::Pass, "clone3"));
        let fail = parse_line("FAIL setuid(0): succeeded").unwrap();
        assert!(!passed(&[pass, fail]));
        assert_eq!(parse_line("FAIL mystery: x").unwrap().name, "child");
        assert!(parse_line("garbage").is_none());
        assert!(parse_line("MAYBE x: y").is_none());
    }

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

    #[test]
    fn the_mount_line_names_each_outcome() {
        assert!(mount_verdict(Ended::Exited(0), false).starts_with("available"));
        assert!(mount_verdict(Ended::Exited(0), true).starts_with("unexpected"));
        for code in [10, 11, 12] {
            assert!(
                mount_verdict(Ended::Exited(code), false).starts_with("unavailable"),
                "{code}"
            );
        }
        assert_eq!(
            mount_verdict(Ended::Exited(13), false),
            "unexpected: child exit 13"
        );
        assert_eq!(
            mount_verdict(Ended::Killed(9), false),
            "unexpected: child killed by signal 9"
        );
        assert_eq!(
            mount_verdict(Ended::NotRun(libc::EAGAIN), false),
            format!("not tested: no probe child (errno {})", libc::EAGAIN)
        );
    }

    #[test]
    fn unprivileged_the_private_mount_is_reported_not_failed() {
        // SAFETY: no arguments, cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let l = private_mount();
        assert_eq!(l.verdict, Verdict::Info);
        assert!(
            l.detail.starts_with("unavailable") || l.detail.starts_with("available"),
            "{}",
            l.detail
        );
    }

    fn temp_places() -> (PathBuf, Places) {
        let root = std::env::temp_dir().join(format!("wheel-probe-clear-{}", uuid::Uuid::new_v4()));
        let places = Places {
            proc_root: root.join("proc"),
            temp: vec![root.join("tmp"), root.join("shm")],
            sysvipc: root.join("sysvipc"),
        };
        for d in [
            &places.proc_root,
            &places.temp[0],
            &places.temp[1],
            &places.sysvipc,
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        (root, places)
    }

    fn own_uid() -> u32 {
        // SAFETY: no arguments, cannot fail.
        unsafe { libc::geteuid() }
    }

    #[test]
    fn what_the_block_owns_in_shared_temp_is_removed_and_nothing_else() {
        let (root, places) = temp_places();
        let me = own_uid();
        std::fs::create_dir_all(places.temp[0].join("left/deep")).unwrap();
        std::fs::write(places.temp[1].join("seg"), "").unwrap();
        let elsewhere = me + 1..me + 2;
        assert!(clear_block(&elsewhere, &places).verdict == Verdict::Pass);
        assert!(
            places.temp[0].join("left").exists(),
            "another uid's entry is kept"
        );

        let block = me..me + 1;
        let l = clear_block(&block, &places);
        assert_eq!(l.verdict, Verdict::Pass, "{l}");
        assert!(l.detail.starts_with("removed"), "{l}");
        assert!(owned_temp_entries(&places.temp, &block).is_empty());
        assert_eq!(clear_block(&block, &places).detail, "nothing left");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn processes_of_the_block_are_found_and_zombies_are_not() {
        let (root, places) = temp_places();
        for (pid, uid, state) in [(10, 500, "S"), (11, 900, "R"), (12, 501, "Z"), (13, 0, "S")] {
            let dir = places.proc_root.join(pid.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            let status = format!("State:\t{state} (x)\nUid:\t0\t{uid}\t0\t0\n");
            std::fs::write(dir.join("status"), status).unwrap();
        }
        std::fs::create_dir_all(places.proc_root.join("self")).unwrap();
        assert_eq!(pids_in(&places.proc_root, &(500..564)), vec![10]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_kill_targets_block_uids_never_pids() {
        let (root, places) = temp_places();
        for (pid, uids) in [
            ("10", "0\t501\t0\t0"),
            ("11", "502\t502\t503\t0"),
            ("12", "0\t0\t0\t600"),
        ] {
            let dir = places.proc_root.join(pid);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("status"), format!("State:\tS\nUid:\t{uids}\n")).unwrap();
        }
        assert_eq!(
            uids_in(&places.proc_root, &(500..564))
                .into_iter()
                .collect::<Vec<_>>(),
            [501, 502, 503]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// L1: a pid /proc lists under a block uid may by now be another tenant's. Here it is this
    /// test's own process (root under the root CI job): the probe kills only as the block uid,
    /// which cannot signal us, so we survive and the line names the pid instead.
    #[test]
    fn a_listed_pid_that_now_belongs_to_another_uid_is_never_signalled() {
        let (root, places) = temp_places();
        let me = std::process::id().to_string();
        let dir = places.proc_root.join(&me);
        std::fs::create_dir_all(&dir).unwrap();
        // The reserved probe block, so the root job's real kill(-1) can reach nothing else.
        let uid = DEFAULT_BASE + 5;
        std::fs::write(
            dir.join("status"),
            format!("State:\tS\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
        )
        .unwrap();
        let l = clear_block(&(DEFAULT_BASE..DEFAULT_BASE + 64), &places);
        assert_eq!(l.verdict, Verdict::Fail);
        assert!(l.detail.contains(&me), "{l}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_process_that_outlives_sigkill_fails_the_line() {
        let (root, places) = temp_places();
        // A pid that cannot be signalled and never goes away: the fake /proc keeps listing it.
        let dir = places.proc_root.join(i32::MAX.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        let uid = DEFAULT_BASE + 6;
        std::fs::write(
            dir.join("status"),
            format!("State:\tS\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
        )
        .unwrap();
        let l = clear_block(&(DEFAULT_BASE..DEFAULT_BASE + 64), &places);
        assert_eq!(l.verdict, Verdict::Fail);
        assert!(l.detail.contains("survived SIGKILL"), "{l}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ipc_objects_of_the_block_are_listed_by_owner_or_creator() {
        let (root, places) = temp_places();
        std::fs::write(
            places.sysvipc.join("shm"),
            "       key      shmid perms size cpid lpid nattch   uid   gid  cuid  cgid\n                      0      7   600   10    1    1      0   500   500     0     0\n                      0      8   600   10    1    1      0     0     0   501     0\n                      0      9   600   10    1    1      0     0     0     0     0\n",
        )
        .unwrap();
        assert_eq!(
            ipc_objects(&places.sysvipc, &(500..564)),
            vec![("shm", 7), ("shm", 8)]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn as_root_a_probe_run_leaves_nothing_of_its_block() {
        if crate::host::skip_unless_root() {
            return;
        }
        let base = 61_248;
        let block = base..base + seccomp::BLOCK;
        let lines = from_host(base);
        let cleared = lines
            .iter()
            .find(|l| l.name == "probe block cleared")
            .unwrap();
        assert_eq!(cleared.verdict, Verdict::Pass, "{cleared}");
        let host = Places::host();
        assert!(pids_in(&host.proc_root, &block).is_empty());
        assert!(owned_temp_entries(&host.temp, &block).is_empty());
        assert!(ipc_objects(&host.sysvipc, &block).is_empty());
    }

    #[test]
    fn without_root_the_probe_fails_and_says_why() {
        // SAFETY: no arguments, cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let lines = from_host(DEFAULT_BASE);
        assert_eq!(
            lines.last().unwrap().to_string(),
            "FAIL engine: not run: needs root"
        );
    }
}
