// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! What must hold before an engine under a uid split serves anything
//! (docs/plans/engine-uid-split.md).
//!
//! Every wire check rests on state only the engine can write. Nothing here
//! repairs what it did not make: a directory that is wrong may already hold
//! something planted, so it refuses the boot and is left untouched.

use std::fs::{DirBuilder, Metadata, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use wheel_board::ListenAddr;
use wheel_kernel::layout::{self, verify_chain, LayoutError, Owner};
use wheel_kernel::spawn::{Isolation, UidBlock};

const CAP_SETGID: u64 = 1 << 6;
const CAP_SETUID: u64 = 1 << 7;

#[derive(Debug, thiserror::Error)]
pub enum BootRefusal {
    #[error(
        "capabilities_wrong: the engine's effective set is {0:#x}, want exactly SETUID and SETGID"
    )]
    Capabilities(u64),
    #[error("capabilities_unknown: no CapEff line in this process's status")]
    CapabilitiesUnknown,
    #[error("groups_wrong: the engine holds supplementary groups {0:?}, want none")]
    Groups(String),
    #[error("hardlinks_unprotected: fs.protected_hardlinks is {0:?}, want 1")]
    Hardlinks(String),
    #[error("layout_untrusted: {0}")]
    Directory(#[from] LayoutError),
    #[error("layout_untrusted: {path} is {found}, want {want}")]
    Database {
        path: PathBuf,
        found: String,
        want: String,
    },
    #[error("scratch_root_untrusted: {found} is not {want}")]
    ScratchName { found: PathBuf, want: PathBuf },
    #[error(
        "listen_refused: {0} is reachable by every child; a split engine listens on a unix socket"
    )]
    Listen(String),
    #[error("process_dumpable: a child of the same user could read the engine's memory")]
    Dumpable,
    #[error("boot_unreadable: {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
}

/// Who each [`Owner`] is, as `(uid, gid)`.
type Ids<'a> = &'a dyn Fn(Owner) -> (u32, u32);

/// The engine's alone, so it makes them itself.
const OWN_DIRS: [(&str, u32); 3] = [("chest", 0o700), ("scripts", 0o711), ("builder", 0o700)];

/// The scratch directory comes from the environment, so it is only ever the one this engine's
/// block names: another project's is as well formed and as well owned.
fn check_scratch_name(block: UidBlock, scratch: &Path) -> Result<(), BootRefusal> {
    let want = Path::new(layout::SCRATCH_ROOT).join(block.base().to_string());
    // Compared as written: `Path` equality would pass a trailing `/` or `/.`.
    if scratch.as_os_str() == want.as_os_str() {
        return Ok(());
    }
    Err(BootRefusal::ScratchName {
        found: scratch.to_path_buf(),
        want,
    })
}

/// The database and everything SQLite keeps beside it.
pub(crate) const DATABASE_FILES: [&str; 4] = [
    "wheel.db",
    "wheel.db-wal",
    "wheel.db-shm",
    "wheel.db-journal",
];

/// Run on the path as configured, before it is resolved: resolving would follow the link.
pub(crate) fn check_data_dir_is_no_link(data_dir: &Path) -> Result<(), BootRefusal> {
    // A trailing `/` would make lstat follow the last link.
    let path: PathBuf = data_dir.components().collect();
    let found = std::fs::symlink_metadata(&path).map_err(unreadable(&path))?;
    if found.is_symlink() {
        return Err(LayoutError::Symlink { path }.into());
    }
    Ok(())
}

/// Creates what is the engine's to create, and checks every directory it will
/// trust. What the host's root step made is only checked: the engine is not in
/// the agents' group and cannot create for a system uid. Run before any child
/// exists, since the first to need a parent would own it.
///
/// Each is checked as a chain, so none is trusted under a parent that is not.
/// `root_ids` is who must own the directory every project's scratch sits in.
fn prepare_layout(
    data_dir: &Path,
    scratch: &Path,
    ids: Ids,
    root_ids: (u32, u32),
) -> Result<(), BootRefusal> {
    let data = data_dir.join(layout::DATA_DIR.name);
    let (data_uid, data_gid) = ids(layout::DATA_DIR.owner);
    let under_data = |path: &Path, owner, mode| {
        let (uid, gid) = ids(owner);
        verify_chain(&[
            (&data, data_uid, data_gid, layout::DATA_DIR.mode),
            (path, uid, gid, mode),
        ])
    };
    for dir in layout::HOST_DIRS {
        under_data(&data_dir.join(dir.name), dir.owner, dir.mode)?;
    }
    let project = layout::PROJECT_SCRATCH;
    let (uid, gid) = ids(project.owner);
    let root = scratch.parent().unwrap_or(scratch);
    verify_chain(&[
        (root, root_ids.0, root_ids.1, layout::SCRATCH_ROOT_MODE),
        (scratch, uid, gid, project.mode),
    ])?;
    for (rel, mode) in OWN_DIRS {
        let path = data_dir.join(rel);
        create_if_missing(&path, mode)?;
        under_data(&path, Owner::Engine, mode)?;
    }
    private_database(data_dir, ids)
}

