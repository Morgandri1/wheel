// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The uid-split migration's root step (plan H5, plan `engine-uid-split.md` Mechanism 11).
//!
//! Before the split everything under a project's data dir was one uid, so ownership cannot tell an
//! agent's plant from engine state. The engine, run once with `--migrate-uids`, says which node owns
//! which directory; root treats that answer as attacker-influenced, because its inputs come from a
//! database every agent could write. Everything is checked before anything changes, links are never
//! followed, and anything that does not fit the layout is moved to a quarantine dir rather than
//! adopted or deleted.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::io::Read;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use uuid::Uuid;

use super::layout::{Ids, ENGINE_TMP, NODE_PARENTS};

/// Written by the engine into its own `engine-tmp/`, which no agent can create in.
pub const MANIFEST: &str = "uid-manifest.json";
/// Written last, so a migration that did not finish runs again.
pub const MARKER: &str = ".uid-split";
const MANIFEST_MAX: u64 = 1 << 20;
/// Top-level quarantines. The migration keeps only the ones it can attribute (its own, and the
/// engine's from this run); one that predates the run is itself quarantined (adversary M1).
pub(crate) const QUARANTINE_PREFIX: &str = ".quarantine-";
const DB: &str = "wheel.db";
/// A rollback journal is part of the database: kept, and the engine's like the file itself.
const DB_JOURNAL: &str = "wheel.db-journal";
/// Top-level entries the engine owns and the host does not create.
const ENGINE_DIRS: [&str; 2] = ["chest", "scripts"];
/// Top-level names that exist before the split besides the per-node parents and the sidecars.
const PRE_SPLIT_ENTRIES: [&str; 5] = [DB, DB_JOURNAL, "chest", "scripts", ENGINE_TMP];
const DB_SIDECARS: [&str; 2] = ["wheel.db-wal", "wheel.db-shm"];
/// Shared caches agents built under the old `HOME=<data>`. Deleted, not quarantined: they are
/// rebuilt per node off `/data`, and keeping them would spend the disk the migration frees.
const OLD_CACHES: [&str; 8] = [
    ".cargo",
    ".rustup",
    ".npm",
    ".pnpm",
    ".pip",
    ".uv",
    ".playwright",
    ".puppeteer",
];
/// The Builder's old token and turn dirs. Not carried over: any agent could have replaced the
/// token with its own account's (adversary).
pub(crate) const OLD_BUILDER: &str = "builder";
const MB: u64 = 1 << 20;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub version: u32,
    pub base: u32,
    pub nodes: Vec<NodeEntry>,
    /// Always empty until shares land (plan): a non-empty list refuses the manifest. Retired
    /// slots are never here; they exist only in the engine's retired list.
    #[serde(default)]
    pub shared_workspaces: Vec<SharedWorkspace>,
}

impl Manifest {
    /// For a data dir that never had a database: no node owns anything yet.
    pub fn empty(base: u32) -> Self {
        Manifest {
            version: 1,
            base,
            nodes: Vec::new(),
            shared_workspaces: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeEntry {
    pub node: Uuid,
    /// The node's directory name under each per-node parent.
    pub key: String,
    /// The node's dir under the scratch root `S`: the first 12 hex of its id, short for the socket
    /// path limit. Not derived from `key`, and never from the id here: the engine names it.
    pub scratch_key: String,
    pub uid: u32,
    /// `<parent>/<name>`, two components. Outside `ws/`, `<name>` is the node's own key.
    pub paths: Vec<String>,
}

/// A workspace configured on several nodes: the first user's uid, the share's own gid.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedWorkspace {
    pub path: String,
    pub uid: u32,
    pub gid: u32,
}

pub(crate) fn scratch_key_ok(k: &str) -> bool {
    k.len() == 12 && k.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn component_ok(c: &str) -> bool {
    !c.is_empty() && c != "." && c != ".." && c.len() <= 255 && !c.contains(['/', '\0'])
}

/// `<parent>/<name>` with a known parent, or a reason.
fn split_path(path: &str) -> Result<(&str, &str), String> {
    let (parent, name) = path
        .split_once('/')
        .ok_or_else(|| format!("{path:?} is not <parent>/<name>"))?;
    if !NODE_PARENTS.contains(&parent) {
        return Err(format!("{path:?} is not under a per-node parent"));
    }
    if !component_ok(name) {
        return Err(format!("{path:?} has a bad name"));
    }
    Ok((parent, name))
}

/// Every rule from the plan; the first broken one is the error. Nothing is touched until this
/// passes for the whole manifest.
pub fn validate(m: &Manifest, base: u32) -> Result<(), String> {
    check_header(m.version, m.base, base)?;
    let mut paths = HashSet::new();
    validate_nodes(&m.nodes, base, &mut paths, Distinct::Everything)?;
    if !m.shared_workspaces.is_empty() {
        return Err(
            "shared workspaces are not split until shares land; the list must be empty".into(),
        );
    }
    Ok(())
}

/// The node slots of a block: never the engine, the agent group or a system uid.
pub(crate) fn slots(base: u32) -> std::ops::Range<u32> {
    base + 2..base + 61
}

pub(crate) fn check_header(version: u32, found: u32, base: u32) -> Result<(), String> {
    if version != 1 {
        return Err(format!("version {version} is not 1"));
    }
    if found != base {
        return Err(format!("written for block {found}, not {base}"));
    }
    Ok(())
}

/// What must differ between the entries of a node list.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Distinct {
    /// The migration manifest: one entry per live node, so uid, node, key, scratch key and every
    /// path are each unique.
    Everything,
    /// The retired list: only the uid. A node id deleted, re-created and deleted again retires
    /// two slots under the same node, key and scratch key (sdk-runtime's review of fb6d55f7).
    Uid,
}

/// Each node: a slot uid, and a uid, node and key of its own; each path its own and claimed once.
/// Returns the uids.
pub(crate) fn validate_nodes(
    nodes: &[NodeEntry],
    base: u32,
    paths: &mut HashSet<String>,
    distinct: Distinct,
) -> Result<HashSet<u32>, String> {
    let (mut uids, mut ids, mut keys) = (HashSet::new(), HashSet::new(), HashSet::new());
    let mut scratch_keys = HashSet::new();
    for n in nodes {
        if !slots(base).contains(&n.uid) {
            return Err(format!(
                "node {} has uid {} outside the slots",
                n.node, n.uid
            ));
        }
        if !uids.insert(n.uid) {
            return Err(format!("node {} repeats a uid", n.node));
        }
        let live = distinct == Distinct::Everything;
        if live && (!ids.insert(n.node) || !keys.insert(n.key.as_str())) {
            return Err(format!("node {} repeats a node or key", n.node));
        }
        if !component_ok(&n.key) || n.key == OLD_BUILDER {
            return Err(format!("node {} has a bad key", n.node));
        }
        if !scratch_key_ok(&n.scratch_key) || (live && !scratch_keys.insert(n.scratch_key.as_str()))
        {
            return Err(format!("node {} has a bad or repeated scratch_key", n.node));
        }
        for p in &n.paths {
            let (parent, name) = split_path(p)?;
            if parent != "ws" && name != n.key {
                return Err(format!(
                    "node {} claims {p:?}, which is not its own",
                    n.node
                ));
            }
            if !paths.insert(p.clone()) && live {
                return Err(format!("{p:?} is claimed twice"));
            }
        }
    }
    Ok(uids)
}

pub(crate) fn cstr(name: &str) -> Result<CString> {
    CString::new(name).context("name contains a nul")
}

pub(crate) fn last_os(what: impl std::fmt::Display) -> anyhow::Error {
    anyhow::Error::new(std::io::Error::last_os_error()).context(what.to_string())
}

/// `name` in `dir` as a directory fd; a symlink or non-directory fails.
pub(crate) fn open_dir_at(dir: BorrowedFd, name: &CStr) -> std::io::Result<OwnedFd> {
    // SAFETY: valid fd and nul-terminated name; the returned fd is owned below.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fd was just opened and is owned by nobody else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub fn open_dir(path: &Path) -> Result<OwnedFd> {
    let c = CString::new(path.as_os_str().as_encoded_bytes()).context("path contains a nul")?;
    // SAFETY: AT_FDCWD with an absolute or relative path, as std would.
    let cwd = unsafe { BorrowedFd::borrow_raw(libc::AT_FDCWD) };
    open_dir_at(cwd, &c).with_context(|| format!("opening {}", path.display()))
}

pub(crate) fn lstat_at(dir: BorrowedFd, name: &CStr) -> std::io::Result<Option<libc::stat>> {
    // SAFETY: zeroed stat is a valid out-parameter.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: valid fd, name and out-pointer.
    let rc = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        return Ok(Some(st));
    }
    let e = std::io::Error::last_os_error();
    if e.kind() == std::io::ErrorKind::NotFound {
        Ok(None)
    } else {
        Err(e)
    }
}

pub(crate) fn fstat(fd: BorrowedFd) -> std::io::Result<libc::stat> {
    // SAFETY: as above.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st)
}

pub(crate) fn kind(st: &libc::stat) -> u32 {
    st.st_mode & libc::S_IFMT
}

/// The names in a directory, without `.` and `..`.
pub(crate) fn names(dir: BorrowedFd) -> std::io::Result<Vec<CString>> {
    // SAFETY: dup gives fdopendir its own fd, which closedir closes.
    let dup = unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: dup is a directory fd we own; the stream takes it.
    let stream = unsafe { libc::fdopendir(dup) };
    if stream.is_null() {
        let e = std::io::Error::last_os_error();
        unsafe { libc::close(dup) };
        return Err(e);
    }
    // SAFETY: the dup shares the offset with `dir`, so start from the top.
    unsafe { libc::rewinddir(stream) };
    let mut out = Vec::new();
    loop {
        // SAFETY: errno is this thread's; readdir sets it only on an error, so a NULL with it
        // still 0 is the end of the stream (adversary L10).
        unsafe { *libc::__errno_location() = 0 };
        // SAFETY: stream is open; the entry is copied before the next call.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error().is_some_and(|n| n != 0) {
                unsafe { libc::closedir(stream) };
                return Err(e);
            }
            break;
        }
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name.to_bytes() != b"." && name.to_bytes() != b".." {
            out.push(name.to_owned());
        }
    }
    unsafe { libc::closedir(stream) };
    Ok(out)
}

/// `<n>.<the original name's raw bytes>`, cut to fit NAME_MAX; the full name is in the log line
/// (adversary L12: a lossy name could grow past NAME_MAX and refuse the migration forever).
pub(crate) fn quarantine_entry_name(n: u32, name: &CStr) -> CString {
    let mut out = format!("{n}.").into_bytes();
    let room = 255usize.saturating_sub(out.len());
    let raw = name.to_bytes();
    out.extend_from_slice(&raw[..raw.len().min(room)]);
    CString::new(out).expect("a CStr has no interior nul")
}

/// The only way the migration changes an owner, so a test can see every change without root.
pub trait Chown {
    /// `name` in `dir`, never following a link; `None` changes `dir` itself.
    fn chown(&mut self, dir: BorrowedFd, name: Option<&CStr>, uid: u32, gid: u32) -> Result<()>;
}

pub struct Kernel;

impl Chown for Kernel {
    fn chown(&mut self, dir: BorrowedFd, name: Option<&CStr>, uid: u32, gid: u32) -> Result<()> {
        // SAFETY: valid fd and name; AT_SYMLINK_NOFOLLOW never follows a link.
        let rc = unsafe {
            match name {
                None => libc::fchown(dir.as_raw_fd(), uid, gid),
                Some(n) => libc::fchownat(
                    dir.as_raw_fd(),
                    n.as_ptr(),
                    uid,
                    gid,
                    libc::AT_SYMLINK_NOFOLLOW,
                ),
            }
        };
        if rc != 0 {
            return Err(last_os(format_args!("chown to {uid}:{gid}")));
        }
        Ok(())
    }
}

pub(crate) fn fchmod(fd: BorrowedFd, mode: u32) -> Result<()> {
    // SAFETY: valid fd.
    if unsafe { libc::fchmod(fd.as_raw_fd(), mode) } != 0 {
        return Err(last_os(format_args!("chmod {mode:o}")));
    }
    Ok(())
}

/// One migration of one project's data dir.
pub struct Migration<'a> {
    data: OwnedFd,
    data_dir: std::path::PathBuf,
    ids: Ids,
    owner: &'a mut dyn Chown,
    quarantine: Option<OwnedFd>,
    quarantine_name: String,
    moved: u32,
    /// What was moved aside or skipped, for the log.
    pub notes: Vec<String>,
    /// `repos/` children that existed before the engine's migration run, by (dev, ino).
    repos_before: HashSet<(u64, u64)>,
    /// Top-level `.quarantine-*` entries that existed before the engine's run, by (dev, ino).
    quarantines_before: HashSet<(u64, u64)>,
}

impl<'a> Migration<'a> {
    pub fn new(data_dir: &Path, ids: Ids, owner: &'a mut dyn Chown) -> Result<Self> {
        Ok(Migration {
            data: open_dir(data_dir)?,
            data_dir: data_dir.to_path_buf(),
            ids,
            owner,
            quarantine: None,
            // Unguessable, so nothing can be planted under the name beforehand (adversary M1).
            quarantine_name: host_quarantine_name(),
            moved: 0,
            notes: Vec::new(),
            repos_before: HashSet::new(),
            quarantines_before: HashSet::new(),
        })
    }

    /// The top-level `.quarantine-*` entries that existed before the engine's migration run
    /// ([`quarantines_snapshot`]). Before the split every agent ran as the engine uid, so such a
    /// name proves nothing about who made it: it is quarantined itself, never left as an exempt
    /// tree. One made during the run (when no agent ran) is the engine's.
    pub fn with_quarantines_before(mut self, before: HashSet<(u64, u64)>) -> Self {
        self.quarantines_before = before;
        self
    }

    /// The `repos/` children that existed before the engine's migration run ([`repos_snapshot`]).
    /// No `repos/<key>` can be a node's private store before the split, so one the manifest claims
    /// that was already there is a plant with someone's hooks and config: it is quarantined whole,
    /// never handed to the node (adversary E1).
    pub fn with_repos_before(mut self, before: HashSet<(u64, u64)>) -> Self {
        self.repos_before = before;
        self
    }

    /// Reads and checks the engine's manifest: `engine-tmp/` and the file are opened without
    /// following links, and the file must be a single-link regular file the engine owns, under the
    /// size cap, that parses strictly and passes [`validate`].
    pub fn manifest(&self) -> Result<Manifest> {
        let text = read_engine_file(self.data.as_fd(), MANIFEST, self.ids.engine_uid)?
            .context("the engine wrote no uid manifest")?;
        let m: Manifest = serde_json::from_slice(&text).context("parsing the uid manifest")?;
        validate(&m, self.ids.engine_uid).map_err(|e| anyhow::anyhow!("uid manifest: {e}"))?;
        Ok(m)
    }

