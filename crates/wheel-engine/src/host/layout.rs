// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The directories the host (root) creates for a project's engine and its nodes (plan H4,
//! plan `engine-uid-split.md`, layout table).
//!
//! The host creates only what needs root: the project dir, the dirs whose group is the agent group
//! (which the engine is not in and so cannot hand out), and the dirs a system uid owns. The engine creates its own engine-only
//! dirs (`chest/`, `scripts/`, `builder/` …) itself, and each node's own dirs are created by a child
//! already running as that node.
//!
//! Every entry has one exact owner, group and mode. A missing entry is created that way. An
//! existing one that differs in any respect, or is not a real directory, is refused and left
//! untouched: adopting it could hand an agent's plant to the engine. Pre-split projects are brought
//! to this layout by the migration step before this check runs.

use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, Result};

/// The ids of one project's block.
#[derive(Debug, Clone, Copy)]
pub struct Ids {
    pub engine_uid: u32,
    pub engine_gid: u32,
    pub agent_gid: u32,
    /// The git mirror fetcher, `base + 61`. Each system uid runs in the gid of the same number.
    pub fetch: u32,
    /// Vault credentials (OAuth refresh, vault-bound login), `base + 62`.
    pub vault_credentials: u32,
    /// The Builder, `base + 63`.
    pub builder: u32,
}

impl Ids {
    pub fn for_block(base: u32) -> Self {
        Ids {
            engine_uid: base,
            engine_gid: base,
            agent_gid: base + 1,
            fetch: base + 61,
            vault_credentials: base + 62,
            builder: base + 63,
        }
    }
}

/// Node-created subdirectories live in these: sticky, the agent group may create, nobody lists.
pub const NODE_PARENTS: [&str; 6] = ["creds", "run", "oauth-staging", "tmp", "ws", "repos"];
const NODE_PARENT_MODE: u32 = 0o1730;

/// The engine's own TMPDIR. Engine-only, because nothing the engine reads may sit under a parent
/// the agent group can create in (plan rule B1).
pub const ENGINE_TMP: &str = "engine-tmp";

#[derive(Debug, PartialEq)]
pub struct Entry {
    pub rel: &'static str,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

/// Everything the host creates under a project's data dir, the data dir itself first.
pub fn entries(ids: Ids) -> Vec<Entry> {
    let engine = |rel, mode| Entry {
        rel,
        uid: ids.engine_uid,
        gid: ids.engine_gid,
        mode,
    };
    let shared = |rel, mode| Entry {
        rel,
        uid: ids.engine_uid,
        gid: ids.agent_gid,
        mode,
    };
    let mut all = vec![engine("", 0o711), engine(ENGINE_TMP, 0o700)];
    all.extend(NODE_PARENTS.iter().map(|rel| shared(rel, NODE_PARENT_MODE)));
    all.push(shared("sock", 0o750));
    let system = |rel, uid, mode| Entry {
        rel,
        uid,
        gid: uid,
        mode,
    };
    all.extend([
        system("builder-run", ids.builder, 0o700),
        system("oauth-refresh", ids.vault_credentials, 0o700),
        system("fetch-run", ids.fetch, 0o700),
        system("mirror", ids.fetch, 0o711),
    ]);
    all
}

/// Creates or verifies every entry under `data_dir`.
pub fn ensure(data_dir: &Path, ids: Ids) -> Result<()> {
    for e in entries(ids) {
        ensure_dir(&data_dir.join(e.rel), e.uid, e.gid, e.mode)?;
    }
    Ok(())
}

/// The scratch root `S` for a project: node build caches live under it, so it is a node parent.
pub fn ensure_scratch(path: &Path, ids: Ids) -> Result<()> {
    ensure_dir(path, ids.engine_uid, ids.agent_gid, NODE_PARENT_MODE)
}

/// `path` is a real directory, `uid:gid`, exactly `mode` (permission and sticky/setgid bits).
/// Created that way if missing; refused untouched if anything differs.
pub fn ensure_dir(path: &Path, uid: u32, gid: u32, mode: u32) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => create(path, uid, gid, mode),
        Err(e) => Err(e).with_context(|| format!("inspecting {}", path.display())),
        Ok(found) => verify(path, &found, uid, gid, mode),
    }
}

