// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Recycling a deleted node's uid (finding 070 H6, plan "Delete and slot reuse").
//!
//! Deleting a node retires its slot; the engine lists retired slots in `engine-tmp/retired-slots.json`.
//! At the project's next start, before the engine runs, root removes everything the old node left:
//! its own dirs, anything else under the data dir it still owns (handed to the engine), its entries
//! in the shared temp dirs and its SysV IPC objects. Only then is the uid reported free, in
//! `engine-tmp/slots-freed.json`, so a new node never inherits an old node's files, processes or IPC.

use std::collections::HashSet;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

use super::layout::{Ids, ENGINE_TMP, NODE_PARENTS};
use super::migrate::{
    block_process, check_header, component_ok, cstr, fstat, kind, last_os, lstat_at, names,
    open_dir, open_dir_at, read_engine_file, remove_tree, scratch_key_ok, slots, Chown,
    OLD_BUILDER, REMOVE_MAX_DEPTH, REMOVE_MAX_ENTRIES,
};

/// Written by the engine at every retire and at boot.
pub const RETIRED: &str = "retired-slots.json";
/// Written by root once the slots are clean; the engine releases the uids it also holds retired,
/// then removes the file.
pub const RECYCLED: &str = "slots-freed.json";

/// Where a retired uid may have left files outside the data dir.
pub const SHARED_TEMP: [&str; 4] = ["/tmp", "/var/tmp", "/dev/shm", "/run/lock"];

/// Names in a shared temp dir the owner sweep never enters: the scratch root and its quarantines,
/// where each project's `S` is swept by that project alone.
const SWEEP_SKIP: &str = "wheel-scratch";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Retired {
    pub version: u32,
    pub base: u32,
    pub retired: Vec<Slot>,
}

/// One retired slot: the uid, the node's dir name under each per-node parent, and its dir under `S`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Slot {
    pub uid: u32,
    pub key: String,
    pub scratch_key: String,
}

impl Slot {
    /// Its per-node dirs, derived from the key here, never named by the engine. `ws/` is not
    /// among them: a workspace is the user's work and is handed to the engine, not removed.
    fn paths(&self) -> impl Iterator<Item = (&'static str, &str)> {
        NODE_PARENTS
            .iter()
            .filter(|p| **p != "ws")
            .map(move |p| (*p, self.key.as_str()))
    }
}

/// The engine's list of retired slots, read with the manifest's file rules: one link, a size cap,
/// a strict schema; each uid a node slot, each uid, key and scratch key once. `None` when absent.
pub fn read(data_dir: &Path, ids: Ids) -> Result<Option<Retired>> {
    let data = open_dir(data_dir)?;
    let Some(text) = read_engine_file(data.as_fd(), RETIRED, ids.engine_uid)? else {
        return Ok(None);
    };
    let r: Retired = serde_json::from_slice(&text).context("parsing the retired slots")?;
    check_header(r.version, r.base, ids.engine_uid)
        .and_then(|()| validate_slots(&r.retired, ids.engine_uid))
        .map_err(|e| anyhow::anyhow!("retired slots: {e}"))?;
    Ok(Some(r))
}

fn validate_slots(retired: &[Slot], base: u32) -> Result<(), String> {
    let (mut uids, mut keys, mut scratch) = (HashSet::new(), HashSet::new(), HashSet::new());
    for s in retired {
        if !slots(base).contains(&s.uid) || !uids.insert(s.uid) {
            return Err(format!("uid {} is not a node slot, or repeats", s.uid));
        }
        if !component_ok(&s.key) || s.key == OLD_BUILDER || !keys.insert(s.key.as_str()) {
            return Err(format!("uid {} has a bad or repeated key", s.uid));
        }
        if !scratch_key_ok(&s.scratch_key) || !scratch.insert(s.scratch_key.as_str()) {
            return Err(format!("uid {} has a bad or repeated scratch_key", s.uid));
        }
    }
    Ok(())
}

/// What one recycle pass touches, so a test can point it at temp dirs.
pub struct Places<'a> {
    pub data_dir: &'a Path,
    /// The project's scratch root `S`.
    pub scratch: &'a Path,
    pub proc_root: &'a Path,
    pub temp: Vec<PathBuf>,
    pub sysvipc: PathBuf,
}

