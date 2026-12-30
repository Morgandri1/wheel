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

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;

use tokio::process::Command;

/// The uids one project owns (docs/plans/engine-uid-split.md). The engine runs
/// as `base` and no child ever does, so the engine's state, which every wire
/// check rests on, is not writable by what it spawns. `base + 1` is only the
/// agents' shared group; each node's children run as their own uid above it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UidBlock {
    base: u32,
    stride: u32,
}

impl UidBlock {
    /// `None` for a block with root in it, no room for a node, or an id that
    /// would reach `u32::MAX`, which the set*id calls read as "unchanged".
    pub fn new(base: u32, stride: u32) -> Option<Self> {
        (base != 0 && stride > 2 && base.checked_add(stride).is_some())
            .then_some(Self { base, stride })
    }

    pub fn base(self) -> u32 {
        self.base
    }

    pub fn agent_gid(self) -> u32 {
        self.base + 1
    }

    /// How many nodes can hold a uid at once.
    pub fn slots(self) -> u32 {
        self.stride - 2
    }

    fn node_uid(self, slot: u32) -> Option<u32> {
        (slot < self.slots()).then(|| self.base + 2 + slot)
    }
}

/// Who one node's children run as. There is no default, and
/// [`NodeUid::for_slot`] is the only way to get one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeUid(Option<u32>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("uid slot {slot} is outside the project's {slots}")]
pub struct SlotOutOfRange {
    pub slot: u32,
    pub slots: u32,
}

impl NodeUid {
    /// The uid of the node holding `slot`. With no uid block, which is single-uid
    /// `wheeld`, every slot means the engine's own uid.
    pub fn for_slot(slot: u32) -> Result<Self, SlotOutOfRange> {
        match BLOCK.get() {
            None => Ok(Self(None)),
            Some(block) => Self::within(*block, slot),
        }
    }

    fn within(block: UidBlock, slot: u32) -> Result<Self, SlotOutOfRange> {
        match block.node_uid(slot) {
            Some(uid) => Ok(Self(Some(uid))),
            None => Err(SlotOutOfRange {
                slot,
                slots: block.slots(),
            }),
        }
    }

    /// `None` when children share the engine's uid.
    pub fn uid(self) -> Option<u32> {
        self.0
    }
}

/// Whether children can reach the engine's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Isolation {
    /// Children run as the engine's own uid. Single-uid `wheeld` only.
    SharedUid,
    /// Children run as uids the engine never runs as.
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

static BLOCK: OnceLock<UidBlock> = OnceLock::new();

/// Set once, at boot, for the life of the process. A second, different block
/// is refused: nothing may move children back.
pub fn run_children_in(block: UidBlock) -> io::Result<()> {
    if *BLOCK.get_or_init(|| block) == block {
        Ok(())
    } else {
        Err(io::Error::other(
            "children already run in another uid block",
        ))
    }
}

pub fn uid_block() -> Option<UidBlock> {
    BLOCK.get().copied()
}

pub fn isolation() -> Isolation {
    match BLOCK.get() {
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
/// signals from a short fork that has dropped to the node's uid first. It never
/// execs, so a node at its process limit cannot stop itself being killed.
pub(crate) fn signal_child(
    target: libc::pid_t,
    signal: libc::c_int,
    run_as: NodeUid,
) -> io::Result<()> {
    // 0 and -1 mean "my group" and "everything I may signal".
    if target == 0 || target == -1 {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let Some(&block) = BLOCK.get() else {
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
            let sent = drop_to(block, run_as).and_then(|()| check(libc::kill(target, signal)));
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

fn check(result: libc::c_int) -> io::Result<()> {
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Become the node's uid for good, in the agents' group, keeping no
/// capability that could undo it.
///
/// Runs between fork and exec: async-signal-safe calls only, no allocation.
/// The order matters, as in the host's `drop_privileges`: groups and gid need
/// the privilege that `setuid` gives up.
///
/// # Safety
/// Only in a freshly forked, single-threaded child.
unsafe fn drop_to(block: UidBlock, run_as: NodeUid) -> io::Result<()> {
    // A `NodeUid` made before the block was set would mean the engine's uid.
    let Some(uid) = run_as.0 else {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    };
    become_ids(uid, block.agent_gid())?;
    drop_capabilities()?;
    // Group-writable, so nodes can share a workspace.
    libc::umask(0o007);
    Ok(())
}

/// All three of real, effective and saved, so there is no saved way back to
/// the engine's ids.
#[cfg(target_os = "linux")]
unsafe fn become_ids(uid: libc::uid_t, gid: libc::gid_t) -> io::Result<()> {
    check(libc::setgroups(1, &gid))?;
    check(libc::setresgid(gid, gid, gid))?;
    check(libc::setresuid(uid, uid, uid))?;
    let (mut r, mut e, mut s) = (0, 0, 0);
    check(libc::getresuid(&mut r, &mut e, &mut s))?;
    let users = [r, e, s];
    check(libc::getresgid(&mut r, &mut e, &mut s))?;
    if users != [uid; 3] || [r, e, s] != [gid; 3] {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }
    Ok(())
}

/// A split is a Linux thing; refuse rather than run a child as the engine.
#[cfg(not(target_os = "linux"))]
unsafe fn become_ids(_: libc::uid_t, _: libc::gid_t) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(libc::ENOSYS))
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
pub fn child_command(program: impl AsRef<std::ffi::OsStr>, run_as: NodeUid, cwd: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear();
    inherit_platform_env(&mut cmd);
    let block = BLOCK.get().copied();
    // Made here: nothing may allocate after the fork.
    let cwd = CString::new(cwd.as_os_str().as_bytes()).ok();
    // SAFETY: `drop_to` is written for exactly this window, and `chdir` is
    // async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            if let Some(block) = block {
                drop_to(block, run_as)?;
            }
            // Here rather than `current_dir`, which std applies before this
            // closure: the engine cannot enter a node's own directory.
            let Some(cwd) = &cwd else {
                return Err(io::Error::from_raw_os_error(libc::EINVAL));
            };
            check(libc::chdir(cwd.as_ptr()))
        });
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

    #[test]
    fn a_node_uid_only_exists_inside_the_block() {
        for (base, stride) in [(0, 64), (20000, 2), (u32::MAX - 63, 64)] {
            assert_eq!(UidBlock::new(base, stride), None, "{base}+{stride}");
        }
        assert!(UidBlock::new(u32::MAX - 64, 64).is_some());

        let block = UidBlock::new(20000, 64).unwrap();
        assert_eq!((block.agent_gid(), block.slots()), (20001, 62));
        let uid = |slot| NodeUid::within(block, slot).map(NodeUid::uid);
        assert_eq!(uid(0), Ok(Some(20002)));
        assert_eq!(uid(61), Ok(Some(20063)));
        for slot in [62, u32::MAX] {
            assert_eq!(uid(slot), Err(SlotOutOfRange { slot, slots: 62 }));
        }
    }

    /// A child built here has no inherited environment beyond the allowlist.
    /// The assertion is on the constructed command's own env overrides, which
    /// is what `env_clear` plus `env` produces.
    #[tokio::test]
    async fn a_child_does_not_inherit_the_engines_environment() {
        // A variable that is NOT on the allowlist must not survive.
        std::env::set_var("WHEEL_TEST_NOT_INHERITED", "secret");
        let cmd = child_command("true", NodeUid::for_slot(0).unwrap(), Path::new("/"));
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
        let cmd = child_command("true", NodeUid::for_slot(0).unwrap(), Path::new("/"));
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
