// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Recycling a deleted node's uid (plan H6, plan "Delete and slot reuse").
//!
//! Deleting a node retires its slot; the engine lists retired slots in `engine-tmp/uid-retired.json`.
//! At the project's next start, before the engine runs, root removes everything the old node left:
//! its own dirs, anything else under the data dir it still owns (handed to the engine), its entries
//! in the shared temp dirs and its SysV IPC objects. Only then is the uid reported free, in
//! `engine-tmp/uid-recycled.json`, so a new node never inherits an old node's files, processes or IPC.

use std::collections::HashSet;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

use super::layout::{Ids, ENGINE_TMP, NODE_PARENTS};
use super::migrate::{
    block_process, check_header, cstr, fstat, kind, last_os, lstat_at, names, open_dir,
    open_dir_at, read_engine_file, rm_at, validate_nodes, walk, walk_counting, Chown, Distinct,
    NodeEntry, Walked,
};

/// Written by the engine at every retire and at boot.
pub const RETIRED: &str = "uid-retired.json";
/// Written by root once the slots are clean; the engine releases the uids it also holds retired,
/// then removes the file.
pub const RECYCLED: &str = "uid-recycled.json";

/// Where a retired uid may have left files outside the data dir. `/dev/mqueue` holds POSIX message
/// queues an `open(O_CREAT)` there can make even with `mq_open` denied (adversary 7 on ef07aaa7).
pub const SHARED_TEMP: [&str; 5] = ["/tmp", "/var/tmp", "/dev/shm", "/run/lock", "/dev/mqueue"];

/// The scratch root, which the owner sweep never enters: each project's `S` is swept by that
/// project alone. Root's own `<root>.quarantine-*` dirs are skipped too. Only these exact,
/// root-owned names are skipped; any other name starting the same way is swept like the rest
/// (adversary 3 on ef07aaa7).
const SCRATCH_ROOT_NAME: &[u8] = b"wheel-scratch";
const SCRATCH_QUARANTINE_PREFIX: &[u8] = b"wheel-scratch.quarantine-";