/// Recycles every retired slot that has no process left, and reports them free. A slot that cannot
/// be recycled cleanly (a live process, a per-node dir under another node's key, any error on the
/// way) stays retired, is noted, and is tried again at the next start; the others still go free
/// and the project still starts (adversary M4). Returns the freed uids.
pub fn recycle(
    places: &Places,
    retired: &Retired,
    ids: Ids,
    owner: &mut dyn Chown,
    notes: &mut Vec<String>,
) -> Result<Vec<u32>> {
    let mut freed = Vec::new();
    for node in &retired.retired {
        match recycle_slot(places, node, ids, owner, notes) {
            Ok(Some(why)) => notes.push(format!("uid {} kept retired: {why}", node.uid)),
            Ok(None) => freed.push(node.uid),
            Err(e) => notes.push(format!("uid {} kept retired: {e:#}", node.uid)),
        }
    }
    write_recycled(places.data_dir, ids, &freed, owner)?;
    Ok(freed)
}

/// `Some(reason)` when the slot must stay retired without anything being touched.
fn recycle_slot(
    places: &Places,
    node: &Slot,
    ids: Ids,
    owner: &mut dyn Chown,
    notes: &mut Vec<String>,
) -> Result<Option<String>> {
    if let Some(pid) = block_process(places.proc_root, node.uid, 1)? {
        return Ok(Some(format!("pid {pid} still runs as it")));
    }
    let data = open_dir(places.data_dir)?;
    if let Some(other) = foreign_node_dir(data.as_fd(), node)? {
        return Ok(Some(format!(
            "it owns {other}, a per-node dir that is not its own ({})",
            node.key
        )));
    }
    recycle_one(places, node, ids, owner, notes)?;
    Ok(None)
}

/// A per-node dir the retired uid owns under a key other than its own: the slot is already
/// another node's, and recycling it would take that node's files.
fn foreign_node_dir(data: BorrowedFd, node: &Slot) -> Result<Option<String>> {
    for parent in NODE_PARENTS.iter().filter(|p| **p != "ws") {
        let dir = match open_dir_at(data, &cstr(parent)?) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(anyhow::Error::new(e).context(format!("opening {parent}"))),
        };
        for entry in names(dir.as_fd())? {
            let Some(st) = lstat_at(dir.as_fd(), &entry)? else {
                continue;
            };
            if st.st_uid == node.uid && entry.to_bytes() != node.key.as_bytes() {
                return Ok(Some(format!("{parent}/{}", entry.to_string_lossy())));
            }
        }
    }
    Ok(None)
}

fn recycle_one(
    places: &Places,
    node: &Slot,
    ids: Ids,
    owner: &mut dyn Chown,
    notes: &mut Vec<String>,
) -> Result<()> {
    let data = open_dir(places.data_dir)?;
    for (parent, name) in node.paths() {
        remove_if_owned(data.as_fd(), parent, name, node.uid, notes)?;
    }
    match open_dir(places.scratch) {
        Ok(scratch) => {
            remove_named_if_owned(scratch.as_fd(), &node.scratch_key, node.uid, notes)?;
            sweep_owned(scratch.as_fd(), places.scratch, node.uid, None, notes)?;
        }
        Err(e) if missing(&e) => {}
        Err(e) => return Err(e.context("opening the project's scratch dir")),
    }
    hand_to_engine(data.as_fd(), node.uid, ids, owner, notes)?;
    for root in &places.temp {
        sweep(root, node.uid, notes)?;
    }
    remove_ipc(&places.sysvipc, node.uid, notes)
}

fn missing(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>()
        .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
}