    fn quarantine_dir(&mut self) -> Result<BorrowedFd<'_>> {
        if self.quarantine.is_none() {
            // The engine moves the old shared `repos/` into a `.quarantine-<ts>` of its own before it
            // writes the manifest; the host's name is random, and a taken name is never adopted.
            let mut n = 0;
            let name = loop {
                let name = cstr(&self.quarantine_name)?;
                // SAFETY: valid fd and name.
                if unsafe { libc::mkdirat(self.data.as_raw_fd(), name.as_ptr(), 0o700) } == 0 {
                    break name;
                }
                let e = std::io::Error::last_os_error();
                if e.kind() != std::io::ErrorKind::AlreadyExists || n == 100 {
                    return Err(
                        anyhow::Error::new(e).context(format!("creating {}", self.quarantine_name))
                    );
                }
                n += 1;
                self.quarantine_name = host_quarantine_name();
            };
            let fd = open_dir_at(self.data.as_fd(), &name)?;
            self.owner
                .chown(fd.as_fd(), None, self.ids.engine_uid, self.ids.engine_gid)?;
            fchmod(fd.as_fd(), 0o700)?;
            self.quarantine = Some(fd);
        }
        Ok(self.quarantine.as_ref().expect("set above").as_fd())
    }

    /// Moves `name` out of `dir` into the quarantine dir, under a fresh name.
    fn quarantine(&mut self, dir: BorrowedFd, name: &CStr, why: &str) -> Result<()> {
        self.moved += 1;
        let shown = name.to_string_lossy().into_owned();
        let to = quarantine_entry_name(self.moved, name);
        let q = self.quarantine_dir()?.as_raw_fd();
        // SAFETY: valid fds and names; rename never follows the link it moves.
        if unsafe { libc::renameat(dir.as_raw_fd(), name.as_ptr(), q, to.as_ptr()) } != 0 {
            return Err(last_os(format_args!("quarantining {shown}")));
        }
        self.notes.push(format!("quarantined {shown}: {why}"));
        Ok(())
    }

    /// Deletes `rel` under the data dir as the engine uid, which owns every pre-split tree, never as
    /// root (plan, adversary Q6): `rm` neither follows a link nor leaves the filesystem. Each
    /// directory on the way is opened without following a link, and rm is given the leaf only
    /// (adversary RM-L1): a planted `run` link cannot aim it elsewhere.
    fn remove_as_engine(&self, rel: &str) -> Result<()> {
        let mut dir = open_dir(&self.data_dir)?;
        let mut parts: Vec<&str> = rel.split('/').collect();
        let leaf = parts.pop().unwrap_or_default();
        anyhow::ensure!(
            component_ok(leaf) && parts.iter().all(|p| component_ok(p)),
            "{rel} is not a plain relative path"
        );
        for part in parts {
            dir = match open_dir_at(dir.as_fd(), &cstr(part)?) {
                Ok(fd) => fd,
                // Missing, or not a real directory (a link, a file): nothing of ours is under it.
                Err(e)
                    if e.kind() == std::io::ErrorKind::NotFound
                        || matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) =>
                {
                    return Ok(())
                }
                Err(e) => return Err(e).with_context(|| format!("opening {part} of {rel}")),
            };
        }
        rm_at(
            dir.as_fd(),
            &cstr(leaf)?,
            Some((self.ids.engine_uid, self.ids.engine_gid)),
        )
        .context("as the engine uid")
    }

    /// Every step, in the plan's order. Callers have checked the block is quiet and read `m`.
    pub fn apply(&mut self, m: &Manifest) -> Result<()> {
        // Every check that can refuse runs before anything changes (adversary L1).
        self.check_db()?;
        self.allowlist()?;
        self.drop_sidecars_and_scripts()?;
        let claims = claims(m, self.ids);
        self.node_parents(&claims)?;
        for c in claims.values() {
            self.tree(c)?;
        }
        self.engine_files()?;
        self.mark()
    }

    /// Unknown top-level entries go to quarantine (U1e). "Known" means what can legitimately exist
    /// BEFORE the split: a name that only the split layout creates (`builder/`, `sock/`, the
    /// system-uid dirs, the marker) was planted by an agent that was then the engine uid, so it is
    /// quarantined and the layout step makes a fresh one (adversary B3). `engine-tmp/` held the
    /// manifest, already read, and may hold a planted retired list: it goes too. A `.quarantine-*`
    /// is kept as it is only when attributable: this migration's own, or one the engine made
    /// during its run (an engine-owned 0700 dir that was not there before). Any other is a
    /// possible plant and is moved into this migration's quarantine (adversary M1).
    fn allowlist(&mut self) -> Result<()> {
        let known: HashSet<&str> = PRE_SPLIT_ENTRIES
            .iter()
            .copied()
            .chain(NODE_PARENTS)
            .chain(DB_SIDECARS)
            .collect();
        for name in names(self.data.as_fd())? {
            let s = name.to_string_lossy().into_owned();
            let data = self.data.try_clone()?;
            if s.starts_with(QUARANTINE_PREFIX) {
                self.attribute_quarantine(data.as_fd(), &name, &s)?;
            } else if known.contains(s.as_str()) {
                continue;
            } else if OLD_CACHES.contains(&s.as_str()) {
                self.delete_as_engine(data.as_fd(), &name, "an old shared cache")?;
            } else {
                self.quarantine(data.as_fd(), &name, "not in the layout before the split")?;
            }
        }
        Ok(())
    }

    fn attribute_quarantine(&mut self, data: BorrowedFd, name: &CStr, shown: &str) -> Result<()> {
        if shown == self.quarantine_name {
            return Ok(());
        }
        let Some(st) = lstat_at(data, name)? else {
            return Ok(());
        };
        let engines = kind(&st) == libc::S_IFDIR
            && st.st_uid == self.ids.engine_uid
            && st.st_mode & 0o7777 == 0o700;
        if engines && !self.quarantines_before.contains(&(st.st_dev, st.st_ino)) {
            return Ok(());
        }
        self.quarantine(data, name, "a quarantine this migration cannot attribute")
    }

    /// Deletes `name` as the engine uid (never root), and if that fails, quarantines it instead:
    /// a tree too deep or too odd to delete still leaves the layout.
    fn delete_as_engine(&mut self, data: BorrowedFd, name: &CStr, why: &str) -> Result<()> {
        let s = name.to_string_lossy().into_owned();
        match self.remove_as_engine(&s) {
            Ok(()) => {
                self.notes.push(format!("deleted {s}: {why}"));
                Ok(())
            }
            Err(e) => self.quarantine(data, name, &format!("{why}; deleting it failed: {e:#}")),
        }
    }

    /// The database is absent, or a single-link regular file: checked before any change, and again
    /// at the end, since the engine replaced a hard-linked one before writing the manifest.
    fn check_db(&self) -> Result<()> {
        for name in [DB, DB_JOURNAL] {
            if let Some(fd) = open_nofollow(self.data.as_fd(), name)? {
                let st = fstat(fd.as_fd())?;
                if kind(&st) != libc::S_IFREG || st.st_nlink != 1 {
                    bail!(
                        "refusing to migrate: {name} has {} links or is not a regular file after \
                         wheel-engine --migrate-uids, which replaces a hard-linked one with a fresh \
                         copy (plan C1-C4); something linked it again while the block was quiet",
                        st.st_nlink
                    );
                }
            }
        }
        Ok(())
    }

    /// The engine checkpointed the database before writing the manifest, so the WAL is empty; it is
    /// removed, never chowned. Scripts are rebuilt by the engine from the database.
    fn drop_sidecars_and_scripts(&mut self) -> Result<()> {
        for side in DB_SIDECARS {
            let n = cstr(side)?;
            // SAFETY: valid fd and name; unlink does not follow a link.
            if unsafe { libc::unlinkat(self.data.as_raw_fd(), n.as_ptr(), 0) } != 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(anyhow::Error::new(e).context(format!("removing {side}")));
                }
            }
        }
        let scripts = cstr("scripts")?;
        if lstat_at(self.data.as_fd(), &scripts)?.is_some() {
            let data = self.data.try_clone()?;
            self.delete_as_engine(data.as_fd(), &scripts, "rebuilt by the engine")?;
        }
        let tmp = cstr(ENGINE_TMP)?;
        if lstat_at(self.data.as_fd(), &tmp)?.is_some() {
            let data = self.data.try_clone()?;
            self.quarantine(data.as_fd(), &tmp, "made fresh after the manifest is read")?;
        }
        Ok(())
    }

    /// Each per-node parent becomes engine : agent group 1730. A parent that is not a real
    /// directory is quarantined (the layout step makes a fresh one). Its children that no node
    /// claims are quarantined too: nothing the engine might read may stay under a parent an agent
    /// could have written.
    fn node_parents(&mut self, claims: &HashMap<(String, String), Claim>) -> Result<()> {
        for parent in NODE_PARENTS {
            let p = cstr(parent)?;
            match lstat_at(self.data.as_fd(), &p)? {
                None => continue,
                Some(st) if kind(&st) != libc::S_IFDIR => {
                    let data = self.data.try_clone()?;
                    self.quarantine(
                        data.as_fd(),
                        &p,
                        "a per-node parent that is not a directory",
                    )?;
                    continue;
                }
                Some(_) => {}
            }
            let fd = open_dir_at(self.data.as_fd(), &p)?;
            self.owner
                .chown(fd.as_fd(), None, self.ids.engine_uid, self.ids.agent_gid)?;
            fchmod(fd.as_fd(), 0o1730)?;
            for child in names(fd.as_fd())? {
                let key = (parent.to_string(), child.to_string_lossy().into_owned());
                if claims.contains_key(&key) {
                    if parent == "repos" && self.existed_before(fd.as_fd(), &child)? {
                        self.quarantine(
                            fd.as_fd(),
                            &child,
                            "claimed, but there before this migration run made any node's store",
                        )?;
                    }
                    continue;
                }
                match (parent, key.1.as_str()) {
                    ("run", OLD_BUILDER) => {
                        self.remove_as_engine(&format!("run/{OLD_BUILDER}"))?;
                        self.notes.push(format!("deleted run/{OLD_BUILDER}"));
                    }
                    ("creds", OLD_BUILDER) => self.quarantine(
                        fd.as_fd(),
                        &child,
                        "the old Builder credential; re-store the Builder credential",
                    )?,
                    _ => self.quarantine(fd.as_fd(), &child, "claimed by no node")?,
                }
            }
        }
        Ok(())
    }

    fn existed_before(&self, dir: BorrowedFd, name: &CStr) -> Result<bool> {
        Ok(lstat_at(dir, name)?
            .is_some_and(|st| self.repos_before.contains(&(st.st_dev, st.st_ino))))
    }

    /// One claimed directory and everything under it, without following a link or crossing a
    /// device. A non-directory with more than one link may be a hardlink to engine state: it is
    /// quarantined, not chowned (U1c).
    fn tree(&mut self, c: &Claim) -> Result<()> {
        let parent = match open_dir_at(self.data.as_fd(), &cstr(&c.parent)?) {
            Ok(fd) => fd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(anyhow::Error::new(e).context(format!("opening {}", c.parent))),
        };
        let name = cstr(&c.name)?;
        let Some(st) = lstat_at(parent.as_fd(), &name)? else {
            return Ok(());
        };
        if kind(&st) != libc::S_IFDIR {
            return self.quarantine(
                parent.as_fd(),
                &name,
                "a claimed path that is not a directory",
            );
        }
        let top = open_dir_at(parent.as_fd(), &name)?;
        let dev = st.st_dev;
        self.owner.chown(top.as_fd(), None, c.uid, c.gid)?;
        fchmod(top.as_fd(), c.mode)?;
        let what = format!("{}/{}", c.parent, c.name);
        walk(top, &what, |dir, entry, st, _| {
            match kind(st) {
                libc::S_IFDIR if st.st_dev != dev => {
                    self.notes.push(format!(
                        "left {what}/…/{}: another filesystem",
                        entry.to_string_lossy()
                    ));
                    Ok(false)
                }
                libc::S_IFDIR => {
                    let sub = open_dir_at(dir, entry)?;
                    self.owner.chown(sub.as_fd(), None, c.uid, c.gid)?;
                    if c.shared {
                        fchmod(sub.as_fd(), (st.st_mode & 0o7777) | 0o2070)?;
                    }
                    Ok(true)
                }
                // Any non-directory: a link, fifo or socket can be hard-linked too.
                _ if st.st_nlink > 1 => {
                    self.quarantine(dir, entry, "a file with more than one link")?;
                    Ok(false)
                }
                _ => {
                    self.owner.chown(dir, Some(entry), c.uid, c.gid)?;
                    Ok(false)
                }
            }
        })
    }

    /// Last (U1d): the database and its journal, each a single-link regular file, become the
    /// engine's, 0600, through the fd that was checked.
    fn engine_files(&mut self) -> Result<()> {
        self.check_db()?;
        let (e_uid, e_gid) = (self.ids.engine_uid, self.ids.engine_gid);
        for name in [DB, DB_JOURNAL] {
            if let Some(fd) = open_nofollow(self.data.as_fd(), name)? {
                let st = fstat(fd.as_fd())?;
                anyhow::ensure!(
                    kind(&st) == libc::S_IFREG && st.st_nlink == 1,
                    "refusing to migrate: {name} changed while the block was quiet"
                );
                self.owner.chown(fd.as_fd(), None, e_uid, e_gid)?;
                fchmod(fd.as_fd(), 0o600)?;
            }
        }
        self.engine_dirs()
    }

    fn engine_dirs(&mut self) -> Result<()> {
        let (e_uid, e_gid) = (self.ids.engine_uid, self.ids.engine_gid);
        for dir in ENGINE_DIRS {
            let n = cstr(dir)?;
            match lstat_at(self.data.as_fd(), &n)? {
                None => {}
                Some(st) if kind(&st) == libc::S_IFDIR => {
                    let d = open_dir_at(self.data.as_fd(), &n)?;
                    self.owner.chown(d.as_fd(), None, e_uid, e_gid)?;
                    fchmod(d.as_fd(), 0o700)?;
                }
                Some(_) => {
                    let data = self.data.try_clone()?;
                    self.quarantine(data.as_fd(), &n, "an engine dir that is not a directory")?;
                }
            }
        }
        self.owner.chown(self.data.as_fd(), None, e_uid, e_gid)?;
        fchmod(self.data.as_fd(), 0o711)
    }

    fn mark(&mut self) -> Result<()> {
        write_marker(self.data.as_fd(), self.owner)
    }
}

