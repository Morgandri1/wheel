// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The directories the host's root step makes for a project (finding 070,
//! `docs/plans/engine-uid-split.md`, layout table), and the check to run before
//! trusting one.
//!
//! Nothing here creates, chowns or chmods: a directory that differs from the
//! table is refused, because adopting it could hand an agent's plant to
//! whoever uses it next.

use std::io;
use std::os::fd::BorrowedFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::spawn::{SystemUid, UidBlock};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// Engine uid and gid.
    Engine,
    /// Engine uid, agent group: nodes reach their own entries through it.
    AgentShared,
    /// A reserved uid and the gid of the same number.
    System(SystemUid),
}

impl Owner {
    /// `(uid, gid)` within one project's block.
    pub fn ids(self, block: UidBlock) -> (u32, u32) {
        match self {
            Owner::Engine => (block.base(), block.base()),
            Owner::AgentShared => (block.base(), block.agent_gid()),
            Owner::System(system) => {
                let uid = block.system_uid(system);
                (uid, uid)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostDir {
    /// Relative to the project's data dir; empty for the data dir itself.
    pub name: &'static str,
    pub owner: Owner,
    pub mode: u32,
}

impl HostDir {
    const fn new(name: &'static str, owner: Owner, mode: u32) -> Self {
        Self { name, owner, mode }
    }

    /// Check this directory under `base_dir`, for the project holding `block`.
    pub fn verify(&self, base_dir: &Path, block: UidBlock) -> Result<(), LayoutError> {
        let (uid, gid) = self.owner.ids(block);
        verify_dir(&base_dir.join(self.name), uid, gid, self.mode)
    }
}

pub const DATA_DIR: HostDir = HostDir::new("", Owner::Engine, 0o711);
/// The engine's own `TMPDIR`.
pub const ENGINE_TMP: HostDir = HostDir::new("engine-tmp", Owner::Engine, 0o700);
pub const CREDS: HostDir = HostDir::new("creds", Owner::AgentShared, 0o1730);
pub const RUN: HostDir = HostDir::new("run", Owner::AgentShared, 0o1730);
pub const OAUTH_STAGING: HostDir = HostDir::new("oauth-staging", Owner::AgentShared, 0o1730);
pub const NODE_TMP: HostDir = HostDir::new("tmp", Owner::AgentShared, 0o1730);
pub const WORKSPACES: HostDir = HostDir::new("ws", Owner::AgentShared, 0o1730);
pub const REPOS: HostDir = HostDir::new("repos", Owner::AgentShared, 0o1730);
pub const SOCK: HostDir = HostDir::new("sock", Owner::AgentShared, 0o750);
pub const BUILDER_RUN: HostDir =
    HostDir::new("builder-run", Owner::System(SystemUid::Builder), 0o700);
pub const OAUTH_REFRESH: HostDir = HostDir::new(
    "oauth-refresh",
    Owner::System(SystemUid::VaultCredential),
    0o700,
);
pub const FETCH_RUN: HostDir = HostDir::new("fetch-run", Owner::System(SystemUid::Fetch), 0o700);
/// Passable but not listable: a node opens the mirrors it was given by name and
/// learns of no other.
pub const MIRROR: HostDir = HostDir::new("mirror", Owner::System(SystemUid::Fetch), 0o711);

/// Everything under the data dir that the host makes, root-most first.
pub const HOST_DIRS: [HostDir; 13] = [
    DATA_DIR,
    ENGINE_TMP,
    CREDS,
    RUN,
    OAUTH_STAGING,
    NODE_TMP,
    WORKSPACES,
    REPOS,
    SOCK,
    BUILDER_RUN,
    OAUTH_REFRESH,
    FETCH_RUN,
    MIRROR,
];

/// Every project's scratch root lives here. `root:root`, so it has no [`Owner`].
pub const SCRATCH_ROOT: &str = "/tmp/wheel-scratch";
pub const SCRATCH_ROOT_MODE: u32 = 0o711;
/// A project's own scratch root, `SCRATCH_ROOT/<project>`.
pub const PROJECT_SCRATCH: HostDir = HostDir::new("", Owner::AgentShared, 0o1730);

#[derive(Debug, thiserror::Error)]
pub enum LayoutError {
    #[error("symlink: {} is a symbolic link", .path.display())]
    Symlink { path: PathBuf },
    #[error("not_a_dir: {} is not a directory", .path.display())]
    NotADir { path: PathBuf },
    #[error("wrong_owner: {} is owned by uid {got}, want {want}", .path.display())]
    WrongOwner { path: PathBuf, want: u32, got: u32 },
    #[error("wrong_group: {} has gid {got}, want {want}", .path.display())]
    WrongGroup { path: PathBuf, want: u32, got: u32 },
    #[error("wrong_mode: {} has mode {got:o}, want {want:o}", .path.display())]
    WrongMode { path: PathBuf, want: u32, got: u32 },
    /// Missing, or could not be inspected.
    #[error("unreadable: {}: {source}", .path.display())]
    Unreadable { path: PathBuf, source: io::Error },
}

/// `path` is itself a directory, not a link to one, with exactly this owner,
/// group and mode (setuid, setgid and sticky included).
///
/// Links in the parents of `path` are followed: name them in [`verify_chain`].
pub fn verify_dir(path: &Path, uid: u32, gid: u32, mode: u32) -> Result<(), LayoutError> {
    // A trailing `/` or `/.` would make lstat follow the last link.
    let path: PathBuf = path.components().collect();
    let found = std::fs::symlink_metadata(&path);
    check(&path, found, uid, gid, mode)
}

/// [`verify_dir`] for each entry, root first, stopping at the first failure.
pub fn verify_chain(chain: &[(&Path, u32, u32, u32)]) -> Result<(), LayoutError> {
    chain
        .iter()
        .try_for_each(|&(path, uid, gid, mode)| verify_dir(path, uid, gid, mode))
}

/// [`verify_dir`] on an already open directory. Open it with
/// `O_NOFOLLOW | O_DIRECTORY`; `path` only names it in errors.
pub fn verify_fd(
    fd: BorrowedFd<'_>,
    path: &Path,
    uid: u32,
    gid: u32,
    mode: u32,
) -> Result<(), LayoutError> {
    let found = fd
        .try_clone_to_owned()
        .and_then(|fd| std::fs::File::from(fd).metadata());
    check(path, found, uid, gid, mode)
}

fn check(
    path: &Path,
    found: io::Result<std::fs::Metadata>,
    uid: u32,
    gid: u32,
    mode: u32,
) -> Result<(), LayoutError> {
    let path = || path.to_path_buf();
    let found = found.map_err(|source| LayoutError::Unreadable {
        path: path(),
        source,
    })?;
    if found.file_type().is_symlink() {
        return Err(LayoutError::Symlink { path: path() });
    }
    if !found.is_dir() {
        return Err(LayoutError::NotADir { path: path() });
    }
    if found.uid() != uid {
        return Err(LayoutError::WrongOwner {
            path: path(),
            want: uid,
            got: found.uid(),
        });
    }
    if found.gid() != gid {
        return Err(LayoutError::WrongGroup {
            path: path(),
            want: gid,
            got: found.gid(),
        });
    }
    let got = found.mode() & 0o7777;
    if got != mode {
        return Err(LayoutError::WrongMode {
            path: path(),
            want: mode,
            got,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsFd;
    use std::os::unix::fs::{symlink, PermissionsExt};

    use super::*;

    struct Tree {
        root: PathBuf,
        uid: u32,
        gid: u32,
    }

    impl Tree {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("wheel-layout-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&root).unwrap();
            set_mode(&root, 0o700);
            let made = std::fs::metadata(&root).unwrap();
            Self {
                uid: made.uid(),
                gid: made.gid(),
                root,
            }
        }

        fn dir(&self, name: &str, mode: u32) -> PathBuf {
            let path = self.root.join(name);
            std::fs::create_dir(&path).unwrap();
            set_mode(&path, mode);
            path
        }

        fn verify(&self, path: &Path, mode: u32) -> Result<(), LayoutError> {
            verify_dir(path, self.uid, self.gid, mode)
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn set_mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn each_difference_is_its_own_error_and_nothing_is_changed() {
        let t = Tree::new();
        let dir = t.dir("d", 0o1730);
        t.verify(&dir, 0o1730).unwrap();

        assert!(matches!(
            t.verify(&dir, 0o730),
            Err(LayoutError::WrongMode {
                want: 0o730,
                got: 0o1730,
                ..
            })
        ));
        assert!(matches!(
            verify_dir(&dir, t.uid + 1, t.gid, 0o1730),
            Err(LayoutError::WrongOwner { want, got, .. }) if want == t.uid + 1 && got == t.uid
        ));
        assert!(matches!(
            verify_dir(&dir, t.uid, t.gid + 1, 0o1730),
            Err(LayoutError::WrongGroup { want, got, .. }) if want == t.gid + 1 && got == t.gid
        ));
        let file = t.root.join("f");
        std::fs::write(&file, "").unwrap();
        assert!(matches!(
            t.verify(&file, 0o700),
            Err(LayoutError::NotADir { .. })
        ));
        let missing = t.verify(&t.root.join("absent"), 0o700).unwrap_err();
        assert!(matches!(
            &missing,
            LayoutError::Unreadable { source, .. } if source.kind() == io::ErrorKind::NotFound
        ));
        assert!(missing.to_string().contains("absent"), "{missing}");
        assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o7777, 0o1730);
        assert!(!t.root.join("absent").exists());
    }

    #[test]
    fn a_link_to_a_good_directory_is_refused_however_it_is_spelled() {
        let t = Tree::new();
        let real = t.dir("real", 0o700);
        let link = t.root.join("link");
        symlink(&real, &link).unwrap();
        for spelled in ["link", "link/", "link/."] {
            assert!(
                matches!(
                    t.verify(&t.root.join(spelled), 0o700),
                    Err(LayoutError::Symlink { .. })
                ),
                "{spelled}"
            );
        }
    }

    #[test]
    fn a_chain_stops_at_the_first_bad_link_including_one_in_the_middle() {
        let t = Tree::new();
        let mid = t.dir("mid", 0o700);
        let leaf = t.dir("mid/leaf", 0o700);
        let at = |p| -> (&Path, u32, u32, u32) { (p, t.uid, t.gid, 0o700) };
        verify_chain(&[at(&t.root), at(&mid), at(&leaf)]).unwrap();

        let swapped = t.root.join("swapped");
        symlink(&mid, &swapped).unwrap();
        let through = swapped.join("leaf");
        // Alone the leaf looks right, so the chain has to name the parent.
        t.verify(&through, 0o700).unwrap();
        match verify_chain(&[at(&t.root), at(&swapped), at(&through)]) {
            Err(LayoutError::Symlink { path }) => assert_eq!(path, swapped),
            other => panic!("{other:?}"),
        }

        set_mode(&mid, 0o750);
        set_mode(&leaf, 0o750);
        match verify_chain(&[at(&t.root), at(&mid), at(&leaf)]) {
            Err(LayoutError::WrongMode { path, .. }) => assert_eq!(path, mid),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_open_directory_is_checked_through_its_fd() {
        let t = Tree::new();
        let dir = t.dir("d", 0o700);
        let open = std::fs::File::open(&dir).unwrap();
        verify_fd(open.as_fd(), &dir, t.uid, t.gid, 0o700).unwrap();
        assert!(matches!(
            verify_fd(open.as_fd(), &dir, t.uid, t.gid, 0o711),
            Err(LayoutError::WrongMode { .. })
        ));
        let file = t.root.join("f");
        std::fs::write(&file, "").unwrap();
        let open = std::fs::File::open(&file).unwrap();
        assert!(matches!(
            verify_fd(open.as_fd(), &file, t.uid, t.gid, 0o700),
            Err(LayoutError::NotADir { .. })
        ));
    }

    #[test]
    fn the_table_matches_the_plan() {
        let block = UidBlock::new(20_000, 64).unwrap();
        let got: Vec<_> = HOST_DIRS
            .iter()
            .map(|d| {
                let (uid, gid) = d.owner.ids(block);
                (d.name, uid, gid, d.mode)
            })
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
}