fn remove_if_owned(
    data: BorrowedFd,
    parent: &str,
    name: &str,
    uid: u32,
    notes: &mut Vec<String>,
) -> Result<()> {
    match open_dir_at(data, &cstr(parent)?) {
        Ok(p) => remove_named_if_owned(p.as_fd(), name, uid, notes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(anyhow::Error::new(e).context(format!("opening {parent}"))),
    }
}

/// Removes `name` from `dir` only if the retired uid owns it: a path a newer node owns is left alone.
fn remove_named_if_owned(
    dir: BorrowedFd,
    name: &str,
    uid: u32,
    notes: &mut Vec<String>,
) -> Result<()> {
    let n = cstr(name)?;
    match lstat_at(dir, &n)? {
        None => Ok(()),
        Some(st) if st.st_uid != uid => {
            notes.push(format!(
                "left {name}: owned by uid {}, not {uid}",
                st.st_uid
            ));
            Ok(())
        }
        Some(_) => remove_tree(dir, &n),
    }
}

/// Everything else under the data dir the retired uid still owns becomes the engine's, without
/// following a link or leaving the filesystem. What is handed over loses group/other write and
/// setuid/setgid; a link, fifo, socket or device of that uid, and a multi-link file (its other
/// names are out of sight), are removed rather than handed over (adversary L4).
fn hand_to_engine(
    data: BorrowedFd,
    uid: u32,
    ids: Ids,
    owner: &mut dyn Chown,
    notes: &mut Vec<String>,
) -> Result<()> {
    let dev = fstat(data)?.st_dev;
    let mut seen = 0u64;
    let mut stack = vec![(open_dir_at(data, &cstr(".")?)?, 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        for entry in names(dir.as_fd())? {
            // A quarantine, the engine's or the host's, stays as it was moved: engine-only 0700.
            if depth == 0
                && entry
                    .to_bytes()
                    .starts_with(super::migrate::QUARANTINE_PREFIX.as_bytes())
            {
                continue;
            }
            let Some(st) = lstat_at(dir.as_fd(), &entry)? else {
                continue;
            };
            seen += 1;
            anyhow::ensure!(
                seen <= REMOVE_MAX_ENTRIES,
                "the data dir holds more than {REMOVE_MAX_ENTRIES} entries"
            );
            let mine = st.st_uid == uid;
            match kind(&st) {
                libc::S_IFDIR if st.st_dev != dev => {}
                libc::S_IFDIR => {
                    anyhow::ensure!(
                        depth + 1 < REMOVE_MAX_DEPTH,
                        "the data dir is deeper than {REMOVE_MAX_DEPTH} levels"
                    );
                    let sub = open_dir_at(dir.as_fd(), &entry)?;
                    if mine {
                        owner.chown(sub.as_fd(), None, ids.engine_uid, ids.engine_gid)?;
                        defang(sub.as_fd(), st.st_mode)?;
                    }
                    stack.push((sub, depth + 1));
                }
                libc::S_IFREG if mine && st.st_nlink == 1 => {
                    let Some(file) = open_file_nofollow(dir.as_fd(), &entry)? else {
                        continue;
                    };
                    owner.chown(file.as_fd(), None, ids.engine_uid, ids.engine_gid)?;
                    defang(file.as_fd(), st.st_mode)?;
                }
                _ if mine => {
                    // SAFETY: valid fd and name; unlink does not follow a link.
                    if unsafe { libc::unlinkat(dir.as_raw_fd(), entry.as_ptr(), 0) } != 0 {
                        return Err(last_os("removing a special file of a retired uid"));
                    }
                    notes.push(format!(
                        "removed {}: a link, special or multi-link file of a retired uid",
                        entry.to_string_lossy()
                    ));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Clears group/other write and setuid/setgid on what a retired uid hands over.
fn defang(fd: BorrowedFd, mode: u32) -> Result<()> {
    let keep = mode & 0o7777 & !(0o022 | libc::S_ISUID | libc::S_ISGID);
    if keep != mode & 0o7777 {
        super::migrate::fchmod(fd, keep)?;
    }
    Ok(())
}

/// A regular file opened without following a link or blocking on it; `None` if it went away.
fn open_file_nofollow(dir: BorrowedFd, name: &std::ffi::CStr) -> Result<Option<OwnedFd>> {
    // SAFETY: valid fd and name; O_NOFOLLOW refuses a link, O_NONBLOCK|O_NOCTTY never wait on or
    // adopt anything that is not a plain file.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(anyhow::Error::new(e).context(format!("opening {}", name.to_string_lossy())));
    }
    // SAFETY: just opened.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    anyhow::ensure!(
        kind(&fstat(fd.as_fd())?) == libc::S_IFREG,
        "{} changed type under the walk",
        name.to_string_lossy()
    );
    Ok(Some(fd))
}

/// Removes the retired uid's entries anywhere in a shared temp dir (adversary M5).
fn sweep(root: &Path, uid: u32, notes: &mut Vec<String>) -> Result<()> {
    let dir = match open_dir(root) {
        Ok(d) => d,
        Err(e) if missing(&e) => return Ok(()),
        Err(e) => return Err(e.context(format!("opening {}", root.display()))),
    };
    sweep_owned(dir.as_fd(), root, uid, Some(SWEEP_SKIP), notes)
}

/// Every entry under `root` that `uid` owns is removed, at any depth, without following a link or
/// entering another filesystem; top-level names starting with `skip` are not entered. Bounded by
/// the [`remove_tree`] caps, past which it refuses (the slot then stays retired).
fn sweep_owned(
    root: BorrowedFd,
    shown: &Path,
    uid: u32,
    skip: Option<&str>,
    notes: &mut Vec<String>,
) -> Result<()> {
    let dev = fstat(root)?.st_dev;
    let mut seen = 0u64;
    let mut stack = vec![(open_dir_at(root, &cstr(".")?)?, 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        for entry in names(dir.as_fd())? {
            if depth == 0 && skip.is_some_and(|s| entry.to_bytes().starts_with(s.as_bytes())) {
                continue;
            }
            let Some(st) = lstat_at(dir.as_fd(), &entry)? else {
                continue;
            };
            seen += 1;
            anyhow::ensure!(
                seen <= REMOVE_MAX_ENTRIES,
                "{} holds more than {REMOVE_MAX_ENTRIES} entries",
                shown.display()
            );
            if st.st_uid == uid {
                remove_tree(dir.as_fd(), &entry)?;
                notes.push(format!(
                    "removed {} under {}",
                    entry.to_string_lossy(),
                    shown.display()
                ));
            } else if kind(&st) == libc::S_IFDIR && st.st_dev == dev {
                anyhow::ensure!(
                    depth + 1 < REMOVE_MAX_DEPTH,
                    "{} is deeper than {REMOVE_MAX_DEPTH} levels",
                    shown.display()
                );
                stack.push((open_dir_at(dir.as_fd(), &entry)?, depth + 1));
            }
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Ipc {
    Shm,
    Msg,
    Sem,
}

/// Ids of the objects in one `/proc/sysvipc/*` listing whose owner or creator is `uid`.
pub fn ipc_ids(listing: &str, uid: u32) -> Vec<i32> {
    let mut lines = listing.lines();
    let Some(header) = lines.next() else {
        return Vec::new();
    };
    let cols: Vec<&str> = header.split_whitespace().collect();
    let at = |name| cols.iter().position(|c| *c == name);
    let (Some(uid_at), Some(cuid_at)) = (at("uid"), at("cuid")) else {
        return Vec::new();
    };
    lines
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let owned = [uid_at, cuid_at]
                .iter()
                .any(|i| f.get(*i).and_then(|v| v.parse::<u32>().ok()) == Some(uid));
            owned.then(|| f.get(1)?.parse().ok()).flatten()
        })
        .collect()
}

pub fn remove_ipc_object(kind: Ipc, id: i32) -> std::io::Result<()> {
    // SAFETY: IPC_RMID takes no buffer that is read; a null one is accepted.
    let rc = unsafe {
        match kind {
            Ipc::Shm => libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut()),
            Ipc::Msg => libc::msgctl(id, libc::IPC_RMID, std::ptr::null_mut()),
            Ipc::Sem => libc::semctl(id, 0, libc::IPC_RMID),
        }
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Removes the uid's SysV IPC objects. Any it cannot remove keep the slot retired (adversary L5).
fn remove_ipc(sysvipc: &Path, uid: u32, notes: &mut Vec<String>) -> Result<()> {
    let mut left = Vec::new();
    for (file, kind) in [("shm", Ipc::Shm), ("msg", Ipc::Msg), ("sem", Ipc::Sem)] {
        let listing = match std::fs::read_to_string(sysvipc.join(file)) {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => anyhow::bail!("cannot list SysV {file}: {e}"),
        };
        for id in ipc_ids(&listing, uid) {
            match remove_ipc_object(kind, id) {
                Ok(()) => notes.push(format!("removed SysV {file} {id} of uid {uid}")),
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {}
                Err(e) => left.push(format!("{file} {id}: {e}")),
            }
        }
    }
    anyhow::ensure!(left.is_empty(), "SysV objects left: {}", left.join(", "));
    Ok(())
}

/// Writes `engine-tmp/slots-freed.json` as a new engine-owned 0600 file under a random name, then
/// renames it over the old one: the engine never reads a half-written list, and nothing at the
/// final name is ever written through.
fn write_recycled(data_dir: &Path, ids: Ids, freed: &[u32], owner: &mut dyn Chown) -> Result<()> {
    let data = open_dir(data_dir)?;
    let tmp = open_dir_at(data.as_fd(), &cstr(ENGINE_TMP)?).context("opening engine-tmp")?;
    let staged = cstr(&format!(".{RECYCLED}.{}", uuid::Uuid::new_v4().simple()))?;
    // SAFETY: valid fd and name; O_EXCL with O_NOFOLLOW never opens anything already there.
    let fd = unsafe {
        libc::openat(
            tmp.as_raw_fd(),
            staged.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(last_os("writing the freed slots"));
    }
    // SAFETY: just opened.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    owner.chown(fd.as_fd(), None, ids.engine_uid, ids.engine_gid)?;
    let body = serde_json::json!({ "version": 1, "base": ids.engine_uid, "freed": freed });
    let file = std::fs::File::from(fd);
    std::io::Write::write_all(&mut &file, body.to_string().as_bytes())?;
    file.sync_all()?;
    let name = cstr(RECYCLED)?;
    // SAFETY: valid fd and names; rename replaces a link at the final name, never follows it.
    if unsafe {
        libc::renameat(
            tmp.as_raw_fd(),
            staged.as_ptr(),
            tmp.as_raw_fd(),
            name.as_ptr(),
        )
    } != 0
    {
        let e = last_os("placing the freed slots");
        // SAFETY: valid fd and name.
        unsafe { libc::unlinkat(tmp.as_raw_fd(), staged.as_ptr(), 0) };
        return Err(e);
    }
    // SAFETY: valid fd; makes the rename durable.
    unsafe { libc::fsync(tmp.as_raw_fd()) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;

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
        let d = std::env::temp_dir().join(format!("wheel-recycle-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&d).unwrap();
        d.canonicalize().unwrap()
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// A block whose first slot is this test's own uid, so the files it makes read as the slot's.
    fn ids() -> Ids {
        Ids::for_block(me() - 2)
    }

    fn retired_json(base: u32, uid: u32) -> String {
        format!(
            r#"{{"version":1,"base":{base},"retired":[{{"uid":{uid},"key":"gone","scratch_key":"0123456789ab"}}]}}"#
        )
    }

    #[test]
    fn the_retired_list_is_read_with_the_manifest_rules() {
        let data = tempdir();
        assert!(
            read(&data, Ids::for_block(me())).is_err(),
            "no engine-tmp at all"
        );
        std::fs::create_dir(data.join(ENGINE_TMP)).unwrap();
        assert!(read(&data, Ids::for_block(me())).unwrap().is_none());

        let path = data.join(ENGINE_TMP).join(RETIRED);
        std::fs::write(&path, retired_json(me(), me() + 2)).unwrap();
        let r = read(&data, Ids::for_block(me())).unwrap().unwrap();
        assert_eq!(r.retired[0].key, "gone");

        for bad in [
            retired_json(me(), me() + 61),
            retired_json(me(), me()),
            retired_json(me() + 64, me() + 66),
            retired_json(me(), me() + 2).replace("\"gone\"", "\"..\""),
            retired_json(me(), me() + 2).replace("\"gone\"", "\"builder\""),
            retired_json(me(), me() + 2).replace("0123456789ab", "ABC"),
            retired_json(me(), me() + 2).replace("\"key\"", "\"paths\":[],\"key\""),
            format!(
                r#"{{"version":1,"base":{b},"retired":[{{"uid":{u},"key":"a","scratch_key":"0123456789ab"}},{{"uid":{u},"key":"b","scratch_key":"0123456789ac"}}]}}"#,
                b = me(),
                u = me() + 2
            ),
            format!(
                r#"{{"version":1,"base":{b},"retired":[{{"uid":{},"key":"a","scratch_key":"0123456789ab"}},{{"uid":{},"key":"a","scratch_key":"0123456789ac"}}]}}"#,
                me() + 2,
                me() + 3,
                b = me()
            ),
            r#"{"version":1,"base":0,"retired":[],"extra":1}"#.into(),
        ] {
            std::fs::write(&path, &bad).unwrap();
            assert!(read(&data, Ids::for_block(me())).is_err(), "{bad}");
        }
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn a_retired_slot_leaves_nothing_behind_and_is_reported_free() {
        let (data, scratch, tmp) = (tempdir(), tempdir(), tempdir());
        let ids = ids();
        let slot = me();
        std::fs::create_dir(data.join(ENGINE_TMP)).unwrap();
        write(&data.join("creds/gone/.claude.json"), "x");
        write(&data.join("run/gone/token"), "x");
        write(&data.join("ws/gone-ws/src/lib.rs"), "x");
        write(&data.join("ws/team/left-behind"), "x");
        write(&scratch.join("0123456789ab/target/debug/x"), "x");
        write(&scratch.join("gone/kept"), "x");
        write(&tmp.join("gone-socket-dir/s"), "x");
        write(&data.join("wheel.db"), "db");
        write(&data.join(".quarantine-1/repos/old/HEAD"), "x");
        std::fs::hard_link(
            data.join("ws/team/left-behind"),
            data.join("ws/team/second-name"),
        )
        .unwrap();

        let proc_root = tempdir();
        let places = Places {
            data_dir: &data,
            scratch: &scratch,
            proc_root: &proc_root,
            temp: vec![tmp.clone()],
            sysvipc: proc_root.join("sysvipc"),
        };
        let retired: Retired = serde_json::from_str(&retired_json(ids.engine_uid, slot)).unwrap();
        let (mut rec, mut notes) = (Recorder::default(), Vec::new());
        let freed = recycle(&places, &retired, ids, &mut rec, &mut notes).unwrap();
        assert_eq!(freed, [slot]);

        for gone in ["creds/gone", "run/gone"] {
            assert!(!data.join(gone).exists(), "{gone} is still there");
        }
        assert!(
            data.join("ws/gone-ws/src/lib.rs").exists(),
            "a workspace is the user's work: handed over, not removed"
        );
        assert!(rec
            .0
            .contains(&(data.join("ws/gone-ws"), ids.engine_uid, ids.engine_gid)));
        let names_left = ["left-behind", "second-name"]
            .iter()
            .filter(|n| data.join("ws/team").join(n).exists())
            .count();
        assert_eq!(
            names_left, 1,
            "the multi-link name is removed, the last one handed over"
        );
        assert!(notes.iter().any(|n| n.contains("multi-link")), "{notes:?}");
        assert!(!scratch.join("0123456789ab").exists());
        assert!(
            !scratch.join("gone/kept").exists(),
            "anything else the uid owns in S goes too, whatever its name"
        );
        assert!(!tmp.join("gone-socket-dir").exists());
        assert!(
            rec.0
                .contains(&(data.join("wheel.db"), ids.engine_uid, ids.engine_gid)),
            "what the slot still owns becomes the engine's: {:?}",
            rec.0
        );
        assert!(rec
            .0
            .contains(&(data.join("ws/team"), ids.engine_uid, ids.engine_gid)));
        assert!(
            !rec.0
                .iter()
                .any(|(p, ..)| p.starts_with(data.join(".quarantine-1"))),
            "a quarantine is never chowned: {:?}",
            rec.0
        );
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(data.join(ENGINE_TMP).join(RECYCLED)).unwrap())
                .unwrap();
        assert_eq!(written["freed"], serde_json::json!([slot]));
        for d in [data, scratch, tmp, proc_root] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn a_slot_with_a_live_process_stays_retired_and_a_newer_owner_is_left_alone() {
        let (data, scratch) = (tempdir(), tempdir());
        let ids = Ids::for_block(me() + 1000);
        std::fs::create_dir(data.join(ENGINE_TMP)).unwrap();
        write(&data.join("creds/gone/x"), "x");
        let proc_root = tempdir();
        let slot = ids.engine_uid + 2;
        write(
            &proc_root.join("77/status"),
            &format!("State:\tS\nUid:\t{slot}\t{slot}\t{slot}\t{slot}\n"),
        );
        let places = Places {
            data_dir: &data,
            scratch: &scratch,
            proc_root: &proc_root,
            temp: vec![],
            sysvipc: proc_root.join("sysvipc"),
        };
        let retired: Retired = serde_json::from_str(&retired_json(ids.engine_uid, slot)).unwrap();
        let (mut rec, mut notes) = (Recorder::default(), Vec::new());
        assert!(recycle(&places, &retired, ids, &mut rec, &mut notes)
            .unwrap()
            .is_empty());
        assert!(notes[0].contains("pid 77"), "{notes:?}");

        std::fs::remove_file(proc_root.join("77/status")).unwrap();
        let freed = recycle(&places, &retired, ids, &mut rec, &mut notes).unwrap();
        assert_eq!(freed, [slot]);
        assert!(
            data.join("creds/gone/x").exists(),
            "a dir another uid owns is not the retired node's to lose"
        );
        assert!(
            notes.iter().any(|n| n.starts_with("left gone")),
            "{notes:?}"
        );
        for d in [data, scratch, proc_root] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }

    fn places<'a>(
        data: &'a Path,
        scratch: &'a Path,
        proc_root: &'a Path,
        temp: Vec<PathBuf>,
    ) -> Places<'a> {
        Places {
            data_dir: data,
            scratch,
            proc_root,
            temp,
            sysvipc: proc_root.join("sysvipc"),
        }
    }

    #[test]
    fn a_slot_owning_another_keys_dir_stays_retired_and_the_rest_go_free() {
        let (data, scratch, proc_root) = (tempdir(), tempdir(), tempdir());
        let ids = ids();
        std::fs::create_dir(data.join(ENGINE_TMP)).unwrap();
        write(&data.join("creds/newer/.claude.json"), "x");
        let retired: Retired = serde_json::from_str(&format!(
            r#"{{"version":1,"base":{b},"retired":[
                {{"uid":{mine},"key":"gone","scratch_key":"0123456789ab"}},
                {{"uid":{free},"key":"other","scratch_key":"0123456789ac"}}]}}"#,
            b = ids.engine_uid,
            mine = me(),
            free = me() + 1,
        ))
        .unwrap();
        let (mut rec, mut notes) = (Recorder::default(), Vec::new());
        let freed = recycle(
            &places(&data, &scratch, &proc_root, vec![]),
            &retired,
            ids,
            &mut rec,
            &mut notes,
        )
        .unwrap();
        assert_eq!(freed, [me() + 1], "one bad slot never holds up the others");
        assert!(data.join("creds/newer/.claude.json").exists());
        assert!(!rec
            .0
            .iter()
            .any(|(p, ..)| p.starts_with(data.join("creds/newer"))));
        assert!(
            notes
                .iter()
                .any(|n| n.contains("kept retired") && n.contains("creds/newer")),
            "{notes:?}"
        );
        for d in [data, scratch, proc_root] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn an_unreadable_proc_keeps_the_slot_retired() {
        let (data, scratch) = (tempdir(), tempdir());
        let ids = ids();
        std::fs::create_dir(data.join(ENGINE_TMP)).unwrap();
        let no_proc = data.join("no-proc");
        let retired: Retired = serde_json::from_str(&retired_json(ids.engine_uid, me())).unwrap();
        let (mut rec, mut notes) = (Recorder::default(), Vec::new());
        let freed = recycle(
            &places(&data, &scratch, &no_proc, vec![]),
            &retired,
            ids,
            &mut rec,
            &mut notes,
        )
        .unwrap();
        assert!(freed.is_empty(), "{notes:?}");
        for d in [data, scratch] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn what_is_handed_over_loses_write_for_others_and_set_id_bits() {
        use std::os::unix::fs::PermissionsExt;
        let data = tempdir();
        let ids = ids();
        write(&data.join("ws/team/tool"), "x");
        std::fs::set_permissions(
            data.join("ws/team/tool"),
            std::fs::Permissions::from_mode(0o6777),
        )
        .unwrap();
        std::fs::set_permissions(
            data.join("ws/team"),
            std::fs::Permissions::from_mode(0o2777),
        )
        .unwrap();
        std::os::unix::fs::symlink("/etc/shadow", data.join("ws/team/link")).unwrap();
        let fifo = cstr(data.join("ws/team/fifo").to_str().unwrap()).unwrap();
        // SAFETY: a valid path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o666) }, 0);

        let (mut rec, mut notes) = (Recorder::default(), Vec::new());
        let d = open_dir(&data).unwrap();
        hand_to_engine(d.as_fd(), me(), ids, &mut rec, &mut notes).unwrap();
        let mode = |p: &str| {
            std::fs::symlink_metadata(data.join(p))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        assert_eq!(mode("ws/team/tool"), 0o755);
        assert_eq!(mode("ws/team"), 0o755);
        assert!(std::fs::symlink_metadata(data.join("ws/team/link")).is_err());
        assert!(std::fs::symlink_metadata(data.join("ws/team/fifo")).is_err());
        assert!(rec
            .0
            .contains(&(data.join("ws/team/tool"), ids.engine_uid, ids.engine_gid)));
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn the_temp_sweep_finds_the_uid_at_any_depth_and_never_enters_the_scratch_root() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir();
        write(&tmp.join("a/b/c/mine"), "x");
        write(&tmp.join("wheel-scratch/p/mine"), "x");
        write(&tmp.join("wheel-scratch.quarantine-x/mine"), "x");
        let mut notes = Vec::new();
        // Everything is this test's uid, so a sweep of it would take the whole tree; sweep a uid
        // that owns only what the test hands it instead.
        sweep(&tmp, me() + 1, &mut notes).unwrap();
        assert!(tmp.join("a/b/c/mine").exists(), "another uid's files stay");
        sweep(&tmp, me(), &mut notes).unwrap();
        assert!(!tmp.join("a").exists(), "found below the top level");
        assert!(tmp.join("wheel-scratch/p/mine").exists());
        assert!(tmp.join("wheel-scratch.quarantine-x/mine").exists());
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o700)).unwrap();
        sweep(&tmp.join("absent"), me(), &mut notes).unwrap();
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn ipc_listings_are_read_by_their_own_header() {
        let shm = "       key      shmid perms       size  cpid  lpid nattch   uid   gid  cuid  cgid      atime      dtime      ctime        rss       swap\n\
                            0          7   600       4096  1  1  0  20002  20001  20002  20001 0 0 0 0 0\n\
                            0          8   600       4096  1  1  0  1000  1000  20002  1000 0 0 0 0 0\n\
                            0          9   600       4096  1  1  0  1000  1000  1000  1000 0 0 0 0 0\n";
        assert_eq!(ipc_ids(shm, 20002), [7, 8], "owner or creator");
        let sem = "       key      semid perms      nsems   uid   gid  cuid  cgid      otime      ctime\n\
                            0          3   600          1  20002  20001  20002  20001 0 0\n";
        assert_eq!(ipc_ids(sem, 20002), [3]);
        assert!(ipc_ids("", 1).is_empty());
        assert!(
            ipc_ids("key id perms\n0 1 600\n", 1).is_empty(),
            "no uid column"
        );
    }

    #[test]
    fn a_segment_is_removed_by_id() {
        // SAFETY: a private segment this test owns and removes.
        let id = unsafe { libc::shmget(libc::IPC_PRIVATE, 4096, libc::IPC_CREAT | 0o600) };
        if id < 0 {
            return;
        }
        remove_ipc_object(Ipc::Shm, id).unwrap();
        assert!(remove_ipc_object(Ipc::Shm, id).is_err(), "already gone");
    }
}