/// A file the engine wrote into its own `engine-tmp/`, or `None` if there is none. Neither the dir
/// nor the file is followed through a link; the file must be a single-link regular file the engine
/// owns, under the size cap.
pub(crate) fn read_engine_file(
    data: BorrowedFd,
    name: &str,
    engine_uid: u32,
) -> Result<Option<Vec<u8>>> {
    let tmp = open_dir_at(data, &cstr(ENGINE_TMP)?).context("opening engine-tmp")?;
    let n = cstr(name)?;
    // SAFETY: valid fd and name; the fd is owned below.
    let fd = unsafe {
        libc::openat(
            tmp.as_raw_fd(),
            n.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(anyhow::Error::new(e).context(format!("opening {name}")));
    }
    // SAFETY: just opened, owned by nobody else.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let st = fstat(fd.as_fd()).with_context(|| format!("inspecting {name}"))?;
    if kind(&st) != libc::S_IFREG
        || st.st_nlink != 1
        || st.st_uid != engine_uid
        || st.st_size as u64 > MANIFEST_MAX
    {
        bail!(
            "{name} is not a single-link regular file of the engine's under {MANIFEST_MAX} bytes"
        );
    }
    let mut text = Vec::new();
    std::fs::File::from(fd)
        .take(MANIFEST_MAX + 1)
        .read_to_end(&mut text)
        .with_context(|| format!("reading {name}"))?;
    if text.len() as u64 > MANIFEST_MAX {
        bail!("{name} grew past {MANIFEST_MAX} bytes");
    }
    Ok(Some(text))
}

/// At every start, as root, before the engine runs (adversary B2): the database and each of its
/// sidecars, where present, is a single-link regular file the engine owns, mode 0600. A link, a
/// second name or another owner is refused, never repaired; a looser mode is tightened.
pub fn check_engine_files(data_dir: &Path, engine_uid: u32) -> Result<()> {
    let data = open_dir(data_dir)?;
    for name in [DB, DB_JOURNAL].into_iter().chain(DB_SIDECARS) {
        let fd = open_nofollow(data.as_fd(), name)
            .with_context(|| format!("refusing to start: {name} is not a plain file"))?;
        let Some(fd) = fd else {
            continue;
        };
        let st = fstat(fd.as_fd())?;
        anyhow::ensure!(
            kind(&st) == libc::S_IFREG && st.st_nlink == 1 && st.st_uid == engine_uid,
            "refusing to start: {name} is {} links, uid {}, type {:o}; want one link of a regular \
             file the engine ({engine_uid}) owns",
            st.st_nlink,
            st.st_uid,
            kind(&st)
        );
        if st.st_mode & 0o7777 != 0o600 {
            fchmod(fd.as_fd(), 0o600)?;
        }
    }
    Ok(())
}

/// Every child of `<data>/repos`, by (dev, ino), taken by root before the engine's migration run
/// so the host can tell a store that run made from one that was already there. Empty if there is
/// no `repos/`.
pub fn repos_snapshot(data_dir: &Path) -> Result<HashSet<(u64, u64)>> {
    let data = open_dir(data_dir)?;
    let repos = match open_dir_at(data.as_fd(), &cstr("repos")?) {
        Ok(fd) => fd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(e) => return Err(anyhow::Error::new(e).context("opening repos")),
    };
    let mut out = HashSet::new();
    for child in names(repos.as_fd())? {
        if let Some(st) = lstat_at(repos.as_fd(), &child)? {
            out.insert((st.st_dev, st.st_ino));
        }
    }
    Ok(out)
}

/// The top-level `.quarantine-*` entries of `data_dir`, by (dev, ino), taken by root before the
/// engine's migration run.
pub fn quarantines_snapshot(data_dir: &Path) -> Result<HashSet<(u64, u64)>> {
    let data = open_dir(data_dir)?;
    let mut out = HashSet::new();
    for name in names(data.as_fd())? {
        if name.to_bytes().starts_with(QUARANTINE_PREFIX.as_bytes()) {
            if let Some(st) = lstat_at(data.as_fd(), &name)? {
                out.insert((st.st_dev, st.st_ino));
            }
        }
    }
    Ok(out)
}

/// Unguessable, so nothing can be planted under the name beforehand (adversary M1).
fn host_quarantine_name() -> String {
    format!("{QUARANTINE_PREFIX}host-{}", Uuid::new_v4().simple())
}

/// Records that this data dir is in the split layout, so no later start migrates it again.
pub fn write_marker(data: BorrowedFd, owner: &mut dyn Chown) -> Result<()> {
    let n = cstr(MARKER)?;
    // SAFETY: valid fd and name; O_EXCL with O_NOFOLLOW never opens anything already there.
    let fd = unsafe {
        libc::openat(
            data.as_raw_fd(),
            n.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(last_os("writing the uid-split marker"));
    }
    // SAFETY: just opened.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let root = marker_owner();
    owner.chown(fd.as_fd(), None, root, root)?;
    let file = std::fs::File::from(fd);
    std::io::Write::write_all(&mut &file, b"1\n")?;
    file.sync_all()?;
    Ok(())
}

/// Whoever runs the migration: root in production. Before the split every agent was the engine
/// uid and owned the data dir, so a marker anyone else owns proves nothing (adversary B2).
fn marker_owner() -> u32 {
    // SAFETY: no arguments, cannot fail.
    unsafe { libc::geteuid() }
}

/// Whether the data dir has been brought to (or created in) the split layout: the marker is a
/// single-link regular file the migration's owner wrote, read through a no-follow fd. Anything
/// else at that name is a plant, and the migration runs (and quarantines it). Only a missing dir
/// or marker reads as unmarked; any other error is an error, so running out of fds never re-runs
/// the migration on a split dir (adversary L9).
pub fn is_marked(data_dir: &Path) -> Result<bool> {
    let data = match open_dir(data_dir) {
        Ok(d) => d,
        Err(e) if is_not_found(&e) => return Ok(false),
        Err(e) => return Err(e),
    };
    let marked = match open_nofollow(data.as_fd(), MARKER) {
        Ok(Some(fd)) => {
            let st = fstat(fd.as_fd())?;
            kind(&st) == libc::S_IFREG && st.st_nlink == 1 && st.st_uid == marker_owner()
        }
        Ok(None) => false,
        // A link at the marker's name: O_NOFOLLOW refuses it, and a plant is not a marker.
        Err(e)
            if e.root_cause()
                .downcast_ref::<std::io::Error>()
                .and_then(|io| io.raw_os_error())
                == Some(libc::ELOOP) =>
        {
            false
        }
        Err(e) => return Err(e),
    };
    Ok(marked)
}

fn is_not_found(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
    })
}

/// `name` in `dir` opened read-only without following a link or blocking on a fifo; `None` if
/// absent.
pub(crate) fn open_nofollow(dir: BorrowedFd, name: &str) -> Result<Option<OwnedFd>> {
    let n = cstr(name)?;
    // SAFETY: valid fd and name; the fd is owned below.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            n.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(anyhow::Error::new(e).context(format!("opening {name}")));
    }
    // SAFETY: just opened.
    Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// How deep [`walk`] descends, and how many entries it visits, before it refuses. Each level holds
/// one fd; the caps bound the fds and the time a planted tree can cost (adversary M2). Deleting is
/// never a walk: [`rm_at`].
pub(crate) const REMOVE_MAX_DEPTH: usize = 256;
pub(crate) const REMOVE_MAX_ENTRIES: u64 = 4_000_000;

/// Visits every entry under `top`, depth first, without following a link: `visit(dir, name,
/// lstat, depth)` with `depth` 0 for `top`'s own entries, and returns whether to descend into that
/// entry. A dir is opened only when its turn comes, so the fds held are bounded by the depth, not
/// the width. Past [`REMOVE_MAX_DEPTH`] or [`REMOVE_MAX_ENTRIES`] it stops with an error naming
/// `what`, never a panic or a stack overflow (adversary M2). A dir is re-opened by name when its
/// turn comes and must still be the dir its lstat saw (same device and inode); one swapped in
/// meanwhile stops the walk with an error (adversary 2/4 on ef07aaa7).
pub(crate) fn walk(
    top: OwnedFd,
    what: &str,
    visit: impl FnMut(BorrowedFd, &CStr, &libc::stat, usize) -> Result<bool>,
) -> Result<()> {
    walk_counting(top, what, |_| true, u64::MAX, visit).map(|_| ())
}

/// How a [`walk_counting`] ended.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Walked {
    Whole,
    /// It stopped, without error, after visiting `uncounted_cap` entries it does not count.
    StoppedAtUncounted,
}

/// [`walk`], where only entries `counts` accepts count toward [`REMOVE_MAX_ENTRIES`]: a sweep of a
/// shared dir counts only what the uid it sweeps owns, so another tenant's files can never trip
/// the cap for it (adversary 6 on ef07aaa7). The others are bounded apart: past `uncounted_cap`
/// of them the walk stops early and says so, rather than failing, so another tenant's files
/// can cost a sweep only bounded time (adversary WC-1).
pub(crate) fn walk_counting(
    top: OwnedFd,
    what: &str,
    counts: impl Fn(&libc::stat) -> bool,
    uncounted_cap: u64,
    mut visit: impl FnMut(BorrowedFd, &CStr, &libc::stat, usize) -> Result<bool>,
) -> Result<Walked> {
    use std::rc::Rc;
    let (mut seen, mut others) = (0u64, 0u64);
    type Pending = (
        Rc<OwnedFd>,
        Option<(CString, libc::dev_t, libc::ino_t)>,
        usize,
    );
    let mut stack: Vec<Pending> = vec![(Rc::new(top), None, 0)];
    while let Some((parent, name, depth)) = stack.pop() {
        let dir = match name {
            None => parent,
            Some((n, dev, ino)) => match open_dir_at(parent.as_fd(), &n) {
                Ok(fd) => {
                    let st = fstat(fd.as_fd())?;
                    anyhow::ensure!(
                        st.st_dev == dev && st.st_ino == ino,
                        "{} under {what} was replaced during the walk",
                        n.to_string_lossy()
                    );
                    Rc::new(fd)
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(anyhow::Error::new(e)
                        .context(format!("opening {} under {what}", n.to_string_lossy())))
                }
            },
        };
        for entry in names(dir.as_fd())? {
            let Some(st) = lstat_at(dir.as_fd(), &entry)? else {
                continue;
            };
            if counts(&st) {
                seen += 1;
            } else {
                others += 1;
                if others > uncounted_cap {
                    return Ok(Walked::StoppedAtUncounted);
                }
            }
            anyhow::ensure!(
                seen <= REMOVE_MAX_ENTRIES,
                "{what} holds more than {REMOVE_MAX_ENTRIES} entries"
            );
            if visit(dir.as_fd(), &entry, &st, depth)? {
                anyhow::ensure!(
                    depth + 1 < REMOVE_MAX_DEPTH,
                    "{what} is deeper than {REMOVE_MAX_DEPTH} levels"
                );
                stack.push((dir.clone(), Some((entry, st.st_dev, st.st_ino)), depth + 1));
            }
        }
    }
    Ok(Walked::Whole)
}

/// Deletes `name` in `dir`, whatever it is, with `rm -rf --one-file-system` in a child process
/// (adversary M2, sdk's ruling): root never walks a tree it is deleting. The child starts in `dir`
/// through `fchdir` on the fd, so nothing above it is resolved again, and when the host is root it
/// runs as `owner` (the tree's owner uid and a gid) before it touches anything. GNU rm walks with
/// fts: no recursion depth, no link followed, no mount crossed. Whatever a tree does to rm, the
/// host goes on; a failure is rm's exit and the last line it printed.
pub(crate) fn rm_at(dir: BorrowedFd, name: &CStr, owner: Option<(u32, u32)>) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;
    let shown = name.to_string_lossy();
    let mut cmd = std::process::Command::new("/bin/rm");
    cmd.args(["-rf", "--one-file-system", "--"])
        .arg(std::ffi::OsStr::from_bytes(name.to_bytes()))
        .env_clear();
    // SAFETY: no arguments, cannot fail.
    if let (Some((uid, gid)), 0) = (owner, unsafe { libc::geteuid() }) {
        cmd.uid(uid).gid(gid);
    }
    let raw = dir.as_raw_fd();
    // SAFETY: runs in the child after fork, before exec, while `raw` (close-on-exec) is still
    // open; fchdir is async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fchdir(raw) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
    let out = output_within(cmd, RM_TIMEOUT)
        .with_context(|| format!("deleting {shown}"))?
        .with_context(|| {
            format!(
                "deleting {shown}: rm ran past {}s and was killed",
                RM_TIMEOUT.as_secs()
            )
        })?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    // rm names paths a tenant chose; they reach the log and the project's status (RM-L2).
    let last: String = stderr
        .lines()
        .last()
        .unwrap_or("")
        .chars()
        .take(512)
        .collect();
    let last = inert(&last);
    anyhow::ensure!(
        out.status.success(),
        "deleting {shown}: rm exited with {}: {last}",
        out.status
    );
    Ok(())
}

/// One line that names paths agents chose (the engine's report, a refusal, rm's error), made safe
/// for a log line, the API status and a terminal: every control character (escapes, CR, NUL, …)
/// and every invisible format character that can reorder or hide text (bidi overrides and
/// isolates, zero-width marks, BOM; adversary IN-1), as well as the line and paragraph separators
/// some viewers break on, is shown escaped, never passed through. The one sanitiser for d5b3fcd0,
/// U4-L2 and RM-L2.
pub(crate) fn inert(line: &str) -> String {
    line.chars()
        .flat_map(|c| -> Box<dyn Iterator<Item = char>> {
            if c.is_control() || is_invisible_format(c) {
                Box::new(c.escape_default())
            } else {
                Box::new(std::iter::once(c))
            }
        })
        .collect()
}

/// The Unicode format characters a line can use to look like something else: soft hyphen,
/// Arabic and Mongolian marks, zero-width chars and directional marks, bidi embeddings, overrides
/// and isolates, invisible operators, BOM, interlinear annotations and tags.
fn is_invisible_format(c: char) -> bool {
    matches!(c,
        '\u{ad}' | '\u{61c}' | '\u{180e}'
        | '\u{200b}'..='\u{200f}'
        | '\u{2028}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}'
        | '\u{feff}'
        | '\u{fff9}'..='\u{fffb}'
        | '\u{e0000}'..='\u{e007f}')
}

/// How long one [`rm_at`] may run before its process group is killed (adversary L14).
pub(crate) const RM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1800);

/// Runs `cmd` in a process group of its own and collects its output, or kills the whole group and
/// returns `None` once `limit` has passed.
pub(crate) fn output_within(
    mut cmd: std::process::Command,
    limit: std::time::Duration,
) -> Result<Option<std::process::Output>> {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = cmd.spawn().context("spawning")?;
    let pgid = child.id() as libc::pid_t;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(limit) {
        Ok(out) => Ok(Some(out.context("waiting")?)),
        Err(_) => {
            // SAFETY: the group this call made. It still has a member until the waiting thread
            // finishes (the leader, or a child holding the output pipes open), so its id cannot
            // belong to anyone else.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
            let _ = rx.recv();
            Ok(None)
        }
    }
}

/// Bytes under `path`, without following a link or leaving its filesystem; 0 if it is missing.
fn tree_bytes(dir: BorrowedFd, name: &CStr) -> Result<u64> {
    let Some(st) = lstat_at(dir, name)? else {
        return Ok(0);
    };
    if kind(&st) != libc::S_IFDIR {
        return Ok(st.st_size.max(0) as u64);
    }
    let mut total = 0;
    walk(
        open_dir_at(dir, name)?,
        &name.to_string_lossy(),
        |_, _, c, _| {
            if kind(c) == libc::S_IFDIR {
                return Ok(c.st_dev == st.st_dev);
            }
            total += c.st_size.max(0) as u64;
            Ok(false)
        },
    )?;
    Ok(total)
}

