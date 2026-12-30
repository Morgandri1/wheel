// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! What must hold before an engine under a uid split serves anything
//! (finding 070, docs/plans/engine-uid-split.md).
//!
//! Every wire check rests on state only the engine can write. Nothing here
//! repairs what it did not make: a directory that is wrong may already hold
//! something planted, so it refuses the boot and is left untouched.

use std::fs::{DirBuilder, Metadata, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use wheel_kernel::spawn::{NodeUid, SystemUid, UidBlock};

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
    #[error("hardlinks_unprotected: fs.protected_hardlinks is {0:?}, want 1")]
    Hardlinks(String),
    #[error("layout_untrusted: {path} is {found}, want {want}")]
    Layout {
        path: PathBuf,
        found: String,
        want: String,
    },
    #[error("process_dumpable: a child of the same user could read the engine's memory")]
    Dumpable,
    #[error("boot_unreadable: {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
}

/// The ids a project's directories are owned by.
#[derive(Debug, Clone, Copy)]
pub struct Ids {
    pub engine_uid: u32,
    pub engine_gid: u32,
    pub agent_gid: u32,
    pub fetch: u32,
    pub vault_credentials: u32,
    pub builder: u32,
}

impl Ids {
    /// Only after [`wheel_kernel::spawn::run_children_in`]: before it, every
    /// system uid reads as the engine's own.
    pub fn for_block(block: UidBlock, engine_gid: u32) -> Self {
        let system = |which| NodeUid::system(which).uid().unwrap_or(block.base());
        Ids {
            engine_uid: block.base(),
            engine_gid,
            agent_gid: block.agent_gid(),
            fetch: system(SystemUid::Fetch),
            vault_credentials: system(SystemUid::VaultCredential),
            builder: system(SystemUid::Builder),
        }
    }
}

struct Dir {
    path: PathBuf,
    uid: u32,
    gid: u32,
    mode: u32,
}

/// What the host's root step made: the engine is not in the agents' group and
/// cannot create a directory for a system uid, so it can only check these.
fn made_by_host(data_dir: &Path, scratch: &Path, ids: Ids) -> Vec<Dir> {
    let dir = |path: PathBuf, uid, gid, mode| Dir {
        path,
        uid,
        gid,
        mode,
    };
    let engine = |rel: &str, mode| dir(data_dir.join(rel), ids.engine_uid, ids.engine_gid, mode);
    let shared = |path, mode| dir(path, ids.engine_uid, ids.agent_gid, mode);
    let system = |rel: &str, uid, mode| dir(data_dir.join(rel), uid, uid, mode);

    let mut all = vec![
        dir(
            data_dir.to_path_buf(),
            ids.engine_uid,
            ids.engine_gid,
            0o711,
        ),
        engine("engine-tmp", 0o700),
        shared(data_dir.join("sock"), 0o750),
        shared(scratch.to_path_buf(), 0o1730),
        system("builder-run", ids.builder, 0o700),
        system("oauth-refresh", ids.vault_credentials, 0o700),
        system("fetch-run", ids.fetch, 0o700),
        system("mirror", ids.fetch, 0o755),
    ];
    all.extend(
        ["creds", "run", "oauth-staging", "tmp", "ws", "repos"]
            .map(|rel| shared(data_dir.join(rel), 0o1730)),
    );
    all
}

/// The engine's alone, so it makes them itself.
const OWN_DIRS: [(&str, u32); 3] = [("chest", 0o700), ("scripts", 0o755), ("builder", 0o700)];

/// Creates what is the engine's to create, then checks every directory it will
/// trust. Run before any child exists: the first to need a parent would own it.
pub fn prepare_layout(data_dir: &Path, scratch: &Path, ids: Ids) -> Result<(), BootRefusal> {
    for dir in made_by_host(data_dir, scratch, ids) {
        verify(&dir)?;
    }
    for (rel, mode) in OWN_DIRS {
        let dir = Dir {
            path: data_dir.join(rel),
            uid: ids.engine_uid,
            gid: ids.engine_gid,
            mode,
        };
        create_if_missing(&dir.path, mode)?;
        verify(&dir)?;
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

fn verify(dir: &Dir) -> Result<(), BootRefusal> {
    let found = std::fs::symlink_metadata(&dir.path).map_err(unreadable(&dir.path))?;
    let right = found.is_dir()
        && found.uid() == dir.uid
        && found.gid() == dir.gid
        && found.mode() & 0o7777 == dir.mode;
    if right {
        return Ok(());
    }
    Err(BootRefusal::Layout {
        path: dir.path.clone(),
        found: described(&found),
        want: format!("a directory {}:{} mode {:o}", dir.uid, dir.gid, dir.mode),
    })
}

/// The database and its sidecars. A missing one is fine: SQLite creates it
/// under the engine's umask.
fn private_database(data_dir: &Path, ids: Ids) -> Result<(), BootRefusal> {
    for name in ["wheel.db", "wheel.db-wal", "wheel.db-shm"] {
        let path = data_dir.join(name);
        let found = match std::fs::symlink_metadata(&path) {
            Ok(found) => found,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(unreadable(&path)(e)),
        };
        let writable_by_agents = found.mode() & 0o002 != 0
            || (found.mode() & 0o020 != 0 && found.gid() == ids.agent_gid);
        if !found.is_file()
            || found.uid() != ids.engine_uid
            || found.nlink() != 1
            || writable_by_agents
        {
            return Err(BootRefusal::Layout {
                found: described(&found),
                path,
                want: "a file of the engine's own that no agent can write".into(),
            });
        }
        std::fs::set_permissions(&path, Permissions::from_mode(0o600))
            .map_err(unreadable(&path))?;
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

/// `value` is the text of `/proc/sys/fs/protected_hardlinks`.
pub fn check_hardlinks(value: &str) -> Result<(), BootRefusal> {
    match value.trim() {
        "1" => Ok(()),
        other => Err(BootRefusal::Hardlinks(other.to_string())),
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
    check_capabilities(&read("/proc/self/status")?)?;
    check_hardlinks(&read("/proc/sys/fs/protected_hardlinks")?)?;
    // SAFETY: takes no arguments and cannot fail.
    let engine_gid = unsafe { libc::getegid() };
    // SAFETY: as above. Children set their own.
    unsafe { libc::umask(0o077) };
    prepare_layout(data_dir, scratch, Ids::for_block(block, engine_gid))
}

#[cfg(test)]
#[path = "split_tests.rs"]
mod tests;
