// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Recycling a deleted node's uid (finding 070 H6, plan "Delete and slot reuse").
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

use super::layout::{Ids, ENGINE_TMP};
use super::migrate::{
    block_process, check_header, cstr, fstat, kind, last_os, lstat_at, names, open_dir,
    open_dir_at, read_engine_file, remove_tree, validate_nodes, Chown, NodeEntry,
};

/// Written by the engine when it retires a slot.
pub const RETIRED: &str = "uid-retired.json";
/// Written by root once the slots are clean; the engine frees them and removes the file.
pub const RECYCLED: &str = "uid-recycled.json";

/// Where a retired uid may have left files outside the data dir.
pub const SHARED_TEMP: [&str; 3] = ["/tmp", "/var/tmp", "/dev/shm"];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Retired {
    pub version: u32,
    pub base: u32,
    pub nodes: Vec<NodeEntry>,
}

/// The engine's list of retired slots, checked like the migration manifest: same file rules, and
/// each entry a slot uid with only its own per-node paths. `None` when nothing is retired.
pub fn read(data_dir: &Path, ids: Ids) -> Result<Option<Retired>> {
    let data = open_dir(data_dir)?;
    let Some(text) = read_engine_file(data.as_fd(), RETIRED, ids.engine_uid)? else {
        return Ok(None);
    };
    let r: Retired = serde_json::from_slice(&text).context("parsing the retired slots")?;
    check_header(r.version, r.base, ids.engine_uid)
        .and_then(|()| validate_nodes(&r.nodes, ids.engine_uid, &mut HashSet::new()))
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

/// Recycles every retired slot that has no process left, and reports them free. A slot with a
/// live process stays retired and is tried again at the next start. Returns the freed uids.
pub fn recycle(
    places: &Places,
    retired: &Retired,
    ids: Ids,
    owner: &mut dyn Chown,
    notes: &mut Vec<String>,
) -> Result<Vec<u32>> {
    let mut freed = Vec::new();
    for node in &retired.nodes {
        if let Some(pid) = block_process(places.proc_root, node.uid, 1) {
            notes.push(format!(
                "uid {} kept retired: pid {pid} still runs as it",
                node.uid
            ));
            continue;
        }
        recycle_one(places, node, ids, owner, notes)
            .with_context(|| format!("recycling uid {}", node.uid))?;
        freed.push(node.uid);
    }
    write_recycled(places.data_dir, ids, &freed, owner)?;
    Ok(freed)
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
        remove_if_owned(data.as_fd(), parent, name, node.uid, notes)?;
    }
    if let Ok(scratch) = open_dir(places.scratch) {
        remove_named_if_owned(scratch.as_fd(), &node.scratch_key, node.uid, notes)?;
    }
    hand_to_engine(data.as_fd(), node.uid, ids, owner, notes)?;
    for root in &places.temp {
        sweep(root, node.uid, notes)?;
    }
    remove_ipc(&places.sysvipc, node.uid, notes);
    Ok(())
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
/// following a link or leaving the filesystem. A multi-link file of that uid is removed rather
/// than handed over, since its other names are out of sight.
fn hand_to_engine(
    data: BorrowedFd,
    uid: u32,
    ids: Ids,
    owner: &mut dyn Chown,
    notes: &mut Vec<String>,
) -> Result<()> {
    let dev = fstat(data)?.st_dev;
    let mut stack = vec![(open_dir_at(data, &cstr(".")?)?, true)];
    while let Some((dir, at_top)) = stack.pop() {
        for entry in names(dir.as_fd())? {
            // A quarantine, the engine's or the host's, stays as it was moved: engine-only 0700.
            if at_top
                && entry
                    .to_bytes()
                    .starts_with(super::migrate::QUARANTINE_PREFIX.as_bytes())
            {
                continue;
            }
            let Some(st) = lstat_at(dir.as_fd(), &entry)? else {
                continue;
            };
            let mine = st.st_uid == uid;
            match kind(&st) {
                libc::S_IFDIR if st.st_dev != dev => {}
                libc::S_IFDIR => {
                    let sub = open_dir_at(dir.as_fd(), &entry)?;
                    if mine {
                        owner.chown(sub.as_fd(), None, ids.engine_uid, ids.engine_gid)?;
                    }
                    stack.push((sub, false));
                }
                libc::S_IFREG if mine && st.st_nlink > 1 => {
                    // SAFETY: valid fd and name; unlink does not follow a link.
                    if unsafe { libc::unlinkat(dir.as_raw_fd(), entry.as_ptr(), 0) } != 0 {
                        return Err(last_os("removing a multi-link file of a retired uid"));
                    }
                    notes.push(format!(
                        "removed {}: a multi-link file of a retired uid",
                        entry.to_string_lossy()
                    ));
                }
                _ if mine => {
                    owner.chown(dir.as_fd(), Some(&entry), ids.engine_uid, ids.engine_gid)?
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Removes the retired uid's top-level entries in a shared temp dir.
fn sweep(root: &Path, uid: u32, notes: &mut Vec<String>) -> Result<()> {
    let dir = match open_dir(root) {
        Ok(d) => d,
        Err(_) => return Ok(()),
    };
    for entry in names(dir.as_fd())? {
        if let Some(st) = lstat_at(dir.as_fd(), &entry)? {
            if st.st_uid == uid {
                remove_tree(dir.as_fd(), &entry)?;
                notes.push(format!(
                    "removed {}/{}",
                    root.display(),
                    entry.to_string_lossy()
                ));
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

fn remove_ipc(sysvipc: &Path, uid: u32, notes: &mut Vec<String>) {
    for (file, kind) in [("shm", Ipc::Shm), ("msg", Ipc::Msg), ("sem", Ipc::Sem)] {
        let Ok(listing) = std::fs::read_to_string(sysvipc.join(file)) else {
            continue;
        };
        for id in ipc_ids(&listing, uid) {
            match remove_ipc_object(kind, id) {
                Ok(()) => notes.push(format!("removed SysV {file} {id} of uid {uid}")),
                Err(e) => notes.push(format!("could not remove SysV {file} {id}: {e}")),
            }
        }
    }
}

/// Replaces `engine-tmp/uid-recycled.json` with the freed uids, as the engine's 0600 file.
fn write_recycled(data_dir: &Path, ids: Ids, freed: &[u32], owner: &mut dyn Chown) -> Result<()> {
    let data = open_dir(data_dir)?;
    let tmp = open_dir_at(data.as_fd(), &cstr(ENGINE_TMP)?).context("opening engine-tmp")?;
    let name = cstr(RECYCLED)?;
    // SAFETY: valid fd and name; unlink does not follow a link.
    if unsafe { libc::unlinkat(tmp.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::NotFound {
            return Err(anyhow::Error::new(e).context("replacing the recycled list"));
        }
    }
    // SAFETY: valid fd and name; O_EXCL with O_NOFOLLOW never opens anything already there.
    let fd = unsafe {
        libc::openat(
            tmp.as_raw_fd(),
            name.as_ptr(),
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
                "paths":["creds/gone","run/gone","ws/gone-ws"]}}]}}"#,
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
            retired_json(me(), me() + 2).replace("ws/gone-ws", "creds/other"),
            r#"{"version":1,"base":0,"nodes":[],"extra":1}"#.into(),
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

        for gone in ["creds/gone", "run/gone", "ws/gone-ws"] {
            assert!(!data.join(gone).exists(), "{gone} is still there");
        }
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
            scratch.join("gone/kept").exists(),
            "scratch is found by scratch_key, never by key"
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