/// What the migration needs free on `/data` (plan): the mirror, about the size of today's shared
/// `repos/`; one more copy of it for each git workspace, since each node gets a private store
/// built from it while the old one stays in quarantine; 8 MiB for each node's own gitdir; and a
/// 256 MiB margin. Nodes are counted by their `creds/` dirs and git workspaces by a `.git` in a
/// `ws/` entry, since the manifest does not exist yet. What the migration deletes is not counted.
pub fn space_needed(data_dir: &Path) -> Result<u64> {
    let data = open_dir(data_dir)?;
    let repos = tree_bytes(data.as_fd(), &cstr("repos")?)?;
    let nodes = match open_dir_at(data.as_fd(), &cstr("creds")?) {
        Ok(creds) => names(creds.as_fd())?.len() as u64,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(anyhow::Error::new(e).context("counting creds/")),
    };
    let git_workspaces = match open_dir_at(data.as_fd(), &cstr("ws")?) {
        Ok(ws) => {
            let mut n = 0u64;
            for w in names(ws.as_fd())? {
                if let Ok(d) = open_dir_at(ws.as_fd(), &w) {
                    n += u64::from(lstat_at(d.as_fd(), &cstr(".git")?)?.is_some());
                }
            }
            n
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(anyhow::Error::new(e).context("counting ws/")),
    };
    Ok(repos * (1 + git_workspaces) + nodes * 8 * MB + 256 * MB)
}

/// Makes the scratch root `root:root 0711`, once, at host boot (plan Q2). A root in any other
/// state may have been made by a tenant before the split, so it is quarantined by
/// [`move_aside`] (never chowned by path, never adopted, never walked) and a fresh one made with
/// `mkdir`. Returns the quarantine's path, for the log. A name taken again between the rename and
/// the `mkdir` refuses.
pub fn reset_scratch_root(
    root: &Path,
    owner: &mut dyn Chown,
    root_uid: u32,
) -> Result<Option<std::path::PathBuf>> {
    use std::os::unix::fs::MetadataExt;
    let parent = root.parent().context("the scratch root has no parent")?;
    let parent_fd = open_dir(parent)?;
    let name = cstr(
        root.file_name()
            .context("the scratch root has no name")?
            .to_str()
            .context("the scratch root is not utf-8")?,
    )?;
    let ok = |m: &std::fs::Metadata| {
        m.file_type().is_dir()
            && m.uid() == root_uid
            && m.gid() == root_uid
            && m.mode() & 0o7777 == 0o711
    };
    let mut moved = None;
    match std::fs::symlink_metadata(root) {
        Ok(m) if ok(&m) => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("inspecting {}", root.display())),
        Ok(_) => moved = Some(parent.join(move_aside(parent_fd.as_fd(), &name, owner, root_uid)?)),
    }
    // SAFETY: valid fd and name.
    if unsafe { libc::mkdirat(parent_fd.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
        return Err(last_os(format_args!(
            "refusing to start projects: {} was taken again while being replaced",
            root.display()
        )));
    }
    let fd = open_dir_at(parent_fd.as_fd(), &name)?;
    owner.chown(fd.as_fd(), None, root_uid, root_uid)?;
    fchmod(fd.as_fd(), 0o711)?;
    Ok(moved)
}

/// At every host boot, after [`reset_scratch_root`] and before any project starts: every
/// per-project `S` under the scratch root is moved, whatever its owner or mode, into one fresh
/// root-only `.reset-<random>` dir under the root, so no scratch survives into a block the host may
/// hand out again after losing `host.db`. Each project's start makes its `S` anew.
/// Dot names are not scratches and stay: only the host makes entries in its own root (adversary
/// on dc68c9ea). A holding dir an earlier boot left is removed by the caller ([`leftover_resets`]).
/// An entry that cannot be moved is named in `failed`, the others still move, and the caller
/// refuses that project's start until a later boot moves it.
#[derive(Debug, Default, PartialEq)]
pub struct ScratchReset {
    /// The holding dir's name, `None` when there was nothing to move; the caller removes it.
    pub hold: Option<String>,
    pub failed: Vec<String>,
}

pub fn reset_project_scratches(
    root: &Path,
    owner: &mut dyn Chown,
    root_uid: u32,
) -> Result<ScratchReset> {
    reset_with(root, owner, root_uid, &mut move_noreplace)
}

/// The move [`reset_project_scratches`] makes for each entry: `name` from `from` to `to`, as
/// itself (a link stays a link), never replacing anything.
type Renamer<'a> = dyn FnMut(BorrowedFd, &CStr, BorrowedFd) -> std::io::Result<()> + 'a;

fn move_noreplace(from: BorrowedFd, name: &CStr, to: BorrowedFd) -> std::io::Result<()> {
    // SAFETY: valid fds and names; the rename moves a link as itself, and never replaces.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            from.as_raw_fd(),
            name.as_ptr(),
            to.as_raw_fd(),
            name.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn reset_with(
    root: &Path,
    owner: &mut dyn Chown,
    root_uid: u32,
    rename: &mut Renamer,
) -> Result<ScratchReset> {
    let root_fd = open_dir(root)?;
    let entries: Vec<CString> = names(root_fd.as_fd())?
        .into_iter()
        .filter(|n| !n.to_bytes().starts_with(b"."))
        .collect();
    if entries.is_empty() {
        return Ok(ScratchReset::default());
    }
    let hold = format!("{RESET_PREFIX}{}", Uuid::new_v4().simple());
    let hold_c = cstr(&hold)?;
    // SAFETY: valid fd and name.
    if unsafe { libc::mkdirat(root_fd.as_raw_fd(), hold_c.as_ptr(), 0o700) } != 0 {
        return Err(last_os("making the scratch reset dir"));
    }
    let hold_fd = open_dir_at(root_fd.as_fd(), &hold_c)?;
    owner.chown(hold_fd.as_fd(), None, root_uid, root_uid)?;
    fchmod(hold_fd.as_fd(), 0o700)?;
    let mut failed = Vec::new();
    for name in entries {
        if let Err(e) = rename(root_fd.as_fd(), &name, hold_fd.as_fd()) {
            let shown = name.to_string_lossy().into_owned();
            tracing::error!(scratch = %shown, error = %e, "could not move a project scratch aside");
            failed.push(shown);
        }
    }
    Ok(ScratchReset {
        hold: Some(hold),
        failed,
    })
}

/// A holding dir an earlier boot left: a `.reset-*` dir root owns, 0700, not a link. Nothing else
/// of that name is ever removed.
fn is_own_reset(dir: BorrowedFd, name: &CStr, root_uid: u32) -> Result<bool> {
    if !name.to_bytes().starts_with(RESET_PREFIX.as_bytes()) {
        return Ok(false);
    }
    Ok(lstat_at(dir, name)?.is_some_and(|st| {
        kind(&st) == libc::S_IFDIR && st.st_uid == root_uid && st.st_mode & 0o7777 == 0o700
    }))
}

/// Prefix of the holding dirs [`reset_project_scratches`] makes.
pub const RESET_PREFIX: &str = ".reset-";

/// The entries of a holding dir made by [`reset_project_scratches`] (or left by an earlier boot)
/// that root may delete now: nothing is alive in the block an entry's name gives (a base uid)
/// nor under the uid that owns it (sdk d8a824f7, condition 2). Run while the holding dir is
/// already root's 0700, so passing once is passing for good: the tree is reachable only through
/// an fd opened before, and no process that could hold one is left. Must run at boot before any
/// project starts. What fails stays in the holding dir and is logged by name.
pub fn quiet_reset_entries(
    root: &Path,
    hold: &str,
    proc_root: &Path,
    stride: u32,
) -> Result<Vec<CString>> {
    let hold_fd = open_reset(root, hold)?;
    let mut quiet = Vec::new();
    for name in names(hold_fd.as_fd()).context("listing a holding dir")? {
        let Some(st) = lstat_at(hold_fd.as_fd(), &name)? else {
            continue;
        };
        let mut blocks = vec![(st.st_uid, 1)];
        if let Ok(base) = name.to_string_lossy().parse::<u32>() {
            blocks.push((base, stride));
        }
        match alive_in(proc_root, &blocks)? {
            None => quiet.push(name),
            Some(pid) => tracing::error!(
                held = %hold,
                entry = %name.to_string_lossy(),
                pid,
                "a process of its uid block is alive; left in the holding dir"
            ),
        }
    }
    Ok(quiet)
}

/// Deletes `entries` of a holding dir with [`rm_at`], each starting from the holding dir's own fd
/// (sdk d8a824f7, condition 1), then the dir itself once empty. Root runs it, a named M2
/// exception: the scratches belong to many uids, so no one owner could. `entries` are what
/// [`quiet_reset_entries`] passed.
pub fn remove_reset(root: &Path, hold: &str, entries: &[CString]) -> Result<()> {
    let hold_fd = open_reset(root, hold)?;
    for entry in entries {
        rm_at(hold_fd.as_fd(), entry, None)?;
    }
    let kept = names(hold_fd.as_fd()).context("listing a holding dir")?;
    anyhow::ensure!(
        kept.is_empty(),
        "{} entries stay in {hold}: a process of their uid block was alive",
        kept.len()
    );
    let root_fd = open_dir(root)?;
    // SAFETY: valid fd and name; removes an empty dir, follows nothing.
    if unsafe {
        libc::unlinkat(
            root_fd.as_raw_fd(),
            cstr(hold)?.as_ptr(),
            libc::AT_REMOVEDIR,
        )
    } != 0
    {
        return Err(last_os(format!("removing {hold}")));
    }
    Ok(())
}

fn open_reset(root: &Path, hold: &str) -> Result<OwnedFd> {
    anyhow::ensure!(
        hold.starts_with(RESET_PREFIX) && component_ok(hold),
        "{hold} is not a reset dir"
    );
    let root_fd = open_dir(root)?;
    open_dir_at(root_fd.as_fd(), &cstr(hold)?).with_context(|| format!("opening {hold}"))
}

/// The first process alive in any of `blocks` (`(first uid, count)`), uid 0 never counted.
fn alive_in(proc_root: &Path, blocks: &[(u32, u32)]) -> Result<Option<i32>> {
    for &(first, count) in blocks {
        let (first, count) = if first == 0 {
            (1, count.saturating_sub(1))
        } else {
            (first, count)
        };
        if count == 0 {
            continue;
        }
        if let Some(pid) = block_process(proc_root, first, count)? {
            return Ok(Some(pid));
        }
    }
    Ok(None)
}

/// Prefix of the holding dir [`remove_held`] makes beside what it deletes.
pub const REMOVE_PREFIX: &str = ".remove-";

/// Root's own delete of a tree no one uid owns (the named M2 exceptions: a destroyed project,
/// what a new block must not inherit), on sdk's two conditions (d8a824f7). The tree is first
/// renamed into a fresh root 0700 holding dir beside it, so [`rm_at`] starts from that dir's fd
/// and root resolves nothing a tenant can reach. Then nothing of `blocks` may be alive: checked
/// after the rename, passing once is passing for good. A live process refuses, and the tree
/// stays in the holding dir, named in the error. A missing tree is nothing to do.
pub fn remove_held(path: &Path, proc_root: &Path, blocks: &[(u32, u32)]) -> Result<()> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        bail!("{} has no parent", path.display());
    };
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("looking at {}", path.display())),
        Ok(_) => {}
    }
    let parent_fd = open_dir(parent)?;
    let name = CString::new(name.as_encoded_bytes()).context("a nul in the name")?;
    let hold = format!("{REMOVE_PREFIX}{}", uuid::Uuid::new_v4().simple());
    let hold_c = cstr(&hold)?;
    // SAFETY: valid fd and name.
    if unsafe { libc::mkdirat(parent_fd.as_raw_fd(), hold_c.as_ptr(), 0o700) } != 0 {
        return Err(last_os(format!("making {hold}")));
    }
    let hold_fd =
        open_dir_at(parent_fd.as_fd(), &hold_c).with_context(|| format!("opening {hold}"))?;
    fchmod(hold_fd.as_fd(), 0o700)?;
    let held = parent.join(&hold);
    if let Err(e) = move_noreplace(parent_fd.as_fd(), &name, hold_fd.as_fd()) {
        // SAFETY: valid fd and name; the dir is still empty.
        unsafe { libc::unlinkat(parent_fd.as_raw_fd(), hold_c.as_ptr(), libc::AT_REMOVEDIR) };
        if e.kind() == std::io::ErrorKind::NotFound {
            return Ok(());
        }
        return Err(e).with_context(|| format!("setting {} aside", path.display()));
    }
    if let Some(pid) = alive_in(proc_root, blocks)? {
        bail!(
            "refusing to delete {}: pid {pid} of its uid block is alive; it stays in {}",
            path.display(),
            held.display()
        );
    }
    rm_at(hold_fd.as_fd(), &name, None)?;
    // SAFETY: valid fd and name; removes the now empty dir, follows nothing.
    if unsafe { libc::unlinkat(parent_fd.as_raw_fd(), hold_c.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
        return Err(last_os(format!("removing {}", held.display())));
    }
    Ok(())
}

/// Holding dirs an earlier boot did not finish removing: only root's own 0700 `.reset-*` dirs.
pub fn leftover_resets(root: &Path, root_uid: u32) -> Result<Vec<String>> {
    let root_fd = open_dir(root)?;
    let mut out = Vec::new();
    for n in names(root_fd.as_fd())? {
        if is_own_reset(root_fd.as_fd(), &n, root_uid)? {
            out.extend(n.into_string().ok());
        }
    }
    Ok(out)
}

/// Engine holding dirs with their base, and the look-alikes only to be named.
pub type EngineResets = (Vec<(String, u32)>, Vec<String>);

/// The `.reset-*` entries at the scratch root that are not root's own holding dirs: an
/// engine-owned 0700 dir (not a link) whose owner is a block base is a pre-split scratch's holding
/// dir whose delete was cut short (prepare's `retire_old_scratch`), returned with that base; every
/// other such name is only reported.
pub fn engine_resets(root: &Path, root_uid: u32, bases: &[u32]) -> Result<EngineResets> {
    let root_fd = open_dir(root)?;
    let (mut engine, mut other) = (Vec::new(), Vec::new());
    for n in names(root_fd.as_fd())? {
        if !n.to_bytes().starts_with(RESET_PREFIX.as_bytes())
            || is_own_reset(root_fd.as_fd(), &n, root_uid)?
        {
            continue;
        }
        let st = lstat_at(root_fd.as_fd(), &n)?;
        let Ok(shown) = n.into_string() else {
            continue;
        };
        match st {
            Some(st)
                if kind(&st) == libc::S_IFDIR
                    && st.st_mode & 0o7777 == 0o700
                    && bases.contains(&st.st_uid) =>
            {
                engine.push((shown, st.st_uid))
            }
            Some(_) => other.push(shown),
            None => {}
        }
    }
    Ok((engine, other))
}