fn is_scratch_root_entry(name: &[u8], st: &libc::stat) -> bool {
    kind(st) == libc::S_IFDIR
        && st.st_uid == 0
        && (name == SCRATCH_ROOT_NAME || name.starts_with(SCRATCH_QUARANTINE_PREFIX))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Retired {
    pub version: u32,
    pub base: u32,
    pub nodes: Vec<NodeEntry>,
}

/// The engine's list of retired slots, checked like the migration manifest: same file rules, and
/// each entry a slot uid with only its own per-node paths and a scratch key. `None` when absent.
pub fn read(data_dir: &Path, ids: Ids) -> Result<Option<Retired>> {
    let data = open_dir(data_dir)?;
    let Some(text) = read_engine_file(data.as_fd(), RETIRED, ids.engine_uid)? else {
        return Ok(None);
    };
    let r: Retired = serde_json::from_slice(&text).context("parsing the retired slots")?;
    check_header(r.version, r.base, ids.engine_uid)
        .and_then(|()| validate_nodes(&r.nodes, ids.engine_uid, &mut HashSet::new(), Distinct::Uid))
        .map_err(|e| anyhow::anyhow!("retired slots: {e}"))?;
    Ok(Some(r))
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
    for node in &retired.nodes {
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
    node: &NodeEntry,
    ids: Ids,
    owner: &mut dyn Chown,
    notes: &mut Vec<String>,
) -> Result<Option<String>> {
    if let Some(path) = not_disposable(node) {
        return Ok(Some(format!(
            "it lists {path}, which is not one of its own disposable dirs"
        )));
    }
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

/// The only paths recycle removes for a retired node: `<parent>/<key>` for each of these, derived
/// from its own key (sdk's condition on 43312741). `ws/` and `repos/` hold work and are never
/// removed; what the uid still owns there is handed to the engine. The engine lists the same set.
pub const DISPOSABLE: [&str; 4] = ["creds", "run", "oauth-staging", "tmp"];

/// The first listed path that is not one of the node's own disposable dirs.
fn not_disposable(node: &NodeEntry) -> Option<&str> {
    node.paths
        .iter()
        .find(|p| {
            !DISPOSABLE
                .iter()
                .any(|parent| p.as_str() == format!("{parent}/{}", node.key))
        })
        .map(String::as_str)
}

/// A per-node dir the retired uid owns under a key other than its own: the slot is already
/// another node's, and recycling it would take that node's files.
fn foreign_node_dir(data: BorrowedFd, node: &NodeEntry) -> Result<Option<String>> {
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
    node: &NodeEntry,
    ids: Ids,
    owner: &mut dyn Chown,
    notes: &mut Vec<String>,
) -> Result<()> {
    let data = open_dir(places.data_dir)?;
    for path in &node.paths {
        let (parent, name) = path.split_once('/').expect("validated");
        remove_if_owned(data.as_fd(), parent, name, (node.uid, ids.agent_gid), notes)?;
    }
    match open_dir(places.scratch) {
        Ok(scratch) => {
            remove_named_if_owned(
                scratch.as_fd(),
                &node.scratch_key,
                (node.uid, ids.agent_gid),
                notes,
            )?;
            sweep_owned(
                scratch.as_fd(),
                places.scratch,
                (node.uid, ids.agent_gid),
                false,
                SWEEP_MAX_UNCOUNTED,
                notes,
            )?;
        }
        Err(e) if missing(&e) => {}
        Err(e) => return Err(e.context("opening the project's scratch dir")),
    }
    hand_to_engine(data.as_fd(), node.uid, ids, owner, notes)?;
    for root in &places.temp {
        sweep(root, (node.uid, ids.agent_gid), notes)?;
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
    slot: (u32, u32),
    notes: &mut Vec<String>,
) -> Result<()> {
    match open_dir_at(data, &cstr(parent)?) {
        Ok(p) => remove_named_if_owned(p.as_fd(), name, slot, notes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(anyhow::Error::new(e).context(format!("opening {parent}"))),
    }
}

/// Removes `name` from `dir` only if the retired uid owns it: a path a newer node owns is left alone.
/// The delete is `rm` run as that uid (`slot` is its uid and the agent gid), never a walk by root.
fn remove_named_if_owned(
    dir: BorrowedFd,
    name: &str,
    slot: (u32, u32),
    notes: &mut Vec<String>,
) -> Result<()> {
    let uid = slot.0;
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
        Some(_) => rm_at(dir, &n, Some(slot)),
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
    let top = open_dir_at(data, &cstr(".")?)?;
    walk(top, "the data dir", |dir, entry, st, depth| {
        // A quarantine the migration made or attributed (an engine-only 0700 dir) stays as it
        // was moved. Any other entry of that name gets no exemption (adversary M1).
        if depth == 0
            && entry
                .to_bytes()
                .starts_with(super::migrate::QUARANTINE_PREFIX.as_bytes())
            && kind(st) == libc::S_IFDIR
            && st.st_uid == ids.engine_uid
            && st.st_mode & 0o7777 == 0o700
        {
            return Ok(false);
        }
        let mine = st.st_uid == uid;
        match kind(st) {
            libc::S_IFDIR if st.st_dev != dev => Ok(false),
            libc::S_IFDIR => {
                if mine {
                    let sub = open_dir_at(dir, entry)?;
                    same_entry(sub.as_fd(), entry, st)?;
                    owner.chown(sub.as_fd(), None, ids.engine_uid, ids.engine_gid)?;
                    defang(sub.as_fd(), st.st_mode)?;
                }
                Ok(true)
            }
            libc::S_IFREG if mine && st.st_nlink == 1 => {
                if let Some(file) = open_file_nofollow(dir, entry)? {
                    same_entry(file.as_fd(), entry, st)?;
                    owner.chown(file.as_fd(), None, ids.engine_uid, ids.engine_gid)?;
                    defang(file.as_fd(), st.st_mode)?;
                }
                Ok(false)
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
                Ok(false)
            }
            _ => Ok(false),
        }
    })
}

/// What was opened is still what the walk's lstat saw: same device, inode and owner, and still a
/// single link for a non-dir. A live node that swaps another file or dir in under the retired
/// uid's name between the two gets an error, never a hand-over of its swap (adversary 2 on
/// ef07aaa7); the slot then stays retired.
fn same_entry(fd: BorrowedFd, name: &std::ffi::CStr, seen: &libc::stat) -> Result<()> {
    let now = fstat(fd)?;
    let single = kind(&now) == libc::S_IFDIR || now.st_nlink == 1;
    anyhow::ensure!(
        now.st_dev == seen.st_dev
            && now.st_ino == seen.st_ino
            && now.st_uid == seen.st_uid
            && single,
        "{} changed between its lstat and its open",
        name.to_string_lossy()
    );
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
fn sweep(root: &Path, slot: (u32, u32), notes: &mut Vec<String>) -> Result<()> {
    let dir = match open_dir(root) {
        Ok(d) => d,
        Err(e) if missing(&e) => return Ok(()),
        Err(e) => return Err(e.context(format!("opening {}", root.display()))),
    };
    sweep_owned(dir.as_fd(), root, slot, true, SWEEP_MAX_UNCOUNTED, notes)
}

/// How many entries of other uids one sweep visits before it stops that root with a note
/// (adversary WC-1): a tenant with millions of files in a shared dir costs each recycle bounded
/// time. Whatever the swept uid left past that point is the same named residual as below the
/// depth cap: the sweep still succeeds, the slot is freed, and the project's next node with that
/// uid inherits the leftovers (never another project's: blocks are not reissued across projects).
const SWEEP_MAX_UNCOUNTED: u64 = 4 * super::migrate::REMOVE_MAX_ENTRIES;

/// Every entry under `root` that `uid` owns is removed, at any depth, without following a link or
/// entering another filesystem; with `skip_scratch`, the root-owned scratch root and its
/// quarantines at the top are not entered. Only the uid's own entries count toward the walk's
/// entry cap, and a dir of anyone else at the depth cap is left with a note rather than refusing,
/// so another tenant's files in a shared dir never keep this slot retired (adversary 6 on
/// ef07aaa7). Whatever the uid left below the depth cap inside another tenant's tree stays: the
/// named residual. What the uid owns is deleted by `rm` running as that uid in the directory that
/// holds it; root only walks.
fn sweep_owned(
    root: BorrowedFd,
    shown: &Path,
    slot: (u32, u32),
    skip_scratch: bool,
    uncounted_cap: u64,
    notes: &mut Vec<String>,
) -> Result<()> {
    let dev = fstat(root)?.st_dev;
    let top = open_dir_at(root, &cstr(".")?)?;
    let walked = walk_counting(
        top,
        &shown.display().to_string(),
        |st| st.st_uid == slot.0,
        uncounted_cap,
        |dir, entry, st, depth| {
            if depth == 0 && skip_scratch && is_scratch_root_entry(entry.to_bytes(), st) {
                return Ok(false);
            }
            if st.st_uid == slot.0 {
                rm_at(dir, entry, Some(slot))?;
                notes.push(format!(
                    "removed {} under {}",
                    entry.to_string_lossy(),
                    shown.display()
                ));
                return Ok(false);
            }
            if kind(st) != libc::S_IFDIR || st.st_dev != dev {
                return Ok(false);
            }
            if depth + 1 >= super::migrate::REMOVE_MAX_DEPTH {
                notes.push(format!(
                    "left {} under {}: another uid's tree past the depth cap",
                    entry.to_string_lossy(),
                    shown.display()
                ));
                return Ok(false);
            }
            Ok(true)
        },
    )?;
    if walked == Walked::StoppedAtUncounted {
        notes.push(format!(
            "stopped sweeping {} after {uncounted_cap} entries of other uids",
            shown.display()
        ));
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

/// Writes `engine-tmp/uid-recycled.json` as a new engine-owned 0600 file under a random name, then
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
        return Err(last_os("writing the recycled list"));
    }
    // SAFETY: just opened.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    owner.chown(fd.as_fd(), None, ids.engine_uid, ids.engine_gid)?;
    let body = serde_json::json!({ "version": 1, "base": ids.engine_uid, "recycled": freed });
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
        let e = last_os("placing the recycled list");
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
            r#"{{"version":1,"base":{base},"nodes":[{{"node":"{}","key":"gone","scratch_key":"0123456789ab","uid":{uid},
                "paths":["creds/gone","run/gone","oauth-staging/gone","tmp/gone"]}}]}}"#,
            uuid::Uuid::new_v4()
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
        assert_eq!(r.nodes[0].key, "gone");

        for bad in [
            retired_json(me(), me() + 61),
            retired_json(me(), me()),
            retired_json(me() + 64, me() + 66),
            retired_json(me(), me() + 2).replace("tmp/gone", "creds/other"),
            retired_json(me(), me() + 2).replace("0123456789ab", "ABC"),
            r#"{"version":1,"base":0,"nodes":[],"extra":1}"#.into(),
        ] {
            std::fs::write(&path, &bad).unwrap();
            assert!(read(&data, Ids::for_block(me())).is_err(), "{bad}");
        }

        // A node id deleted, re-created and deleted again: two slots, same node, key and scratch
        // key. Only the uid has to differ, or that project could never start again.
        let node = uuid::Uuid::new_v4();
        let entry = |uid: u32| {
            format!(
                r#"{{"node":"{node}","key":"gone","scratch_key":"0123456789ab","uid":{uid},"paths":["creds/gone"]}}"#
            )
        };
        let twice = |a: u32, b: u32| {
            format!(
                r#"{{"version":1,"base":{},"nodes":[{},{}]}}"#,
                me(),
                entry(a),
                entry(b)
            )
        };
        std::fs::write(&path, twice(me() + 2, me() + 3)).unwrap();
        assert_eq!(
            read(&data, Ids::for_block(me()))
                .unwrap()
                .unwrap()
                .nodes
                .len(),
            2
        );
        std::fs::write(&path, twice(me() + 2, me() + 2)).unwrap();
        assert!(read(&data, Ids::for_block(me())).is_err(), "a uid twice");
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
        std::fs::set_permissions(
            data.join(".quarantine-1"),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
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
            rec.0.contains(&(
                data.join(".quarantine-1/repos/old/HEAD"),
                ids.engine_uid,
                ids.engine_gid
            )),
            "a quarantine name the retired slot owns is no exemption: {:?}",
            rec.0
        );
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(data.join(ENGINE_TMP).join(RECYCLED)).unwrap())
                .unwrap();
        assert_eq!(written["recycled"], serde_json::json!([slot]));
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

    use super::super::migrate::tests::deep_chain;

    /// Adversary's M2 gate for recycle: a retired node's dir, its `S/<scratch_key>` and its file in
    /// a shared temp dir, each a 100,000-deep chain, are deleted by rm as the slot uid; the host
    /// walks none of them and the slot goes free.
    #[test]
    fn hundred_thousand_deep_trees_of_a_retired_slot_are_removed_and_it_goes_free() {
        let (data, scratch, proc_root, tmp) = (tempdir(), tempdir(), tempdir(), tempdir());
        let ids = ids();
        std::fs::create_dir(data.join(ENGINE_TMP)).unwrap();
        std::fs::create_dir(data.join("creds")).unwrap();
        deep_chain(&data.join("creds"), "deep", 100_000);
        deep_chain(&scratch, "0123456789ab", 100_000);
        deep_chain(&tmp, "planted", 100_000);
        let retired: Retired = serde_json::from_str(&format!(
            r#"{{"version":1,"base":{b},"nodes":[
                {{"node":"{}","key":"deep","scratch_key":"0123456789ab","uid":{mine},"paths":["creds/deep"]}}]}}"#,
            uuid::Uuid::new_v4(),
            b = ids.engine_uid,
            mine = me(),
        ))
        .unwrap();
        let (mut rec, mut notes) = (Recorder::default(), Vec::new());
        let freed = recycle(
            &places(&data, &scratch, &proc_root, vec![tmp.clone()]),
            &retired,
            ids,
            &mut rec,
            &mut notes,
        )
        .unwrap();
        assert_eq!(freed, [me()], "{notes:?}");
        assert!(!data.join("creds/deep").exists());
        assert!(!scratch.join("0123456789ab").exists());
        assert!(!tmp.join("planted").exists());
        for d in [data, scratch, proc_root, tmp] {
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

    /// A retired entry acts only on paths derived from its own key: one that lists a workspace or
    /// a store keeps its slot retired and touches nothing, and the other slots still go free.
    #[test]
    fn a_retired_entry_listing_anything_but_its_own_disposable_dirs_stays_retired() {
        let (data, scratch, proc_root) = (tempdir(), tempdir(), tempdir());
        let ids = ids();
        std::fs::create_dir(data.join(ENGINE_TMP)).unwrap();
        write(&data.join("ws/team/work"), "x");
        write(&data.join("repos/gone/HEAD"), "x");
        for (listed, kept) in [
            ("ws/team", "ws/team/work"),
            ("repos/gone", "repos/gone/HEAD"),
        ] {
            let retired: Retired = serde_json::from_str(&format!(
                r#"{{"version":1,"base":{b},"nodes":[
                    {{"node":"{}","key":"gone","scratch_key":"0123456789ab","uid":{mine},"paths":["creds/gone","{listed}"]}},
                    {{"node":"{}","key":"other","scratch_key":"0123456789ac","uid":{free},"paths":["creds/other"]}}]}}"#,
                uuid::Uuid::new_v4(),
                uuid::Uuid::new_v4(),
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
            assert_eq!(freed, [me() + 1], "{listed}");
            assert!(data.join(kept).exists(), "{listed}");
            // The only chown is the engine's own uid-recycled.json, written for the freed slot.
            assert_eq!(rec.0.len(), 1, "{listed}: {:?}", rec.0);
            assert!(
                rec.0[0].0.starts_with(data.join(ENGINE_TMP)),
                "{listed}: {:?}",
                rec.0
            );
            assert!(
                notes
                    .iter()
                    .any(|n| n.contains("kept retired") && n.contains(listed)),
                "{notes:?}"
            );
        }
        // Another node's dir under its own parent is refused with the whole list (the name must
        // be the entry's key), so nothing at all is freed or touched.
        let path = data.join(ENGINE_TMP).join(RETIRED);
        std::fs::write(
            &path,
            retired_json(ids.engine_uid, me()).replace("tmp/gone", "creds/newer"),
        )
        .unwrap();
        assert!(read(&data, ids).is_err());
        for d in [data, scratch, proc_root] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn a_slot_owning_another_keys_dir_stays_retired_and_the_rest_go_free() {
        let (data, scratch, proc_root) = (tempdir(), tempdir(), tempdir());
        let ids = ids();
        std::fs::create_dir(data.join(ENGINE_TMP)).unwrap();
        write(&data.join("creds/newer/.claude.json"), "x");
        let retired: Retired = serde_json::from_str(&format!(
            r#"{{"version":1,"base":{b},"nodes":[
                {{"node":"{}","key":"gone","scratch_key":"0123456789ab","uid":{mine},"paths":["creds/gone"]}},
                {{"node":"{}","key":"other","scratch_key":"0123456789ac","uid":{free},"paths":["creds/other"]}}]}}"#,
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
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
    fn the_temp_sweep_finds_the_uid_at_any_depth_and_skips_only_the_root_owned_scratch_root() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir();
        write(&tmp.join("a/b/c/mine"), "x");
        write(&tmp.join("wheel-scratchX/mine"), "x");
        write(&tmp.join("wheel-scratch/p/mine"), "x");
        write(&tmp.join("wheel-scratch.quarantine-x/mine"), "x");
        let mut notes = Vec::new();
        // Everything is this test's uid, so a sweep of it would take the whole tree; sweep a uid
        // that owns only what the test hands it instead.
        sweep(&tmp, (me() + 1, 0), &mut notes).unwrap();
        assert!(tmp.join("a/b/c/mine").exists(), "another uid's files stay");
        sweep(&tmp, (me(), 0), &mut notes).unwrap();
        assert!(!tmp.join("a").exists(), "found below the top level");
        assert!(
            !tmp.join("wheel-scratchX").exists(),
            "a look-alike name is swept like the rest"
        );
        // The scratch root is skipped only when root owns it: as a plain uid this test's own
        // copies are swept, and as root they stay.
        let root = me() == 0;
        assert_eq!(tmp.join("wheel-scratch/p/mine").exists(), root);
        assert_eq!(tmp.join("wheel-scratch.quarantine-x/mine").exists(), root);
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o700)).unwrap();
        sweep(&tmp.join("absent"), (me(), 0), &mut notes).unwrap();
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn only_the_exact_root_owned_scratch_root_and_its_quarantines_are_skipped() {
        // SAFETY: a zeroed stat is a valid value.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        st.st_mode = libc::S_IFDIR | 0o711;
        assert!(is_scratch_root_entry(b"wheel-scratch", &st));
        assert!(is_scratch_root_entry(b"wheel-scratch.quarantine-ab12", &st));
        assert!(!is_scratch_root_entry(b"wheel-scratchX", &st));
        assert!(!is_scratch_root_entry(b"wheel-scratch.other", &st));
        st.st_uid = 20_002;
        assert!(!is_scratch_root_entry(b"wheel-scratch", &st), "a squat");
        st.st_uid = 0;
        st.st_mode = libc::S_IFREG | 0o644;
        assert!(!is_scratch_root_entry(b"wheel-scratch", &st), "not a dir");
        assert!(SHARED_TEMP.contains(&"/dev/mqueue"));
    }

    /// Another uid's tree in a shared temp dir, deeper than the walk's cap, leaves a note and
    /// never refuses the sweep, so it cannot keep anyone's slot retired (adversary 6 on ef07aaa7).
    #[test]
    fn another_uids_tree_past_the_depth_cap_does_not_fail_the_sweep() {
        let tmp = tempdir();
        deep_chain(&tmp, "theirs", super::super::migrate::REMOVE_MAX_DEPTH + 5);
        let mut notes = Vec::new();
        sweep(&tmp, (me() + 1, 0), &mut notes).unwrap();
        assert!(
            notes.iter().any(|n| n.contains("past the depth cap")),
            "{notes:?}"
        );
        assert!(tmp.join("theirs").exists());
        rm_at(
            open_dir(&tmp).unwrap().as_fd(),
            &cstr("theirs").unwrap(),
            None,
        )
        .unwrap();
        std::fs::remove_dir_all(tmp).unwrap();
    }

    /// Past its ceiling of other uids' entries a sweep stops that root with a note, never an
    /// error, so a tenant with millions of files costs each recycle bounded time (adversary WC-1).
    #[test]
    fn a_sweep_stops_with_a_note_after_its_ceiling_of_other_uids_entries() {
        let tmp = tempdir();
        for n in ["a", "b", "c"] {
            write(&tmp.join(n), "x");
        }
        let mut notes = Vec::new();
        let dir = open_dir(&tmp).unwrap();
        sweep_owned(dir.as_fd(), &tmp, (me() + 1, 0), false, 2, &mut notes).unwrap();
        assert!(
            notes
                .iter()
                .any(|n| n.contains("after 2 entries of other uids")),
            "{notes:?}"
        );
        notes.clear();
        sweep_owned(dir.as_fd(), &tmp, (me() + 1, 0), false, 3, &mut notes).unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        std::fs::remove_dir_all(tmp).unwrap();
    }

    /// The hand-over acts only on what its lstat saw: an fd that is another file is refused.
    #[test]
    fn a_swapped_entry_is_never_handed_over() {
        let dir = tempdir();
        write(&dir.join("mine"), "x");
        write(&dir.join("theirs"), "y");
        let d = open_dir(&dir).unwrap();
        let seen = lstat_at(d.as_fd(), &cstr("mine").unwrap())
            .unwrap()
            .unwrap();
        let mine = open_file_nofollow(d.as_fd(), &cstr("mine").unwrap())
            .unwrap()
            .unwrap();
        same_entry(mine.as_fd(), &cstr("mine").unwrap(), &seen).unwrap();
        let theirs = open_file_nofollow(d.as_fd(), &cstr("theirs").unwrap())
            .unwrap()
            .unwrap();
        assert!(same_entry(theirs.as_fd(), &cstr("mine").unwrap(), &seen).is_err());
        std::fs::hard_link(dir.join("mine"), dir.join("second")).unwrap();
        assert!(
            same_entry(mine.as_fd(), &cstr("mine").unwrap(), &seen).is_err(),
            "a second link appeared"
        );
        std::fs::remove_dir_all(dir).unwrap();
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