fn unreadable(path: &Path) -> impl FnOnce(io::Error) -> BootRefusal + '_ {
    |source| BootRefusal::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn create_if_missing(path: &Path, mode: u32) -> Result<(), BootRefusal> {
    match DirBuilder::new().mode(0o700).create(path) {
        // Set explicitly: mkdir's mode passes through the umask.
        Ok(()) => {
            std::fs::set_permissions(path, Permissions::from_mode(mode)).map_err(unreadable(path))
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(unreadable(path)(e)),
    }
}

fn described(found: &Metadata) -> String {
    let kind = if found.file_type().is_symlink() {
        "a symlink"
    } else if found.is_dir() {
        "a directory"
    } else if found.is_file() {
        "a file"
    } else {
        "a special file"
    };
    format!(
        "{kind} {}:{} mode {:o}",
        found.uid(),
        found.gid(),
        found.mode() & 0o7777
    )
}

/// The database and its sidecars. A missing one is fine: SQLite creates it
/// under the engine's umask.
fn private_database(data_dir: &Path, ids: Ids) -> Result<(), BootRefusal> {
    let (engine, _) = ids(Owner::Engine);
    for name in DATABASE_FILES {
        let path = data_dir.join(name);
        let found = match std::fs::symlink_metadata(&path) {
            Ok(found) => found,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(unreadable(&path)(e)),
        };
        // Refused rather than tightened: who could open it before now is not something a chmod
        // takes back.
        let private = found.is_file()
            && found.uid() == engine
            && found.nlink() == 1
            && found.mode() & 0o7777 == 0o600;
        if !private {
            return Err(BootRefusal::Database {
                found: described(&found),
                path,
                want: "a regular file of the engine's own, mode 0600, with one name".into(),
            });
        }
    }
    Ok(())
}

/// `status` is the text of `/proc/self/status`.
pub fn check_capabilities(status: &str) -> Result<(), BootRefusal> {
    let effective = status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:"))
        .and_then(|hex| u64::from_str_radix(hex.trim(), 16).ok())
        .ok_or(BootRefusal::CapabilitiesUnknown)?;
    if effective == CAP_SETUID | CAP_SETGID {
        Ok(())
    } else {
        Err(BootRefusal::Capabilities(effective))
    }
}

/// The host drops every supplementary group. One that survived would open what it is the group
/// of. `status` is the text of `/proc/self/status`.
pub fn check_groups(status: &str) -> Result<(), BootRefusal> {
    match status.lines().find_map(|line| line.strip_prefix("Groups:")) {
        Some(held) if held.trim().is_empty() => Ok(()),
        held => Err(BootRefusal::Groups(
            held.map_or_else(|| "unknown".into(), |held| held.trim().to_string()),
        )),
    }
}

/// `value` is the text of `/proc/sys/fs/protected_hardlinks`.
pub fn check_hardlinks(value: &str) -> Result<(), BootRefusal> {
    match value.trim() {
        "1" => Ok(()),
        other => Err(BootRefusal::Hardlinks(other.to_string())),
    }
}

/// `entry` is `WHEEL_ENGINE_ENTRY`, which only the docker backend's root step sets: its host has
/// to reach the engine over the container network.
pub fn check_listen(listen: &ListenAddr, entry: Option<&str>) -> Result<(), BootRefusal> {
    match listen {
        ListenAddr::Unix(_) => Ok(()),
        ListenAddr::Tcp(addr) if entry == Some("docker") && addr == "0.0.0.0:7000" => Ok(()),
        ListenAddr::Tcp(addr) => Err(BootRefusal::Listen(format!("tcp://{addr}"))),
    }
}

/// `flag` is what `PR_GET_DUMPABLE` answers.
pub fn check_dumpable(flag: libc::c_int) -> Result<(), BootRefusal> {
    match flag {
        0 => Ok(()),
        _ => Err(BootRefusal::Dumpable),
    }
}

#[cfg(target_os = "linux")]
fn dumpable() -> libc::c_int {
    // SAFETY: takes integers only.
    unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) }
}

/// A split is a Linux thing, and refused elsewhere.
#[cfg(not(target_os = "linux"))]
fn dumpable() -> libc::c_int {
    1
}

/// Everything, in the order it must happen, for an engine that has a uid block.
pub fn prepare(block: UidBlock, data_dir: &Path, scratch: &Path) -> Result<(), BootRefusal> {
    let read = |path: &str| std::fs::read_to_string(path).map_err(unreadable(Path::new(path)));
    check_dumpable(dumpable())?;
    let status = read("/proc/self/status")?;
    check_capabilities(&status)?;
    check_groups(&status)?;
    check_hardlinks(&read("/proc/sys/fs/protected_hardlinks")?)?;
    // SAFETY: takes an integer and cannot fail. Children set their own.
    unsafe { libc::umask(0o077) };
    check_scratch_name(block, scratch)?;
    prepare_layout(data_dir, scratch, &|owner| owner.ids(block), (0, 0))?;
    let _ = PASSED.set(());
    Ok(())
}

/// Set once every check above has passed.
static PASSED: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// What this engine has found itself to be, rather than what it was configured to be.
pub(crate) fn measured_isolation() -> Isolation {
    match PASSED.get() {
        Some(()) => Isolation::EngineSplit,
        None => Isolation::SharedUid,
    }
}

#[cfg(test)]
#[path = "split_tests.rs"]
mod tests;
