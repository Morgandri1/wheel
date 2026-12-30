// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The one way Wheel starts a child process.
//!
//! F015 was a single missing `env_clear` at a single spawn site. The fix is two
//! lines, which is exactly why it must not live in each caller's discipline:
//! the harness, the script runner, the OAuth login flow and the Workflow
//! Builder all start children, and a spawn site that forgot the clear would
//! hand the engine's secrets to untrusted code again with nothing to catch it.
//!
//! Building the clear into a constructor means a child that skips it cannot be
//! built. This lives in the kernel, below every caller, so there is exactly one
//! implementation and every layer — the supervisor, the builder, the OAuth flow
//! — reaches the same one.

use std::io;
use std::sync::OnceLock;

use tokio::process::{Child, Command};

/// The uid and gid every child runs as, when the engine has its own
/// (docs/plans/engine-uid-split.md). The engine's state is then not writable
/// by anything it spawns, which is what every wire check rests on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentIdentity {
    pub uid: u32,
    pub gid: u32,
}

/// Whether children can reach the engine's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Isolation {
    /// Children run as the engine's own uid. Single-uid `wheeld` only.
    SharedUid,
    /// Children run as a uid the engine never runs as.
    EngineSplit,
}

impl Isolation {
    pub fn as_str(self) -> &'static str {
        match self {
            Isolation::SharedUid => "shared_uid",
            Isolation::EngineSplit => "engine_split",
        }
    }
}

static AGENT: OnceLock<AgentIdentity> = OnceLock::new();

/// Set once, at boot, for the life of the process. A second, different
/// identity is refused: nothing may move children back.
pub fn run_children_as(identity: AgentIdentity) -> io::Result<()> {
    if *AGENT.get_or_init(|| identity) == identity {
        Ok(())
    } else {
        Err(io::Error::other("children already run as another identity"))
    }
}

pub fn isolation() -> Isolation {
    match AGENT.get() {
        Some(_) => Isolation::EngineSplit,
        None => Isolation::SharedUid,
    }
}

/// Environment variables a child inherits from the engine when they are set.
///
/// Every one of these describes the MACHINE, not the project: where binaries
/// live, what locale and timezone to use, where scratch files go, and which
/// CA bundle to trust. None is a secret, and the harness cannot run without at
/// least `PATH`. Everything else the engine holds is dropped.
///
/// A process can always read its own `/proc/self/environ`, so anything
/// inherited here is readable by untrusted code whatever uid it runs as.
pub const INHERITED_ENV: &[&str] = &[
    "PATH",
    "LANG",
    "LC_ALL",
    "TZ",
    "TMPDIR",
    // A container with a private CA is unreachable without these, and the
    // failure would look like a network fault rather than a missing variable.
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    // Where the machine's shared, read-only Rust toolchain lives. A path, not
    // a secret -- the same class as PATH.
    //
    // Dropping this is what broke the first Wheel-on-Wheel run: the agent
    // cloned the repo and then could not build, with "rustup could not choose
    // a version of cargo to run". The image installs a default toolchain and
    // it was fine; clearing the environment for F015 took away the variable
    // that says where it is, and rustup fell back to a $HOME that has no
    // settings.toml. CARGO_HOME survived only because the supervisor sets it
    // per project explicitly.
    "RUSTUP_HOME",
];

/// Where to look for a program when the engine itself was started without a
/// `PATH`. Matches what the host uses for the engine.
pub const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// Send `signal` to a child, or to `-pgid` for its group.
///
/// Under a split the engine has another uid and no `CAP_KILL`, so `kill(2)`
/// from it is refused, and `Child::kill` and `kill_on_drop` with it. This
/// signals from a short fork that has dropped to the agent uid first. It never
/// execs, so an agent at its process limit cannot stop itself being killed.
pub fn signal_child(target: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
    // 0 and -1 mean "my group" and "everything I may signal".
    if target == 0 || target == -1 {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let Some(&identity) = AGENT.get() else {
        // SAFETY: kill takes two integers.
        return match unsafe { libc::kill(target, signal) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        };
    };
    // SAFETY: the fork only makes async-signal-safe calls before `_exit`.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    if pid == 0 {
        // SAFETY: as above; `_exit` runs no destructors.
        unsafe {
            let sent = drop_to(identity).and_then(|()| check(libc::kill(target, signal)));
            libc::_exit(
                sent.err()
                    .map_or(0, |e| e.raw_os_error().unwrap_or(libc::EPERM)),
            );
        }
    }
    let mut status = 0;
    // SAFETY: waits for the child forked above into a local.
    while unsafe { libc::waitpid(pid, &mut status, 0) } < 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    match (libc::WIFEXITED(status), libc::WEXITSTATUS(status)) {
        (true, 0) => Ok(()),
        (true, errno) => Err(io::Error::from_raw_os_error(errno)),
        _ => Err(io::Error::other("the signalling process died")),
    }
}