fn verify(path: &Path, found: &std::fs::Metadata, uid: u32, gid: u32, mode: u32) -> Result<()> {
    let actual = found.mode() & 0o7777;
    anyhow::ensure!(
        found.file_type().is_dir() && found.uid() == uid && found.gid() == gid && actual == mode,
        "refusing to start: {} is {} {}:{} mode {actual:o}, want a directory {uid}:{gid} mode \
         {mode:o} (a project from before the uid split needs its migration first)",
        path.display(),
        if found.file_type().is_symlink() {
            "a symlink"
        } else if found.file_type().is_dir() {
            "a directory"
        } else {
            "not a directory"
        },
        found.uid(),
        found.gid(),
    );
    Ok(())
}

/// Made with `mkdirat` under a no-follow fd of its parent, then owned and moded through its own
/// fd: a name swapped in between is caught (not root's, or not empty) rather than adopted
/// (adversary L3).
fn create(path: &Path, uid: u32, gid: u32, mode: u32) -> Result<()> {
    use super::migrate::{cstr, fchmod, fstat, names, open_dir, open_dir_at};
    use std::os::fd::{AsFd, AsRawFd};
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        anyhow::bail!("{} has no parent", path.display());
    };
    let parent = open_dir(parent)?;
    let name = cstr(&name.to_string_lossy())?;
    // SAFETY: valid fd and name.
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("creating {}", path.display()));
    }
    let dir = open_dir_at(parent.as_fd(), &name)
        .with_context(|| format!("opening {}", path.display()))?;
    // SAFETY: no arguments, cannot fail.
    let me = unsafe { libc::geteuid() };
    let st = fstat(dir.as_fd())?;
    anyhow::ensure!(
        st.st_uid == me && names(dir.as_fd())?.is_empty(),
        "refusing to start: {} was replaced while it was being created",
        path.display()
    );
    // SAFETY: valid fd.
    if unsafe { libc::fchown(dir.as_raw_fd(), uid, gid) } != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| {
            format!(
                "chown {} to {uid}:{gid} (the process backend runs as root)",
                path.display()
            )
        });
    }
    // After the chown, which would clear a setgid bit, and explicitly, since mkdir masks the
    // sticky bit with the umask.
    fchmod(dir.as_fd(), mode)?;
    let made = std::fs::symlink_metadata(path)
        .with_context(|| format!("inspecting {}", path.display()))?;
    verify(path, &made, uid, gid, mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// The host creates exactly what the kernel's table says the engine and nodes may trust:
    /// one table each side, and this keeps them the same (plan B1/AN6).
    #[test]
    fn the_host_layout_is_the_kernels_table() {
        let block = wheel_kernel::spawn::UidBlock::new(20_000, 64).unwrap();
        let kernel: Vec<_> = wheel_kernel::layout::HOST_DIRS
            .iter()
            .map(|d| {
                let (uid, gid) = d.owner.ids(block);
                (d.name, uid, gid, d.mode)
            })
            .collect();
        let host: Vec<_> = entries(Ids::for_block(20_000))
            .into_iter()
            .map(|e| (e.rel, e.uid, e.gid, e.mode))
            .collect();
        assert_eq!(host, kernel);
    }

    fn tempdir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("wheel-layout-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn me() -> Ids {
        // SAFETY: neither call takes arguments or can fail.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        Ids {
            engine_uid: uid,
            engine_gid: gid,
            agent_gid: gid,
            fetch: uid,
            vault_credentials: uid,
            builder: uid,
        }
    }

    fn mode_of(p: &Path) -> u32 {
        std::fs::symlink_metadata(p).unwrap().mode() & 0o7777
    }

    #[test]
    fn the_layout_matches_the_plans_table() {
        let got: Vec<_> = entries(Ids::for_block(20_000))
            .into_iter()
            .map(|e| (e.rel, e.uid, e.gid, e.mode))
            .collect();
        assert_eq!(
            got,
            [
                ("", 20_000, 20_000, 0o711),
                ("engine-tmp", 20_000, 20_000, 0o700),
                ("creds", 20_000, 20_001, 0o1730),
                ("run", 20_000, 20_001, 0o1730),
                ("oauth-staging", 20_000, 20_001, 0o1730),
                ("tmp", 20_000, 20_001, 0o1730),
                ("ws", 20_000, 20_001, 0o1730),
                ("repos", 20_000, 20_001, 0o1730),
                ("sock", 20_000, 20_001, 0o750),
                ("builder-run", 20_063, 20_063, 0o700),
                ("oauth-refresh", 20_062, 20_062, 0o700),
                ("fetch-run", 20_061, 20_061, 0o700),
                ("mirror", 20_061, 20_061, 0o711),
            ]
        );
    }

    #[test]
    fn a_fresh_project_gets_every_entry_with_its_exact_mode_and_a_second_pass_accepts_it() {
        let root = tempdir();
        let data = root.join("p");
        ensure(&data, me()).unwrap();
        for e in entries(me()) {
            assert_eq!(mode_of(&data.join(e.rel)), e.mode, "{:?}", e.rel);
        }
        ensure(&data, me()).expect("idempotent");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn anything_that_differs_is_refused_and_left_as_it_was() {
        let root = tempdir();
        let ids = me();
        let dir = root.join("creds");

        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = ensure_dir(&dir, ids.engine_uid, ids.agent_gid, 0o1730).unwrap_err();
        assert!(err.to_string().contains("mode 755"), "{err}");
        assert_eq!(mode_of(&dir), 0o755, "a refused directory was changed");

        assert!(
            ensure_dir(&dir, ids.engine_uid + 1, ids.agent_gid, 0o755).is_err(),
            "owner"
        );
        assert!(
            ensure_dir(&dir, ids.engine_uid, ids.agent_gid + 1, 0o755).is_err(),
            "group"
        );

        let target = root.join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o1730)).unwrap();
        let link = root.join("ws");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err = ensure_dir(&link, ids.engine_uid, ids.agent_gid, 0o1730).unwrap_err();
        assert!(err.to_string().contains("a symlink"), "{err}");

        let file = root.join("tmp");
        std::fs::write(&file, b"").unwrap();
        let err = ensure_dir(&file, ids.engine_uid, ids.agent_gid, 0o1730).unwrap_err();
        assert!(err.to_string().contains("not a directory"), "{err}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_scratch_root_is_a_node_parent() {
        let root = tempdir();
        let s = root.join("20000");
        ensure_scratch(&s, me()).unwrap();
        assert_eq!(mode_of(&s), 0o1730);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Root only: the real owners, including the agent group the engine is not in.
    #[test]
    fn as_root_the_entries_get_the_blocks_ids() {
        if crate::host::skip_unless_root() {
            return;
        }
        let root = tempdir();
        let data = root.join("p");
        let ids = Ids::for_block(61_128);
        ensure(&data, ids).unwrap();
        for e in entries(ids) {
            let m = std::fs::symlink_metadata(data.join(e.rel)).unwrap();
            assert_eq!(
                (m.uid(), m.gid(), m.mode() & 0o7777),
                (e.uid, e.gid, e.mode)
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Root only. A node finds a mirror only by the key its own alternates name: it may open
    /// mirror/<key>/objects but never list mirror/ (plan engine-uid-split.md, adversary UL-1).
    #[cfg(target_os = "linux")]
    #[test]
    fn as_root_a_node_cannot_list_the_mirrors_but_can_open_one_by_key() {
        use crate::host::as_uid::{in_child, Ended};
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        if crate::host::skip_unless_root() {
            return;
        }
        let root = tempdir();
        // Traversable whatever the runner's umask, so a red run can only mean mirror/.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o711)).unwrap();
        let data = root.join("p");
        let ids = Ids::for_block(61_192);
        ensure(&data, ids).unwrap();
        let objects = data.join("mirror/k/objects");
        std::fs::create_dir_all(&objects).unwrap();
        std::fs::write(objects.join("o"), "x").unwrap();
        for (p, mode) in [
            (data.join("mirror/k"), 0o755),
            (objects.clone(), 0o755),
            (objects.join("o"), 0o644),
        ] {
            std::os::unix::fs::chown(&p, Some(ids.fetch), Some(ids.fetch)).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let path = |p: &Path| CString::new(p.as_os_str().as_bytes()).unwrap();
        let (listing, object) = (path(&data.join("mirror")), path(&objects.join("o")));
        let node = ids.engine_uid + 2;
        let ended = in_child(|| unsafe {
            // SAFETY: plain syscalls in the forked child, on strings built before the fork.
            if libc::setgroups(0, std::ptr::null()) != 0
                || libc::setresgid(ids.agent_gid, ids.agent_gid, ids.agent_gid) != 0
                || libc::setresuid(node, node, node) != 0
            {
                return 10;
            }
            if !libc::opendir(listing.as_ptr()).is_null() {
                return 11;
            }
            let fd = libc::open(object.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
            if fd < 0 {
                return 12;
            }
            libc::close(fd);
            0
        });
        assert_eq!(
            ended,
            Ended::Exited(0),
            "10 setid, 11 listed, 12 not opened"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
