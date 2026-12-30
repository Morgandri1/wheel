// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `wheel-host probe-uid-split`: does this machine grant what the uid split needs (finding 070 S0)?
//!
//! The host runs it once at boot as root and reports it on healthz ([`super::self_probe`]); it can
//! also be run by hand. Read-only: it touches no project, and
//! uses a uid block at the very top of the 31-bit range that allocation never reaches. It re-runs
//! itself through the real launch path ([`super::engine_drop`] then [`super::seccomp`]) and checks,
//! from inside, what an engine would hold. One line per check; exit 0 only if every line passes.

use std::process::{Command, ExitCode};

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
    lines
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

/// Runs in a forked child; reports how it ended.
fn in_child(f: impl FnOnce() -> i32) -> Result<i32, i32> {
    // SAFETY: the child makes raw syscalls only and leaves with `_exit`.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        unsafe { libc::_exit(f()) };
    }
    let mut status = 0;
    // SAFETY: waits for the child just forked.
    unsafe { libc::waitpid(pid, &mut status, 0) };
    if libc::WIFEXITED(status) {
        Ok(libc::WEXITSTATUS(status))
    } else {
        Err(libc::WTERMSIG(status))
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
            Err(libc::SIGSYS) => line(true, "i386 setuid32", "killed by seccomp"),
            Err(libc::SIGSEGV) => line(true, "i386 setuid32", "no ia32 entry point on this kernel"),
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
            Ok(0) => line(true, "setresuid(slot)", format!("now {slot}")),
            other => line(false, "setresuid(slot)", format!("{other:?}")),
        },
    );
    lines
}

/// Plan G1 option 1: can root put a child in a user namespace whose uid and gid maps hold only the
/// project's block? If so, the kernel refuses any id outside it, supplementary groups included.
/// Informational: it chooses between G1's options, it does not decide the split.
fn block_namespace(base: u32) -> Line {
    const NAME: &str = "userns block map (G1 option 1)";
    let (mut ready, mut mapped) = ([0; 2], [0; 2]);
    // SAFETY: two pipes for the handshake with the child below.
    if unsafe { libc::pipe(ready.as_mut_ptr()) != 0 || libc::pipe(mapped.as_mut_ptr()) != 0 } {
        return info(NAME, "not tested: pipe failed");
    }
    // SAFETY: the child makes raw syscalls only and leaves with `_exit`.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        let code = unsafe {
            if libc::unshare(libc::CLONE_NEWUSER) != 0 {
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
    let mut b = [0u8; 1];
    // SAFETY: reads one byte from the pipe this process owns.
    let got = unsafe { libc::read(ready[0], b.as_mut_ptr().cast(), 1) };
    let map = format!("{base} {base} {}\n", seccomp::BLOCK);
    let written = got == 1
        && b[0] == b'R'
        && ["uid_map", "gid_map"]
            .iter()
            .all(|f| std::fs::write(format!("/proc/{pid}/{f}"), &map).is_ok());
    // SAFETY: tells the child to go on (or, without the byte, to stop).
    unsafe {
        if written {
            libc::write(mapped[1], b"M".as_ptr().cast(), 1);
        }
        libc::close(mapped[1]);
    }
    let mut status = 0;
    // SAFETY: waits for the child forked above.
    unsafe { libc::waitpid(pid, &mut status, 0) };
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

fn mount_verdict(ended: Result<i32, i32>, leaked: bool) -> String {
    match (ended, leaked) {
        (Ok(0), false) => "available: a private tmpfs stays out of the host's view".into(),
        (Ok(0), true) => "unexpected: the private mount's file is visible outside".into(),
        (Ok(10), _) => "unavailable: unshare(CLONE_NEWNS) refused".into(),
        (Ok(11), _) => "unavailable: cannot make / private".into(),
        (Ok(12), _) => "unavailable: cannot mount tmpfs".into(),
        (Ok(code), _) => format!("unexpected: child exit {code}"),
        (Err(sig), _) => format!("unexpected: child killed by signal {sig}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn the_mount_line_names_each_outcome() {
        assert!(mount_verdict(Ok(0), false).starts_with("available"));
        assert!(mount_verdict(Ok(0), true).starts_with("unexpected"));
        for code in [10, 11, 12] {
            assert!(
                mount_verdict(Ok(code), false).starts_with("unavailable"),
                "{code}"
            );
        }
        assert_eq!(mount_verdict(Ok(13), false), "unexpected: child exit 13");
        assert_eq!(
            mount_verdict(Err(9), false),
            "unexpected: child killed by signal 9"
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