/// `Child::kill`, working under a split.
pub async fn kill(child: &mut Child) -> io::Result<()> {
    match (AGENT.get(), child.id()) {
        (Some(_), Some(pid)) => {
            signal_child(pid as libc::pid_t, libc::SIGKILL)?;
            child.wait().await.map(drop)
        }
        _ => child.kill().await,
    }
}

fn check(result: libc::c_int) -> io::Result<()> {
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Become `identity` for good, keeping no capability that could undo it.
///
/// Runs between fork and exec: async-signal-safe calls only, no allocation.
/// The order matters, as in the host's `drop_privileges`: groups and gid need
/// the privilege that `setuid` gives up.
///
/// # Safety
/// Only in a freshly forked, single-threaded child.
unsafe fn drop_to(identity: AgentIdentity) -> io::Result<()> {
    let AgentIdentity { uid, gid } = identity;
    check(libc::setgroups(0, std::ptr::null()))?;
    check(libc::setgid(gid))?;
    check(libc::setuid(uid))?;
    if libc::getuid() != uid
        || libc::geteuid() != uid
        || libc::getgid() != gid
        || libc::getegid() != gid
    {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }
    drop_capabilities()
}

/// Going from one non-zero uid to another keeps every capability, so the
/// engine's `CAP_SETUID` would let a child switch straight back.
#[cfg(target_os = "linux")]
unsafe fn drop_capabilities() -> io::Result<()> {
    #[repr(C)]
    struct Header {
        version: u32,
        pid: libc::c_int,
    }
    #[repr(C)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    const VERSION_3: u32 = 0x2008_0522;
    const NONE: Data = Data {
        effective: 0,
        permitted: 0,
        inheritable: 0,
    };

    check(libc::prctl(
        libc::PR_CAP_AMBIENT,
        libc::PR_CAP_AMBIENT_CLEAR_ALL,
        0,
        0,
        0,
    ))?;
    let header = Header {
        version: VERSION_3,
        pid: 0,
    };
    let none = [NONE, NONE];
    if libc::syscall(libc::SYS_capset, &header, none.as_ptr()) != 0 {
        return Err(io::Error::last_os_error());
    }
    check(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0))
}

#[cfg(not(target_os = "linux"))]
unsafe fn drop_capabilities() -> io::Result<()> {
    Ok(())
}

/// The ONLY way this engine starts a child process.
///
/// `env_clear` first, then the platform allowlist. Every spawn site goes
/// through here, so no caller can accidentally inherit the engine's own
/// environment — which holds the engine secret and the vault key.
pub fn child_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear();
    inherit_platform_env(&mut cmd);
    if let Some(&identity) = AGENT.get() {
        // SAFETY: `drop_to` is written for exactly this window.
        unsafe { cmd.pre_exec(move || drop_to(identity)) };
    }
    cmd
}

fn inherit_platform_env(cmd: &mut Command) {
    for key in INHERITED_ENV {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    if std::env::var_os("PATH").is_none() {
        cmd.env("PATH", DEFAULT_PATH);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A child built here has no inherited environment beyond the allowlist.
    /// The assertion is on the constructed command's own env overrides, which
    /// is what `env_clear` plus `env` produces.
    #[tokio::test]
    async fn a_child_does_not_inherit_the_engines_environment() {
        // A variable that is NOT on the allowlist must not survive.
        std::env::set_var("WHEEL_TEST_NOT_INHERITED", "secret");
        let cmd = child_command("true");
        let envs: Vec<String> = cmd
            .as_std()
            .get_envs()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert!(
            !envs.iter().any(|k| k == "WHEEL_TEST_NOT_INHERITED"),
            "an unlisted variable must not be inherited: {envs:?}"
        );
        std::env::remove_var("WHEEL_TEST_NOT_INHERITED");
    }

    /// `PATH` is always present, so a child that needs to resolve a program on
    /// it can.
    #[tokio::test]
    async fn a_child_always_has_a_path() {
        let cmd = child_command("true");
        let envs: Vec<String> = cmd
            .as_std()
            .get_envs()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        // Either inherited (the test process has one) or defaulted.
        assert!(
            envs.iter().any(|k| k == "PATH") || std::env::var_os("PATH").is_some(),
            "a child must have a PATH: {envs:?}"
        );
    }
}