/// Empties an engine-owned holding dir by `rm` as that engine (each entry, never root's walk),
/// then root removes the empty dir. Its owner and mode are checked again on the opened fd.
pub fn remove_engine_reset(root: &Path, hold: &str, base: u32) -> Result<()> {
    let root_fd = open_dir(root)?;
    let hold_c = cstr(hold)?;
    anyhow::ensure!(
        hold.starts_with(RESET_PREFIX) && component_ok(hold),
        "{hold} is not a holding dir"
    );
    let hold_fd = open_dir_at(root_fd.as_fd(), &hold_c)?;
    let st = fstat(hold_fd.as_fd())?;
    anyhow::ensure!(
        st.st_uid == base && st.st_mode & 0o7777 == 0o700,
        "{hold} changed: no longer the engine's 0700 holding dir"
    );
    for entry in names(hold_fd.as_fd())? {
        rm_at(hold_fd.as_fd(), &entry, Some((base, base)))?;
    }
    // SAFETY: valid fd and name; removes only an empty dir, follows nothing.
    if unsafe { libc::unlinkat(root_fd.as_raw_fd(), hold_c.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
        return Err(last_os(format!("removing {hold}")));
    }
    Ok(())
}

/// Project scratches the last boot could not set aside: `None` = every one could be, `Some(None)`
/// = the reset itself failed, so no project's is known clean. Set once per boot by the host, read
/// at every start: the host's state, never anything in a data dir.
static SCRATCH_UNRESET: std::sync::Mutex<Option<Option<HashSet<String>>>> =
    std::sync::Mutex::new(None);

/// Records this boot's reset outcome, in memory until the next boot (adversary R1 on dc68c9ea).
pub fn record_scratch_reset(outcome: Result<&ScratchReset, ()>) {
    let state = match outcome {
        Ok(r) if r.failed.is_empty() => None,
        Ok(r) => Some(Some(r.failed.iter().cloned().collect())),
        Err(()) => Some(None),
    };
    *SCRATCH_UNRESET.lock().unwrap_or_else(|p| p.into_inner()) = state;
}

/// Why the project whose scratch is `/<root>/<base>` may not start this boot, if it may not.
pub fn scratch_reset_refusal(base: u32) -> Option<String> {
    refusal_for(
        &SCRATCH_UNRESET.lock().unwrap_or_else(|p| p.into_inner()),
        base,
    )
}

fn refusal_for(unreset: &Option<Option<HashSet<String>>>, base: u32) -> Option<String> {
    match unreset {
        None => None,
        Some(None) => Some(
            "refusing to start: scratch_not_reset: this boot could not set the project scratches aside; restart the host once the scratch root is fixed".into(),
        ),
        Some(Some(failed)) => failed.contains(&base.to_string()).then(|| {
            format!("refusing to start: scratch_not_reset: this boot could not set scratch {base} aside; restart the host once it can be moved")
        }),
    }
}

/// Renames `name` in `parent` to `<name>.quarantine-<random>`, never replacing anything, then
/// makes the renamed entry `owner_uid`'s and 0700 through a no-follow fd. Nothing under it is
/// walked: it may hold planted links (plan Q2). A link at `name` is moved as the link itself and
/// left as it is. Returns the new name.
pub fn move_aside(
    parent: BorrowedFd,
    name: &CStr,
    owner: &mut dyn Chown,
    owner_uid: u32,
) -> Result<String> {
    let aside = format!(
        "{}.quarantine-{}",
        name.to_string_lossy(),
        Uuid::new_v4().simple()
    );
    let to = cstr(&aside)?;
    // SAFETY: valid fds and names; RENAME_NOREPLACE never replaces what is there.
    let rc = unsafe {
        libc::renameat2(
            parent.as_raw_fd(),
            name.as_ptr(),
            parent.as_raw_fd(),
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc != 0 {
        return Err(last_os(format_args!(
            "moving {} aside",
            name.to_string_lossy()
        )));
    }
    if let Ok(fd) = open_dir_at(parent, &to) {
        owner.chown(fd.as_fd(), None, owner_uid, owner_uid)?;
        fchmod(fd.as_fd(), 0o700)?;
    }
    Ok(aside)
}

/// Every quarantine [`reset_scratch_root`] has made of `<parent>/<name>`, this boot's and earlier
/// ones': root's own 0700 `<name>.quarantine-*` dirs, never a link or anyone else's look-alike.
/// Each boot clears them all, so a quarantine whose entries could not go yet does not leak disk
/// (sdk on 98102a3f).
pub fn leftover_quarantines(parent: &Path, name: &str, root_uid: u32) -> Result<Vec<String>> {
    let prefix = format!("{name}.quarantine-");
    let parent_fd = open_dir(parent)?;
    let mut out = Vec::new();
    for n in names(parent_fd.as_fd())? {
        if !n.to_bytes().starts_with(prefix.as_bytes()) {
            continue;
        }
        let own = lstat_at(parent_fd.as_fd(), &n)?.is_some_and(|st| {
            kind(&st) == libc::S_IFDIR && st.st_uid == root_uid && st.st_mode & 0o7777 == 0o700
        });
        if own {
            out.extend(n.into_string().ok());
        }
    }
    Ok(out)
}

/// Prefix of the dirs [`clear_quarantine`] hands to one owner for its delete.
const HANDOFF_PREFIX: &str = ".handoff-";

/// Empties a scratch root [`reset_scratch_root`] moved aside, as far as it safely can (plan M2:
/// root never walks it, since it was squatted by definition). Only its top-level entries are
/// looked at. Each one owned by a uid inside a host block (`owner_of` gives that uid's uid and
/// gid) is renamed into a fresh dir of that owner's and deleted by [`rm_at`] as the owner. Every
/// other entry (root's, or a uid no block holds) stays where it is. The quarantine itself goes
/// only once it is empty. Returns what stayed, by name and owner, for the log.
pub fn clear_quarantine(
    parent: &Path,
    aside: &str,
    owner_of: &dyn Fn(u32) -> Option<(u32, u32)>,
    owner: &mut dyn Chown,
) -> Result<Vec<(String, u32)>> {
    anyhow::ensure!(
        aside.contains(".quarantine-") && component_ok(aside),
        "{aside} is not a quarantine"
    );
    let parent_fd = open_dir(parent)?;
    let aside_c = cstr(aside)?;
    let q = match open_dir_at(parent_fd.as_fd(), &aside_c) {
        Ok(fd) => fd,
        // A link moved aside as itself: nothing under it is ours to delete.
        Err(e)
            if e.raw_os_error() == Some(libc::ENOTDIR) || e.raw_os_error() == Some(libc::ELOOP) =>
        {
            return Ok(Vec::new())
        }
        Err(e) => return Err(anyhow::Error::new(e).context(format!("opening {aside}"))),
    };
    let mut kept = Vec::new();
    for name in names(q.as_fd())? {
        let Some(st) = lstat_at(q.as_fd(), &name)? else {
            continue;
        };
        let shown = name.to_string_lossy().into_owned();
        let Some((uid, gid)) = owner_of(st.st_uid) else {
            kept.push((shown, st.st_uid));
            continue;
        };
        if let Err(e) = hand_off_and_remove(q.as_fd(), &name, uid, gid, owner) {
            tracing::error!(error = ?e, entry = %shown, uid, "could not delete a quarantined scratch entry as its owner; kept");
            kept.push((shown, st.st_uid));
        }
    }
    if kept.is_empty() {
        // SAFETY: valid fd and name; rmdir removes only an empty dir.
        unsafe { libc::unlinkat(parent_fd.as_raw_fd(), aside_c.as_ptr(), libc::AT_REMOVEDIR) };
    }
    Ok(kept)
}

/// Moves `name` into a new 0700 dir owned by `uid`, so a process running as `uid` can reach and
/// unlink it, has it deleted there as `uid`, then removes the emptied dir.
fn hand_off_and_remove(
    q: BorrowedFd,
    name: &CStr,
    uid: u32,
    gid: u32,
    owner: &mut dyn Chown,
) -> Result<()> {
    let hand = cstr(&format!("{HANDOFF_PREFIX}{}", Uuid::new_v4().simple()))?;
    // SAFETY: valid fd and name.
    if unsafe { libc::mkdirat(q.as_raw_fd(), hand.as_ptr(), 0o700) } != 0 {
        return Err(last_os("making a hand-off dir"));
    }
    let hand_fd = open_dir_at(q, &hand)?;
    owner.chown(hand_fd.as_fd(), None, uid, gid)?;
    fchmod(hand_fd.as_fd(), 0o700)?;
    // SAFETY: valid fds and names; the rename moves a link as itself, and never replaces.
    let rc = unsafe {
        libc::renameat2(
            q.as_raw_fd(),
            name.as_ptr(),
            hand_fd.as_raw_fd(),
            name.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc != 0 {
        return Err(last_os(format_args!(
            "handing {} off",
            name.to_string_lossy()
        )));
    }
    rm_at(hand_fd.as_fd(), name, Some((uid, gid)))?;
    // SAFETY: valid fd and name; rmdir removes only an empty dir.
    if unsafe { libc::unlinkat(q.as_raw_fd(), hand.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
        return Err(last_os("removing the hand-off dir"));
    }
    Ok(())
}

#[derive(Debug)]
struct Claim {
    parent: String,
    name: String,
    uid: u32,
    gid: u32,
    mode: u32,
    shared: bool,
}

fn claims(m: &Manifest, ids: Ids) -> HashMap<(String, String), Claim> {
    let mut out = HashMap::new();
    let mut add = |path: &str, uid, gid, mode, shared| {
        let (parent, name) = path.split_once('/').expect("validated");
        out.insert(
            (parent.to_string(), name.to_string()),
            Claim {
                parent: parent.into(),
                name: name.into(),
                uid,
                gid,
                mode,
                shared,
            },
        );
    };
    for n in &m.nodes {
        for p in &n.paths {
            add(p, n.uid, ids.agent_gid, 0o700, false);
        }
    }
    for s in &m.shared_workspaces {
        add(&s.path, s.uid, s.gid, 0o2770, true);
    }
    out
}

/// A pid with ANY of its uids (real, effective, saved, filesystem) in `base`'s block. The manifest
/// is read, and the tree changed, only while this finds nothing.
pub fn block_process(proc_root: &Path, base: u32, stride: u32) -> Result<Option<i32>> {
    let block = base..base.saturating_add(stride);
    let entries = std::fs::read_dir(proc_root).with_context(|| {
        format!(
            "cannot list {} to check the uid block is quiet",
            proc_root.display()
        )
    })?;
    for entry in entries {
        let entry = entry.with_context(|| format!("cannot list {}", proc_root.display()))?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        let status = match std::fs::read_to_string(entry.path().join("status")) {
            Ok(status) => status,
            Err(e) if gone(&e) => continue,
            Err(e) => bail!("cannot read the status of pid {pid}: {e}"),
        };
        let zombie = status
            .lines()
            .find_map(|l| l.strip_prefix("State:"))
            .is_some_and(|s| s.trim_start().starts_with('Z'));
        let in_block = status
            .lines()
            .find_map(|l| l.strip_prefix("Uid:"))
            .is_some_and(|ids| {
                ids.split_whitespace()
                    .filter_map(|v| v.parse::<u32>().ok())
                    .any(|u| block.contains(&u))
            });
        if in_block && !zombie {
            return Ok(Some(pid));
        }
    }
    Ok(None)
}

/// A process that exited between the listing and the read: not an unreadable /proc.
pub(crate) fn gone(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::PathBuf;

    const BASE: u32 = 40_000;

    fn node(key: &str, uid: u32, paths: &[&str]) -> NodeEntry {
        let node = Uuid::new_v4();
        NodeEntry {
            node,
            key: key.into(),
            scratch_key: node.simple().to_string()[..12].into(),
            uid,
            paths: paths.iter().map(|p| p.to_string()).collect(),
        }
    }

    fn manifest(nodes: Vec<NodeEntry>) -> Manifest {
        Manifest {
            version: 1,
            base: BASE,
            nodes,
            shared_workspaces: vec![],
        }
    }

    #[test]
    fn a_well_formed_manifest_passes() {
        let mut m = manifest(vec![
            node(
                "a",
                BASE + 2,
                &["creds/a", "run/a", "tmp/a", "repos/a", "ws/a-ws"],
            ),
            node("b", BASE + 60, &["creds/b"]),
        ]);
        assert_eq!(validate(&m, BASE), Ok(()));
        m.nodes.pop();
        assert_eq!(validate(&m, BASE), Ok(()));
    }

    #[test]
    fn every_broken_rule_refuses_the_manifest() {
        type Break = fn(&mut Manifest);
        let cases: &[(&str, Break)] = &[
            ("version", |m| m.version = 2),
            ("block", |m| m.base += 64),
            ("engine uid", |m| m.nodes[0].uid = BASE),
            ("agent group as uid", |m| m.nodes[0].uid = BASE + 1),
            ("system uid", |m| m.nodes[0].uid = BASE + 61),
            ("builder uid", |m| m.nodes[0].uid = BASE + 63),
            ("next block", |m| m.nodes[0].uid = BASE + 64),
            ("root", |m| m.nodes[0].uid = 0),
            ("shared uid", |m| m.nodes[1].uid = m.nodes[0].uid),
            ("shared node", |m| m.nodes[1].node = m.nodes[0].node),
            ("shared key", |m| m.nodes[1].key = "a".into()),
            ("bad key", |m| m.nodes[0].key = "..".into()),
            ("shared scratch key", |m| {
                m.nodes[1].scratch_key = m.nodes[0].scratch_key.clone()
            }),
            ("short scratch key", |m| {
                m.nodes[0].scratch_key = "abc".into()
            }),
            ("upper-case scratch key", |m| {
                m.nodes[0].scratch_key = "ABCDEF012345".into()
            }),
            ("scratch key with a path", |m| {
                m.nodes[0].scratch_key = "../abcdef012".into()
            }),
            ("scratch key from the key", |m| {
                m.nodes[0].scratch_key = "a".into()
            }),
            ("another node's dir", |m| {
                m.nodes[0].paths.push("creds/b".into())
            }),
            ("escape", |m| {
                m.nodes[0].paths.push("creds/../wheel.db".into())
            }),
            ("dot", |m| m.nodes[0].paths.push("creds/.".into())),
            ("top level", |m| m.nodes[0].paths.push("wheel.db".into())),
            ("unknown parent", |m| {
                m.nodes[0].paths.push("chest/a".into())
            }),
            ("absolute", |m| m.nodes[0].paths.push("/etc/a".into())),
            ("too deep", |m| m.nodes[0].paths.push("ws/a/b".into())),
            ("one path twice", |m| {
                m.nodes[1].paths.push("ws/a-ws".into())
            }),
            ("any share, before shares land", |m| {
                m.shared_workspaces.push(SharedWorkspace {
                    path: "ws/team".into(),
                    uid: BASE + 2,
                    gid: BASE + 3,
                })
            }),
        ];
        for (name, break_it) in cases {
            let mut m = manifest(vec![
                node("a", BASE + 2, &["creds/a", "ws/a-ws"]),
                node("b", BASE + 5, &["creds/b"]),
            ]);
            break_it(&mut m);
            assert!(validate(&m, BASE).is_err(), "{name} was accepted");
        }
    }

    #[test]
    fn unknown_fields_are_refused() {
        let text = r#"{"version":1,"base":1,"nodes":[],"extra":true}"#;
        assert!(serde_json::from_str::<Manifest>(text).is_err());
        let text = r#"{"version":1,"base":1,"nodes":[{"node":"00000000-0000-0000-0000-000000000000","key":"a","scratch_key":"000000000000","uid":3,"paths":[],"gid":1}]}"#;
        assert!(serde_json::from_str::<Manifest>(text).is_err());
    }

    /// Records every owner change by path instead of making it.
    #[derive(Default)]
    struct Recorder(Vec<(PathBuf, u32, u32)>);

    impl Chown for Recorder {
        fn chown(
            &mut self,
            dir: BorrowedFd,
            name: Option<&CStr>,
            uid: u32,
            gid: u32,
        ) -> Result<()> {
            let at = std::fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd()))?;
            let path = match name {
                Some(n) => at.join(n.to_str().unwrap()),
                None => at,
            };
            self.0.push((path, uid, gid));
            Ok(())
        }
    }

    fn me() -> u32 {
        // SAFETY: cannot fail.
        unsafe { libc::getuid() }
    }

    fn tempdir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("wheel-migrate-{}", Uuid::new_v4()));
        std::fs::create_dir(&d).unwrap();
        d.canonicalize().unwrap()
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn write_manifest(data: &Path, text: &str) {
        write(&data.join(ENGINE_TMP).join(MANIFEST), text);
    }

    fn ids() -> Ids {
        Ids::for_block(me())
    }

    fn good_manifest_text(base: u32) -> String {
        format!(
            r#"{{"version":1,"base":{base},"nodes":[
                {{"node":"{}","key":"a","scratch_key":"0123456789ab","uid":{},"paths":["creds/a","run/a","ws/a-ws"]}}]}}"#,
            Uuid::new_v4(),
            base + 2
        )
    }

    #[test]
    fn the_manifest_is_read_only_from_a_single_link_regular_file() {
        let data = tempdir();
        let mut rec = Recorder::default();
        write_manifest(&data, &good_manifest_text(me()));
        let m = Migration::new(&data, ids(), &mut rec).unwrap();
        assert_eq!(m.manifest().unwrap().nodes[0].key, "a");

        let path = data.join(ENGINE_TMP).join(MANIFEST);
        std::fs::hard_link(&path, data.join("extra-link")).unwrap();
        assert!(m.manifest().is_err(), "a hardlinked manifest was read");
        std::fs::remove_file(data.join("extra-link")).unwrap();

        std::fs::rename(&path, data.join("real.json")).unwrap();
        std::os::unix::fs::symlink(data.join("real.json"), &path).unwrap();
        assert!(m.manifest().is_err(), "a symlinked manifest was read");
        std::fs::remove_file(&path).unwrap();

        write_manifest(&data, &" ".repeat(MANIFEST_MAX as usize + 1));
        assert!(m.manifest().is_err(), "an oversized manifest was read");

        write_manifest(&data, &good_manifest_text(me() + 64));
        assert!(m.manifest().is_err(), "another block's manifest was read");
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn a_manifest_the_engine_does_not_own_is_refused() {
        let data = tempdir();
        write_manifest(&data, &good_manifest_text(me() + 1));
        let mut rec = Recorder::default();
        let m = Migration::new(&data, Ids::for_block(me() + 1), &mut rec).unwrap();
        let err = m.manifest().unwrap_err().to_string();
        assert!(err.contains("single-link regular file"), "{err}");
        std::fs::remove_dir_all(&data).unwrap();
    }

    /// A pre-split project dir with the plants the plan names.
    fn pre_split() -> PathBuf {
        let data = tempdir();
        write(&data.join(DB), "db");
        write(&data.join("wheel.db-wal"), "wal");
        write(&data.join("du-report.txt"), "x");
        write(&data.join(".cargo/registry/cache"), "x");
        write(&data.join("scripts/s1/main.py"), "print()");
        write(&data.join("chest/blob"), "x");
        write(&data.join("creds/a/.claude.json"), "{}");
        write(&data.join("creds/a/sub/deep"), "x");
        std::os::unix::fs::symlink(data.join(DB), data.join("creds/a/sub/to-db")).unwrap();
        std::os::unix::fs::symlink("/etc", data.join("creds/a/etc")).unwrap();
        write(&data.join("creds/deleted-node/token"), "old");
        std::fs::create_dir_all(data.join("run")).unwrap();
        std::os::unix::fs::symlink(data.join("chest"), data.join("run/a")).unwrap();
        write(&data.join("ws/a-ws/src/lib.rs"), "x");
        write_manifest(&data, &good_manifest_text(me()));
        data
    }

    type Migrated = (Result<()>, Vec<(PathBuf, u32, u32)>, Vec<String>);

    fn migrated(data: &Path) -> Migrated {
        let mut rec = Recorder::default();
        let mut mig = Migration::new(data, ids(), &mut rec).unwrap();
        let m = mig.manifest().unwrap();
        let out = mig.apply(&m);
        let notes = std::mem::take(&mut mig.notes);
        drop(mig);
        (out, rec.0, notes)
    }

    #[test]
    fn a_pre_split_dir_is_brought_to_the_layout_without_following_a_link() {
        let data = pre_split();
        let (out, chowns, notes) = migrated(&data);
        out.unwrap();
        let (node, agent, engine) = (me() + 2, me() + 1, me());
        let owner_of = |p: &Path| {
            chowns
                .iter()
                .filter(|(q, ..)| q == p)
                .map(|(_, u, g)| (*u, *g))
                .collect::<Vec<_>>()
        };
        assert_eq!(owner_of(&data.join("creds/a")), [(node, agent)]);
        assert_eq!(owner_of(&data.join("creds/a/sub/deep")), [(node, agent)]);
        assert_eq!(
            owner_of(&data.join("creds/a/sub/to-db")),
            [(node, agent)],
            "the link itself, never its target"
        );
        assert_eq!(owner_of(&data.join("creds/a/etc")), [(node, agent)]);
        assert_eq!(owner_of(&data.join(DB)), [(engine, engine)]);
        assert_eq!(owner_of(&data.join("creds")), [(engine, agent)]);
        assert_eq!(owner_of(&data.join("ws/a-ws/src/lib.rs")), [(node, agent)]);
        assert!(
            chowns.iter().all(|(p, ..)| !p.starts_with("/etc")),
            "nothing outside the data dir: {chowns:?}"
        );
        assert!(chowns
            .iter()
            .filter(|(p, ..)| p.starts_with(data.join("chest")))
            .all(|(_, u, _)| *u == engine));

        for gone in [
            "du-report.txt",
            ".cargo",
            "wheel.db-wal",
            "scripts",
            "creds/deleted-node",
            "run/a",
        ] {
            assert!(
                std::fs::symlink_metadata(data.join(gone)).is_err(),
                "{gone} is still in place"
            );
        }
        assert_eq!(notes.len(), 6, "{notes:?}");
        for why in [
            "engine-tmp: made fresh after the manifest is read",
            "a: a claimed path that is not a directory",
        ] {
            assert!(notes.iter().any(|n| n.ends_with(why)), "{why}: {notes:?}");
        }
        let mode = |p: &str| std::fs::symlink_metadata(data.join(p)).unwrap().mode() & 0o7777;
        assert_eq!(mode("creds"), 0o1730);
        assert_eq!(mode("creds/a"), 0o700);
        assert_eq!(mode(DB), 0o600);
        assert_eq!(mode(""), 0o711);
        assert_eq!(mode(MARKER), 0o600);
        assert!(is_marked(&data).unwrap());
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn a_hard_linked_symlink_in_a_claimed_dir_is_quarantined_not_chowned() {
        let data = pre_split();
        std::fs::hard_link(data.join("creds/a/etc"), data.join("creds/a/sub/etc-again")).unwrap();
        let (out, chowns, notes) = migrated(&data);
        out.unwrap();
        for name in ["creds/a/etc", "creds/a/sub/etc-again"] {
            assert!(
                chowns.iter().all(|(p, ..)| !p.ends_with(name)),
                "{name} was chowned: {chowns:?}"
            );
        }
        assert!(
            notes
                .iter()
                .filter(|n| n.contains("more than one link"))
                .count()
                >= 1,
            "{notes:?}"
        );
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn a_database_still_hardlinked_after_the_engine_step_refuses_the_start() {
        let data = pre_split();
        std::fs::hard_link(data.join(DB), data.join("creds/a/sub/db-link")).unwrap();
        let (out, chowns, notes) = migrated(&data);
        let err = out.unwrap_err().to_string();
        assert!(err.contains("wheel.db has 2 links"), "{err}");
        // Every refusal comes before any change (adversary L1): the link is not even moved.
        assert!(notes.is_empty(), "{notes:?}");
        assert!(chowns.is_empty(), "{chowns:?}");
        assert!(data.join("creds/a/sub/db-link").exists());
        assert!(!is_marked(&data).unwrap(), "a refused migration runs again");
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn a_manifest_with_a_retired_list_or_a_share_is_refused_and_nothing_changes() {
        let node = me() + 2;
        for (extra, why) in [
            (r#""retired":[]"#.to_string(), "unknown field `retired`"),
            (
                format!(
                    r#""shared_workspaces":[{{"path":"ws/team","uid":{node},"gid":{}}}]"#,
                    me() + 9
                ),
                "shares land",
            ),
        ] {
            let data = pre_split();
            write(&data.join("ws/team/src/notes"), "x");
            write_manifest(
                &data,
                &format!(
                    r#"{{"version":1,"base":{},"nodes":[
                        {{"node":"{}","key":"a","scratch_key":"0123456789ab","uid":{node},"paths":["creds/a"]}}],
                        {extra}}}"#,
                    me(),
                    Uuid::new_v4()
                ),
            );
            let mut rec = Recorder::default();
            let mig = Migration::new(&data, ids(), &mut rec).unwrap();
            let err = format!("{:#}", mig.manifest().unwrap_err());
            assert!(err.contains(why), "{extra}: {err}");
            drop(mig);
            assert!(rec.0.is_empty(), "{extra}: {:?}", rec.0);
            assert!(data.join("ws/team/src/notes").exists());
            assert!(!is_marked(&data).unwrap());
            std::fs::remove_dir_all(&data).unwrap();
        }
    }

    #[test]
    fn a_dir_that_never_had_a_database_is_migrated_with_no_owners() {
        let data = tempdir();
        write(&data.join("creds/someone/token"), "x");
        write(&data.join("tmp/old"), "x");
        let mut rec = Recorder::default();
        let mut mig = Migration::new(&data, ids(), &mut rec).unwrap();
        mig.apply(&Manifest::empty(me())).unwrap();
        assert_eq!(mig.notes.len(), 2, "{:?}", mig.notes);
        drop(mig);
        assert!(is_marked(&data).unwrap());
        assert!(!data.join("creds/someone").exists());
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn old_caches_are_deleted_and_the_object_store_and_builder_token_set_aside() {
        let data = pre_split();
        write(&data.join(".rustup/toolchains/x"), "x");
        write(&data.join(".local-share/thing"), "x");
        write(&data.join("repos/wheel.git/objects/ab"), "x");
        write(&data.join("creds/builder/wheel-token"), "someone's token");
        write(&data.join("run/builder/turn/system.md"), "x");
        let (out, _, notes) = migrated(&data);
        out.unwrap();
        for gone in [
            ".cargo",
            ".rustup",
            "repos/wheel.git",
            "run/builder",
            "creds/builder",
            "builder/wheel-token",
            "builder/token",
        ] {
            assert!(
                std::fs::symlink_metadata(data.join(gone)).is_err(),
                "{gone} is still in place"
            );
        }
        let quarantined = |what: &str| {
            notes
                .iter()
                .any(|n| n.starts_with("quarantined") && n.contains(what))
        };
        assert!(quarantined(".local-share"), "{notes:?}");
        assert!(
            quarantined("wheel.git"),
            "the old object store is kept, never deleted: {notes:?}"
        );
        assert!(quarantined("re-store the Builder credential"), "{notes:?}");
        assert!(
            !quarantined(".rustup"),
            "a cache is deleted, not kept: {notes:?}"
        );
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn only_a_quarantine_the_migration_can_attribute_is_left_where_it_is() {
        let data = pre_split();
        write(&data.join(".quarantine-planted/hooks/post-checkout"), "x");
        let before = quarantines_snapshot(&data).unwrap();
        // Made "during the engine's run": after the snapshot, engine-owned, 0700.
        write(&data.join(".quarantine-7/repos/wheel.git/HEAD"), "x");
        std::fs::set_permissions(
            data.join(".quarantine-7"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        write(&data.join(".quarantine-open/x"), "x");
        let mut rec = Recorder::default();
        let mut mig = Migration::new(&data, ids(), &mut rec)
            .unwrap()
            .with_quarantines_before(before);
        let first = mig.quarantine_name.clone();
        write(&data.join(&first).join("earlier"), "x");
        let m = mig.manifest().unwrap();
        mig.apply(&m).unwrap();
        let used = mig.quarantine_name.clone();
        drop(mig);

        assert_ne!(used, first, "a taken name is never adopted");
        assert!(
            used.starts_with(".quarantine-host-") && used.len() > 40,
            "{used}"
        );
        assert!(data.join(".quarantine-7/repos/wheel.git/HEAD").exists());
        let moved: Vec<String> = std::fs::read_dir(data.join(&used))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        for name in [".quarantine-planted", ".quarantine-open", first.as_str()] {
            assert!(!data.join(name).exists(), "{name} left in place");
            assert!(moved.iter().any(|m| m.ends_with(name)), "{name}: {moved:?}");
        }
        assert!(
            !rec.0
                .iter()
                .any(|(p, ..)| p.starts_with(data.join(".quarantine-7"))),
            "an attributed quarantine is never chowned: {:?}",
            rec.0
        );
        std::fs::remove_dir_all(&data).unwrap();
    }

    /// E1: a repos/<key> that was there before the engine's run is a plant, even when the
    /// manifest claims it; one the run made is the node's.
    #[test]
    fn a_claimed_store_that_predates_the_run_is_quarantined_not_handed_over() {
        let text = |base: u32| {
            format!(
                r#"{{"version":1,"base":{base},"nodes":[
                {{"node":"{}","key":"a","scratch_key":"0123456789ab","uid":{},"paths":["creds/a","repos/a"]}}]}}"#,
                Uuid::new_v4(),
                base + 2
            )
        };
        for planted in [true, false] {
            let data = pre_split();
            write_manifest(&data, &text(me()));
            if planted {
                write(&data.join("repos/a/hooks/post-checkout"), "evil");
            }
            let before = repos_snapshot(&data).unwrap();
            if !planted {
                write(&data.join("repos/a/HEAD"), "ref: refs/heads/main");
            }
            let mut rec = Recorder::default();
            let mut mig = Migration::new(&data, ids(), &mut rec)
                .unwrap()
                .with_repos_before(before);
            let m = mig.manifest().unwrap();
            mig.apply(&m).unwrap();
            let notes = std::mem::take(&mut mig.notes);
            drop(mig);
            let handed = rec.0.iter().any(|(p, ..)| p == &data.join("repos/a"));
            if planted {
                assert!(!data.join("repos/a").exists(), "moved aside: {notes:?}");
                assert!(!handed, "never chowned to the node: {:?}", rec.0);
                assert!(
                    notes
                        .iter()
                        .any(|n| n.contains("before this migration run")),
                    "{notes:?}"
                );
            } else {
                assert!(data.join("repos/a/HEAD").exists());
                assert!(handed, "the run's own store is the node's: {:?}", rec.0);
            }
            std::fs::remove_dir_all(&data).unwrap();
        }
    }

    /// E1 across a host crash between the engine's step and root's: the retry reads the snapshot
    /// stored before the first run (as host.db keeps it, through JSON), so run 1's store is still
    /// the node's and the plant is still quarantined. A snapshot taken again would count run 1's
    /// store as a plant.
    #[test]
    fn after_a_crash_the_stored_snapshot_hands_over_run_ones_store_and_quarantines_the_plant() {
        use crate::host::prepare::snapshot::Snapshot;
        let text = format!(
            r#"{{"version":1,"base":{b},"nodes":[
            {{"node":"{}","key":"a","scratch_key":"0123456789ab","uid":{},"paths":["creds/a","repos/a"]}},
            {{"node":"{}","key":"p","scratch_key":"0123456789ac","uid":{},"paths":["creds/p","repos/p"]}}]}}"#,
            Uuid::new_v4(),
            me() + 2,
            Uuid::new_v4(),
            me() + 3,
            b = me()
        );
        for reuse in [true, false] {
            let data = pre_split();
            write(&data.join("repos/p/hooks/post-checkout"), "evil");
            let stored = serde_json::to_string(&Snapshot::take(&data).unwrap()).unwrap();
            // Run 1 of the engine: its store and its manifest. Then the host dies.
            write(&data.join("repos/a/HEAD"), "ref: refs/heads/main");
            write_manifest(&data, &text);
            let snapshot = if reuse {
                serde_json::from_str::<Snapshot>(&stored).unwrap()
            } else {
                Snapshot::take(&data).unwrap()
            };
            let (repos, quarantines) = snapshot.sets();
            let mut rec = Recorder::default();
            let mut mig = Migration::new(&data, ids(), &mut rec)
                .unwrap()
                .with_repos_before(repos)
                .with_quarantines_before(quarantines);
            let m = mig.manifest().unwrap();
            mig.apply(&m).unwrap();
            drop(mig);
            let handed = |key: &str| {
                rec.0
                    .iter()
                    .any(|(p, ..)| p == &data.join("repos").join(key))
            };
            assert!(
                !handed("p") && !data.join("repos/p").exists(),
                "the plant, either way"
            );
            assert_eq!(
                handed("a"),
                reuse,
                "run 1's store is the node's only with the stored snapshot"
            );
            assert_eq!(data.join("repos/a/HEAD").exists(), reuse);
            std::fs::remove_dir_all(&data).unwrap();
        }
    }

    /// A host stop between the engine's step and root's, and the stored snapshot is gone (the
    /// engine deleted docker's in-dir record; a process host has no row): prepare's retake
    /// ([`crate::host::prepare::Block::snapshot`] given nothing stored) counts the store run 1 made
    /// as already there. That fails closed: the store is quarantined whole, never handed over, and
    /// so is the plant; the agent re-clones (runbook).
    #[test]
    fn after_a_crash_a_lost_snapshot_is_retaken_and_quarantines_run_ones_store_and_adopts_nothing()
    {
        use crate::host::prepare::{snapshot, Block};
        let text = format!(
            r#"{{"version":1,"base":{b},"nodes":[
            {{"node":"{}","key":"a","scratch_key":"0123456789ab","uid":{},"paths":["creds/a","repos/a"]}},
            {{"node":"{}","key":"p","scratch_key":"0123456789ac","uid":{},"paths":["creds/p","repos/p"]}}]}}"#,
            Uuid::new_v4(),
            me() + 2,
            Uuid::new_v4(),
            me() + 3,
            b = me()
        );
        let data = pre_split();
        write(&data.join("repos/p/hooks/post-checkout"), "evil");
        // Root stores the snapshot, run 1 of the engine makes its store and its manifest, the host
        // stops, and the stored record is deleted before the retry.
        snapshot::write(&data, &snapshot::Snapshot::take(&data).unwrap()).unwrap();
        write(&data.join("repos/a/HEAD"), "ref: refs/heads/main");
        write_manifest(&data, &text);
        std::fs::remove_file(data.join(snapshot::RECORD)).unwrap();
        let block = Block {
            data: &data,
            scratch: &data,
            proc_root: &data,
            base: me(),
            stride: 64,
            label: "t",
        };
        let kept = std::cell::RefCell::new(Vec::new());
        let keep = |s: Option<snapshot::Snapshot>| {
            kept.borrow_mut().push(s);
            async { Ok(()) }
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let retaken = rt
            .block_on(block.snapshot(snapshot::read(&data), &keep))
            .unwrap();
        assert_eq!(
            kept.borrow().len(),
            1,
            "nothing stored was found, so it was retaken and stored"
        );
        let (repos, quarantines) = retaken.sets();
        let mut rec = Recorder::default();
        let mut mig = Migration::new(&data, ids(), &mut rec)
            .unwrap()
            .with_repos_before(repos)
            .with_quarantines_before(quarantines);
        let m = mig.manifest().unwrap();
        mig.apply(&m).unwrap();
        drop(mig);
        let handed = |key: &str| {
            rec.0
                .iter()
                .any(|(p, ..)| p.starts_with(data.join("repos").join(key)))
        };
        for key in ["a", "p"] {
            assert!(
                !handed(key),
                "repos/{key} never chowned to a node: {:?}",
                rec.0
            );
            assert!(
                !data.join("repos").join(key).exists(),
                "repos/{key} moved aside"
            );
        }
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn a_node_cannot_claim_the_old_builder_name() {
        let m = manifest(vec![node("builder", BASE + 2, &["creds/builder"])]);
        assert!(validate(&m, BASE).is_err());
    }

    #[test]
    fn the_space_needed_counts_the_object_store_each_node_and_a_margin() {
        let data = tempdir();
        assert_eq!(space_needed(&data).unwrap(), 256 * MB);
        write(&data.join("repos/x.git/pack"), &"x".repeat(1000));
        write(&data.join("creds/a/t"), "x");
        write(&data.join("creds/b/t"), "x");
        std::os::unix::fs::symlink("/usr", data.join("repos/x.git/out")).unwrap();
        let link = std::fs::symlink_metadata(data.join("repos/x.git/out"))
            .unwrap()
            .len();
        assert_eq!(
            space_needed(&data).unwrap(),
            1000 + link + 16 * MB + 256 * MB
        );
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn a_scratch_root_not_made_by_the_host_is_moved_aside_and_made_fresh() {
        let parent = tempdir();
        let root = parent.join("wheel-scratch");
        write(&root.join("20000/planted"), "x");
        let mut rec = Recorder::default();
        let moved = reset_scratch_root(&root, &mut rec, me()).unwrap().unwrap();
        assert!(moved.join("20000/planted").exists());
        assert!(!root.join("20000").exists());
        let mode = std::fs::symlink_metadata(&root).unwrap().mode() & 0o7777;
        assert_eq!(mode, 0o711);
        assert!(rec.0.contains(&(root.clone(), me(), me())));
        assert_eq!(
            reset_scratch_root(&root, &mut rec, me()).unwrap(),
            None,
            "a root the host made is kept"
        );
        assert!(
            moved.join("20000/planted").exists(),
            "a quarantine is kept, not walked"
        );
        std::fs::remove_dir_all(&moved).unwrap();

        std::fs::remove_dir(&root).unwrap();
        std::os::unix::fs::symlink(&parent, &root).unwrap();
        let moved = reset_scratch_root(&root, &mut rec, me()).unwrap().unwrap();
        assert!(std::fs::symlink_metadata(&moved)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(std::fs::symlink_metadata(&root).unwrap().is_dir());
        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn a_quarantined_scratch_root_loses_what_a_block_owns_and_keeps_the_rest() {
        let parent = tempdir();
        let root = parent.join("wheel-scratch");
        write(&root.join("20000/a/b"), "x");
        std::os::unix::fs::symlink("/etc", root.join("link")).unwrap();
        let mut rec = Recorder::default();
        let moved = reset_scratch_root(&root, &mut rec, me()).unwrap().unwrap();
        let aside = moved.file_name().unwrap().to_str().unwrap().to_string();

        let none = |_: u32| -> Option<(u32, u32)> { None };
        let kept = clear_quarantine(&parent, &aside, &none, &mut rec).unwrap();
        let mut names: Vec<_> = kept.iter().map(|(n, u)| (n.as_str(), *u)).collect();
        names.sort();
        assert_eq!(
            names,
            [("20000", me()), ("link", me())],
            "out of every block: kept, named"
        );
        assert!(moved.join("20000/a/b").exists());

        let ours = |u: u32| (u == me()).then_some((me(), me()));
        let kept = clear_quarantine(&parent, &aside, &ours, &mut rec).unwrap();
        assert!(kept.is_empty());
        assert!(!moved.exists(), "an emptied quarantine goes too");
        assert!(
            std::path::Path::new("/etc").exists(),
            "a link is removed as itself"
        );
        assert!(clear_quarantine(&parent, "not-one", &ours, &mut rec).is_err());
        std::fs::remove_dir_all(&parent).unwrap();
    }

    /// sdk on 98102a3f: quarantines left by earlier boots are found and cleared like this one's;
    /// a link or a dir not root's 0700 under that name is not one.
    #[test]
    fn quarantines_from_earlier_boots_are_found_and_cleared_too() {
        let parent = tempdir();
        let root = parent.join("wheel-scratch");
        let mut rec = Recorder::default();
        let mut made = Vec::new();
        for _ in 0..2 {
            write(&root.join("20000/a"), "x");
            made.push(reset_scratch_root(&root, &mut rec, me()).unwrap().unwrap());
            std::fs::remove_dir_all(&root).ok();
        }
        let outside = tempdir();
        std::os::unix::fs::symlink(&outside, parent.join("wheel-scratch.quarantine-link")).unwrap();
        std::fs::create_dir(parent.join("wheel-scratch.quarantine-open")).unwrap();
        std::fs::set_permissions(
            parent.join("wheel-scratch.quarantine-open"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();

        let mut found = leftover_quarantines(&parent, "wheel-scratch", me()).unwrap();
        found.sort();
        let mut want: Vec<String> = made
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        want.sort();
        assert_eq!(found, want, "both boots' quarantines, nothing else");

        let ours = |u: u32| (u == me()).then_some((me(), me()));
        for aside in &found {
            assert!(clear_quarantine(&parent, aside, &ours, &mut rec)
                .unwrap()
                .is_empty());
        }
        for m in &made {
            assert!(!m.exists(), "{} cleared", m.display());
        }
        assert!(parent.join("wheel-scratch.quarantine-link").exists());
        assert!(parent.join("wheel-scratch.quarantine-open").exists());
        for d in [parent, outside] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn an_empty_block_has_no_process_and_a_live_one_is_found() {
        let root = tempdir();
        let proc_entry = |pid: &str, uids: &str, state: &str| {
            write(
                &root.join(pid).join("status"),
                &format!("Name:\tx\nState:\t{state}\nUid:\t{uids}\n"),
            )
        };
        proc_entry("10", "1000\t1000\t1000\t1000", "S (sleeping)");
        proc_entry(
            "11",
            &format!("{BASE}\t{BASE}\t{BASE}\t{BASE}"),
            "Z (zombie)",
        );
        assert_eq!(block_process(&root, BASE, 64).unwrap(), None);
        let saved = BASE + 7;
        proc_entry("12", &format!("1000\t1000\t{saved}\t1000"), "S (sleeping)");
        assert_eq!(
            block_process(&root, BASE, 64).unwrap(),
            Some(12),
            "a saved uid counts"
        );
        assert_eq!(block_process(&root, BASE + 64, 64).unwrap(), None);
        std::fs::remove_dir_all(&root).unwrap();
        assert!(
            block_process(&root, BASE, 64).is_err(),
            "an unreadable /proc refuses rather than reading as quiet"
        );
    }

    #[test]
    fn every_start_refuses_a_linked_or_foreign_database_and_tightens_its_mode() {
        let data = tempdir();
        assert!(check_engine_files(&data, me()).is_ok(), "nothing there yet");
        write(&data.join(DB), "db");
        std::fs::set_permissions(data.join(DB), std::fs::Permissions::from_mode(0o644)).unwrap();
        check_engine_files(&data, me()).unwrap();
        assert_eq!(
            std::fs::metadata(data.join(DB)).unwrap().mode() & 0o7777,
            0o600
        );
        assert!(
            check_engine_files(&data, me() + 1).is_err(),
            "another owner"
        );

        std::fs::hard_link(data.join(DB), data.join("elsewhere")).unwrap();
        assert!(check_engine_files(&data, me()).is_err(), "a second name");
        std::fs::remove_file(data.join("elsewhere")).unwrap();

        std::os::unix::fs::symlink(data.join(DB), data.join("wheel.db-wal")).unwrap();
        assert!(check_engine_files(&data, me()).is_err(), "a link");
        std::fs::remove_file(data.join("wheel.db-wal")).unwrap();
        std::fs::create_dir(data.join(DB_JOURNAL)).unwrap();
        assert!(check_engine_files(&data, me()).is_err(), "a dir");
        std::fs::remove_dir_all(data).unwrap();
    }

    /// A reset that could not run at all refuses every start; checked on the rule alone, since the
    /// record is shared with every other test's starts.
    #[test]
    fn a_reset_that_could_not_run_refuses_every_start() {
        assert!(
            refusal_for(&Some(None), 20_000).is_some_and(|why| why.contains("scratch_not_reset"))
        );
        let some: HashSet<String> = ["20064".to_string()].into();
        assert_eq!(refusal_for(&Some(Some(some)), 20_000), None);
        assert_eq!(refusal_for(&None, 20_000), None);
    }

    /// Adversary's R1 path end to end: one rename fails, the other scratches still move, the hold
    /// is removed, and only the project whose scratch stayed is refused this boot. Bases far
    /// above any test's uid range, since the record is shared with every other test's starts.
    #[test]
    fn a_scratch_that_cannot_be_moved_refuses_only_its_project_and_the_rest_still_go() {
        let root = tempdir();
        write(&root.join("4000000000/x"), "x");
        write(&root.join("4000000064/x"), "x");
        let mut rename = |from: BorrowedFd, name: &CStr, to: BorrowedFd| {
            if name.to_bytes() == b"4000000064" {
                return Err(std::io::Error::from_raw_os_error(libc::EBUSY));
            }
            move_noreplace(from, name, to)
        };
        let reset = reset_with(&root, &mut Recorder::default(), me(), &mut rename).unwrap();
        assert_eq!(reset.failed, ["4000000064"]);
        assert!(
            std::fs::symlink_metadata(root.join("4000000000")).is_err(),
            "moved"
        );
        assert!(root.join("4000000064/x").exists(), "left where it was");
        let hold = reset.hold.clone().unwrap();
        assert!(root.join(&hold).join("4000000000/x").exists());

        record_scratch_reset(Ok(&reset));
        let why = scratch_reset_refusal(4_000_000_064).unwrap();
        assert!(why.contains("scratch_not_reset"), "{why}");
        assert_eq!(scratch_reset_refusal(4_000_000_000), None);
        record_scratch_reset(Ok(&ScratchReset::default()));
        assert_eq!(
            scratch_reset_refusal(4_000_000_064),
            None,
            "a later boot that moves it"
        );

        clear_reset(&root, &hold).unwrap();
        assert!(!root.join(&hold).exists(), "the hold is removed");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn every_project_scratch_is_set_aside_at_boot_whatever_it_looks_like() {
        let root = tempdir();
        assert_eq!(
            reset_project_scratches(&root, &mut Recorder::default(), me()).unwrap(),
            ScratchReset::default()
        );
        let outside = tempdir();
        write(&outside.join("keep"), "x");
        write(&root.join("20000/0123456789ab/target/x"), "x");
        std::fs::create_dir(root.join("20064")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("20128")).unwrap();
        // A crashed boot's holding dir is listed for removal; a look-alike that is not root's 0700
        // dir, or is a link, is not (and, like every dot name, is not a scratch).
        let stale = ".reset-0123456789abcdef0123456789abcdef";
        std::fs::create_dir(root.join(stale)).unwrap();
        std::fs::set_permissions(root.join(stale), std::fs::Permissions::from_mode(0o700)).unwrap();
        write(&root.join(".reset-open/x"), "x");
        std::os::unix::fs::symlink(&outside, root.join(".reset-link")).unwrap();

        let reset = reset_project_scratches(&root, &mut Recorder::default(), me()).unwrap();
        assert!(reset.failed.is_empty(), "{reset:?}");
        let hold = reset.hold.unwrap();
        for s in ["20000", "20064", "20128"] {
            assert!(std::fs::symlink_metadata(root.join(s)).is_err(), "{s} kept");
            assert!(
                std::fs::symlink_metadata(root.join(&hold).join(s)).is_ok(),
                "{s} lost"
            );
        }
        for s in [".reset-open", ".reset-link"] {
            assert!(std::fs::symlink_metadata(root.join(s)).is_ok(), "{s} moved");
        }
        assert!(
            root.join(stale).exists(),
            "the stale holding dir is left for removal"
        );
        assert_eq!(
            std::fs::metadata(root.join(&hold)).unwrap().mode() & 0o7777,
            0o700
        );
        let mut left = leftover_resets(&root, me()).unwrap();
        left.sort();
        let mut want = vec![hold.clone(), stale.to_string()];
        want.sort();
        assert_eq!(left, want);
        clear_reset(&root, stale).unwrap();
        clear_reset(&root, &hold).unwrap();
        assert!(!root.join(&hold).exists());
        assert!(clear_reset(&root, "../etc").is_err(), "only a reset dir");
        assert!(
            outside.join("keep").exists(),
            "a link is removed, never followed"
        );
        for d in [root, outside] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn a_tree_deeper_than_the_cap_is_refused_by_name_never_a_crash() {
        let root = tempdir();
        let mut deep = root.join("t");
        for _ in 0..REMOVE_MAX_DEPTH + 2 {
            deep.push("d");
        }
        std::fs::create_dir_all(&deep).unwrap();
        let fd = open_dir(&root.join("t")).unwrap();
        let mut visited = 0;
        let e = walk(fd, "t", |_, _, st, _| {
            visited += 1;
            Ok(kind(st) == libc::S_IFDIR)
        })
        .unwrap_err()
        .to_string();
        assert!(e.contains("deeper than"), "{e}");
        assert!(visited < REMOVE_MAX_DEPTH + 2);
        let data = open_dir(&root).unwrap();
        assert!(tree_bytes(data.as_fd(), &cstr("t").unwrap()).is_err());
        rm_at(data.as_fd(), &cstr("t").unwrap(), None).unwrap();
        assert!(!root.join("t").exists(), "rm has no such cap");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A dir swapped in under a name the walk already lstat'ed is never entered as if it were the
    /// one it saw (adversary 2/4 on ef07aaa7).
    #[test]
    fn a_dir_replaced_between_its_lstat_and_its_open_stops_the_walk() {
        let root = tempdir();
        write(&root.join("a/keep"), "x");
        write(&root.join("other/secret"), "x");
        let fd = open_dir(&root).unwrap();
        let mut entered = Vec::new();
        let e = walk(fd, "root", |_, entry, _, depth| {
            entered.push((depth, entry.to_string_lossy().into_owned()));
            if depth == 0 && entry.to_bytes() == b"a" {
                std::fs::rename(root.join("a"), root.join("a-old")).unwrap();
                std::fs::rename(root.join("other"), root.join("a")).unwrap();
                return Ok(true);
            }
            Ok(false)
        })
        .unwrap_err()
        .to_string();
        assert!(e.contains("replaced during the walk"), "{e}");
        assert!(!entered.iter().any(|(_, n)| n == "secret"), "{entered:?}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Only what `counts` accepts counts toward the entry cap, so the visit still sees the rest.
    #[test]
    fn a_counting_walk_visits_what_it_does_not_count() {
        let root = tempdir();
        write(&root.join("a/b"), "x");
        let mut seen = 0;
        walk_counting(
            open_dir(&root).unwrap(),
            "root",
            |_| false,
            u64::MAX,
            |_, _, st, _| {
                seen += 1;
                Ok(kind(st) == libc::S_IFDIR)
            },
        )
        .unwrap();
        assert_eq!(seen, 2);
        seen = 0;
        let stopped = walk_counting(
            open_dir(&root).unwrap(),
            "root",
            |_| false,
            1,
            |_, _, st, _| {
                seen += 1;
                Ok(kind(st) == libc::S_IFDIR)
            },
        )
        .unwrap();
        assert_eq!((stopped, seen), (Walked::StoppedAtUncounted, 1));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_quarantine_name_keeps_the_raw_bytes_and_never_passes_name_max() {
        let long = CString::new(vec![0xffu8; 255]).unwrap();
        let to = quarantine_entry_name(12, &long);
        assert_eq!(to.to_bytes().len(), 255);
        assert!(to.to_bytes().starts_with(b"12."));
        assert!(to.to_bytes()[3..].iter().all(|b| *b == 0xff));
        let short = quarantine_entry_name(1, &cstr("x").unwrap());
        assert_eq!(short.to_bytes(), b"1.x");
    }

    /// Absent reads as unmarked, a planted link at the marker's name is not a marker, and any
    /// other failure is an error rather than a reason to migrate a split dir again (adversary L9).
    #[test]
    fn only_a_missing_marker_reads_as_unmarked_and_other_failures_are_errors() {
        let root = tempdir();
        assert!(!is_marked(&root.join("absent")).unwrap());
        assert!(!is_marked(&root).unwrap());
        std::os::unix::fs::symlink("/etc/hostname", root.join(MARKER)).unwrap();
        assert!(!is_marked(&root).unwrap());
        write(&root.join("file"), "x");
        assert!(is_marked(&root.join("file")).is_err(), "not a dir");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A child past its limit is killed with its whole group, and the call returns promptly.
    #[test]
    fn a_command_past_its_limit_is_killed_with_its_group() {
        let started = std::time::Instant::now();
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "sleep 30 & sleep 30"]);
        let out = output_within(cmd, std::time::Duration::from_millis(200)).unwrap();
        assert!(out.is_none());
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "echo done"]);
        let out = output_within(cmd, std::time::Duration::from_secs(10))
            .unwrap()
            .unwrap();
        assert_eq!(out.stdout, b"done\n");
    }

    /// A chain `depth` deep, made one level at a time through fds: no path is ever that long.
    /// Some sandboxes refuse a mkdirat whose full path would pass about 8 KiB (ENAMETOOLONG, near
    /// 4,000 levels here); the chain then stops there, still far past the walker's cap.
    pub(crate) fn deep_chain(parent: &Path, name: &str, depth: usize) {
        let mut dir = open_dir(parent).unwrap();
        let mut next = cstr(name).unwrap();
        for level in 0..depth {
            // SAFETY: valid fd and name.
            if unsafe { libc::mkdirat(dir.as_raw_fd(), next.as_ptr(), 0o700) } != 0 {
                let e = std::io::Error::last_os_error();
                assert!(
                    e.raw_os_error() == Some(libc::ENAMETOOLONG) && level > 8 * REMOVE_MAX_DEPTH,
                    "mkdirat at level {level}: {e}"
                );
                eprintln!("deep_chain: this filesystem stops at {level} levels");
                return;
            }
            dir = open_dir_at(dir.as_fd(), &next).unwrap();
            next = cstr("d").unwrap();
        }
    }

    /// Adversary's M2 gate, for what root deletes itself: a 100,000-deep chain in the old
    /// `scripts/` and in a boot reset's holding dir goes, and the host process never walks it.
    #[test]
    fn a_hundred_thousand_deep_tree_is_deleted_by_rm_never_walked_by_the_host() {
        let root = tempdir();
        deep_chain(&root, "scripts", 100_000);
        let fd = open_dir(&root).unwrap();
        let e = walk(
            open_dir_at(fd.as_fd(), &cstr("scripts").unwrap()).unwrap(),
            "scripts",
            |_, _, st, _| Ok(kind(st) == libc::S_IFDIR),
        )
        .unwrap_err();
        assert!(e.to_string().contains("deeper than"), "a walk refuses: {e}");
        rm_at(fd.as_fd(), &cstr("scripts").unwrap(), None).unwrap();
        assert!(!root.join("scripts").exists());

        deep_chain(&root, ".reset-deep", 100_000);
        clear_reset(&root, ".reset-deep").unwrap();
        assert!(!root.join(".reset-deep").exists());
        assert!(clear_reset(&root, "../etc").is_err(), "only a reset dir");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Adversary RM-L1: a planted `run` link never aims the engine-uid rm elsewhere.
    #[test]
    fn a_multi_part_delete_never_follows_a_planted_parent() {
        let data = tempdir();
        let outside = tempdir();
        write(&outside.join(OLD_BUILDER).join("token"), "x");
        std::os::unix::fs::symlink(&outside, data.join("run")).unwrap();
        let mut rec = Recorder::default();
        let m = Migration::new(&data, ids(), &mut rec).unwrap();
        m.remove_as_engine(&format!("run/{OLD_BUILDER}")).unwrap();
        assert!(outside.join(OLD_BUILDER).join("token").exists());
        assert!(m.remove_as_engine("../x").is_err());

        std::fs::remove_file(data.join("run")).unwrap();
        write(&data.join("run").join(OLD_BUILDER).join("token"), "x");
        m.remove_as_engine(&format!("run/{OLD_BUILDER}")).unwrap();
        assert!(!data.join("run").join(OLD_BUILDER).exists());
        assert!(data.join("run").exists(), "only the leaf goes");
        for d in [data, outside] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn rm_reports_tenant_names_escaped() {
        let dir = tempdir();
        let fd = open_dir(&dir).unwrap();
        // rm cannot delete what is under a dir it may not write; the name it prints is the tenant's.
        write(&dir.join("t/a\x1b[2J\nb"), "x");
        std::fs::set_permissions(dir.join("t"), std::fs::Permissions::from_mode(0o500)).unwrap();
        // SAFETY: no arguments, cannot fail.
        if unsafe { libc::geteuid() } != 0 {
            let e = rm_at(fd.as_fd(), &cstr("t").unwrap(), None)
                .unwrap_err()
                .to_string();
            assert!(!e.chars().any(char::is_control), "{e:?}");
        }
        std::fs::set_permissions(dir.join("t"), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A /proc with one live process under `uid`.
    fn proc_with(uid: u32) -> std::path::PathBuf {
        let proc_root = tempdir();
        write(
            &proc_root.join("4242/status"),
            &format!("Name:\tx\nState:\tS (sleeping)\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
        );
        proc_root
    }

    /// A boot reset's holding dir checked against a /proc with nothing alive, then removed.
    fn clear_reset(root: &Path, hold: &str) -> Result<()> {
        let proc_root = tempdir();
        let quiet = quiet_reset_entries(root, hold, &proc_root, 64);
        std::fs::remove_dir_all(proc_root).unwrap();
        remove_reset(root, hold, &quiet?)
    }

    /// sdk 823bbf99: a pre-split scratch's holding dir left by a cut-short delete is the
    /// engine's; the next boot empties it as that engine and removes it. A look-alike that is not
    /// a block base's 0700 dir, or is a link, stays where it is and is only named.
    #[test]
    fn an_engine_owned_holding_dir_is_finished_and_look_alikes_are_left() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempdir();
        let outside = tempdir();
        write(&outside.join("keep"), "x");
        let hold = ".reset-00112233445566778899aabbccddeeff";
        write(&root.join(hold).join("7").join("target/deep/x"), "x");
        std::os::unix::fs::symlink(&outside, root.join(hold).join("7/out")).unwrap();
        std::fs::set_permissions(root.join(hold), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir(root.join(".reset-open")).unwrap();
        std::fs::set_permissions(
            root.join(".reset-open"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside, root.join(".reset-link")).unwrap();

        let not_root = me() + 1;
        let (engine, mut other) = engine_resets(&root, not_root, &[me()]).unwrap();
        other.sort();
        assert_eq!(engine, [(hold.to_string(), me())]);
        assert_eq!(other, [".reset-link", ".reset-open"]);
        let (engine, _) = engine_resets(&root, not_root, &[me() + 64]).unwrap();
        assert!(engine.is_empty(), "only a block base's holding dir");

        remove_engine_reset(&root, hold, me()).unwrap();
        assert!(!root.join(hold).exists());
        assert!(outside.join("keep").exists(), "a link is never followed");
        assert!(root.join(".reset-open").exists() && root.join(".reset-link").exists());
        assert!(
            remove_engine_reset(&root, ".reset-open", me()).is_err(),
            "not 0700"
        );
        assert!(remove_engine_reset(&root, "../x", me()).is_err());
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    /// sdk d8a824f7: root deletes a tree no one uid owns only once it sits in root's own 0700
    /// holding dir, and only while nothing of its block is alive; otherwise it stays held.
    #[test]
    fn root_deletes_a_tree_only_from_its_own_holding_dir_and_only_with_the_block_quiet() {
        let parent = tempdir();
        let outside = tempdir();
        write(&outside.join("keep"), "x");
        write(&parent.join("20000/target/x"), "x");
        std::os::unix::fs::symlink(&outside, parent.join("20000/out")).unwrap();
        let quiet = tempdir();
        remove_held(&parent.join("20000"), &quiet, &[(20_000, 64)]).unwrap();
        assert_eq!(
            std::fs::read_dir(&parent).unwrap().count(),
            0,
            "the tree and its holding dir are gone"
        );
        assert!(outside.join("keep").exists(), "a link is never followed");
        remove_held(&parent.join("20000"), &quiet, &[(20_000, 64)]).unwrap();

        std::os::unix::fs::symlink(&outside, parent.join("20000")).unwrap();
        remove_held(&parent.join("20000"), &quiet, &[(20_000, 64)]).unwrap();
        assert!(
            std::fs::symlink_metadata(parent.join("20000")).is_err(),
            "the link itself went"
        );
        assert!(
            outside.join("keep").exists(),
            "a target swapped for a link is moved as the link, never followed"
        );
        assert_eq!(std::fs::read_dir(&parent).unwrap().count(), 0);

        write(&parent.join("20000/x"), "x");
        let busy = proc_with(20_063);
        let e = remove_held(&parent.join("20000"), &busy, &[(20_000, 64)]).unwrap_err();
        assert!(e.to_string().contains("pid 4242"), "{e}");
        assert!(
            std::fs::symlink_metadata(parent.join("20000")).is_err(),
            "set aside all the same"
        );
        let held: Vec<_> = std::fs::read_dir(&parent)
            .unwrap()
            .map(|e| e.unwrap())
            .collect();
        assert_eq!(held.len(), 1);
        let name = held[0].file_name().into_string().unwrap();
        assert!(name.starts_with(REMOVE_PREFIX), "{name}");
        assert_eq!(held[0].metadata().unwrap().mode() & 0o7777, 0o700);
        assert!(held[0].path().join("20000/x").exists(), "kept, not deleted");
        for d in [parent, outside, quiet, busy] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn a_boot_reset_entry_whose_block_is_alive_stays_held_and_the_rest_go() {
        let root = tempdir();
        let hold = ".reset-0123456789abcdef0123456789abcdef";
        write(&root.join(hold).join("20000/x"), "x");
        write(&root.join(hold).join("20064/x"), "x");
        let busy = proc_with(20_070);
        let quiet = quiet_reset_entries(&root, hold, &busy, 64).unwrap();
        assert_eq!(quiet, [cstr("20000").unwrap()]);
        let e = remove_reset(&root, hold, &quiet).unwrap_err();
        assert!(e.to_string().contains("1 entries stay"), "{e}");
        assert!(!root.join(hold).join("20000").exists());
        assert!(root.join(hold).join("20064/x").exists());
        for d in [root, busy] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn rm_never_follows_a_link_out() {
        let outside = tempdir();
        write(&outside.join("keep"), "x");
        let data = tempdir();
        write(&data.join("scripts/a/b"), "x");
        std::os::unix::fs::symlink(&outside, data.join("scripts/a/out")).unwrap();
        let fd = open_dir(&data).unwrap();
        rm_at(fd.as_fd(), &cstr("scripts").unwrap(), None).unwrap();
        assert!(!data.join("scripts").exists());
        assert!(outside.join("keep").exists());
        let _ = std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o700));
        std::fs::remove_dir_all(&outside).unwrap();
        std::fs::remove_dir_all(&data).unwrap();
    }
}
