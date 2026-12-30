// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The engine's half of freeing a deleted node's uid (plan H6). The engine lists its
//! retired slots; at the next start the host's root step removes what each uid left behind and
//! says which are clean; only then are they given out again.

use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wheel_kernel::db::slots;
use wheel_kernel::layout;
use wheel_kernel::spawn::UidBlock;
use wheel_std_extensions::supervisor::scratch_key;

use crate::migrate::{write_private, NodeEntry};

pub const RETIRED: &str = "uid-retired.json";
pub const RECYCLED: &str = "uid-recycled.json";

/// What is removed with a retired node. Not `ws/` or `repos/`: those hold work, and the host hands
/// whatever it does not remove to the engine.
const DISPOSABLE: [&str; 4] = ["creds", "run", "oauth-staging", "tmp"];

#[derive(Serialize)]
struct Retired {
    version: u32,
    base: u32,
    nodes: Vec<NodeEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recycled {
    version: u32,
    base: u32,
    recycled: Vec<u32>,
}

/// Write the current list of retired slots for the host.
pub fn list_retired(conn: &Connection, data_dir: &Path, block: UidBlock) -> Result<()> {
    list_retired_but(conn, data_dir, block, &[])
}

/// The retired slots, leaving out those in `freeing`.
fn list_retired_but(
    conn: &Connection,
    data_dir: &Path,
    block: UidBlock,
    freeing: &[u32],
) -> Result<()> {
    let nodes = slots::all(conn)?
        .into_iter()
        .filter(|slot| slot.retired && !freeing.contains(&slot.slot))
        .map(|slot| entry(slot.node, block.base() + 2 + slot.slot))
        .collect();
    let retired = Retired {
        version: 1,
        base: block.base(),
        nodes,
    };
    write_private(
        &data_dir.join(layout::ENGINE_TMP.name).join(RETIRED),
        &serde_json::to_vec(&retired)?,
    )
}

fn entry(node: Uuid, uid: u32) -> NodeEntry {
    let key = node.to_string();
    NodeEntry {
        node,
        scratch_key: scratch_key(node),
        uid,
        paths: DISPOSABLE
            .iter()
            .map(|parent| format!("{parent}/{key}"))
            .collect(),
        key,
        repos_inode: None,
    }
}

/// Free the slots the host reports clean, and list what is still retired. Run at boot, before
/// anything is given a slot.
///
/// The list is rewritten before a slot is freed: root removes what a listed uid owns, so the list
/// must never name a uid that a node can be given.
pub fn free_recycled(conn: &Connection, data_dir: &Path, block: UidBlock) -> Result<()> {
    let report = data_dir.join(layout::ENGINE_TMP.name).join(RECYCLED);
    let clean = read_recycled(&report, block)?;
    let freeing: Vec<u32> = clean
        .iter()
        .flatten()
        .filter_map(|uid| uid.checked_sub(block.base() + 2))
        .collect();
    list_retired_but(conn, data_dir, block, &freeing)?;
    for slot in freeing {
        // `release` frees only a retired slot, so a wrong report cannot free a live one.
        slots::release(conn, slot)?;
    }
    if clean.is_some() {
        std::fs::remove_file(&report).context("removing the recycled list")?;
    }
    Ok(())
}

/// The uids the host reports clean, or `None` if it left no report.
fn read_recycled(report: &Path, block: UidBlock) -> Result<Option<Vec<u32>>> {
    let text = match std::fs::read(report) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("reading the recycled uids"),
    };
    let recycled: Recycled = serde_json::from_slice(&text).context("parsing the recycled uids")?;
    anyhow::ensure!(
        recycled.version == 1 && recycled.base == block.base(),
        "the recycled uids are for version {} of block {}",
        recycled.version,
        recycled.base
    );
    Ok(Some(recycled.recycled))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wheel_kernel::db;

    #[test]
    fn a_slot_is_given_out_again_only_once_the_host_has_reported_it_clean() {
        let data = std::env::temp_dir().join(format!("wheel-recycle-{}", Uuid::new_v4()));
        std::fs::create_dir_all(data.join("engine-tmp")).unwrap();
        let conn = db::open(&data.join("wheel.db")).unwrap();
        let block = UidBlock::new(20000, 64).unwrap();
        let (gone, live) = (Uuid::new_v4(), Uuid::new_v4());
        let gone_slot = slots::slot_for(&conn, gone, block.slots()).unwrap();
        let live_slot = slots::slot_for(&conn, live, block.slots()).unwrap();
        slots::retire(&conn, gone).unwrap();

        free_recycled(&conn, &data, block).unwrap();
        let listed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(data.join("engine-tmp").join(RETIRED)).unwrap())
                .unwrap();
        assert_eq!(listed["nodes"].as_array().unwrap().len(), 1);
        assert_eq!(listed["nodes"][0]["uid"], 20002 + gone_slot);
        assert!(!listed.to_string().contains("ws/"), "{listed}");

        let report = serde_json::json!({
            "version": 1,
            "base": 20000,
            "recycled": [20002 + gone_slot, 20002 + live_slot],
        });
        let path = data.join("engine-tmp").join(RECYCLED);
        std::fs::write(&path, report.to_string()).unwrap();
        free_recycled(&conn, &data, block).unwrap();

        let left: Vec<_> = slots::all(&conn).unwrap().iter().map(|s| s.node).collect();
        assert_eq!(left, [live]);
        assert!(!path.exists());
        std::fs::remove_dir_all(&data).unwrap();
    }

    /// Both files, each written by one side and read by the other's own code.
    #[test]
    fn the_hosts_recycle_pass_reads_the_engines_list_and_the_engine_reads_its_report() {
        use crate::host::layout::Ids;
        use crate::host::migrate::Chown;
        use crate::host::recycle;
        use std::ffi::CStr;
        use std::os::fd::BorrowedFd;

        /// Both sides are this test's own uid, so there is nothing to hand over.
        struct Keep;
        impl Chown for Keep {
            fn chown(&mut self, _: BorrowedFd, _: Option<&CStr>, _: u32, _: u32) -> Result<()> {
                Ok(())
            }
        }

        // SAFETY: neither takes arguments or can fail.
        let (me, mine) = unsafe { (libc::geteuid(), libc::getegid()) };
        if me == 0 {
            return; // no block starts at root
        }
        let root = std::env::temp_dir().join(format!("wheel-recycle-{}", Uuid::new_v4()));
        let (data, scratch, proc_root) = (root.join("data"), root.join("s"), root.join("proc"));
        for dir in DISPOSABLE.iter().chain([&layout::ENGINE_TMP.name]) {
            std::fs::create_dir_all(data.join(dir)).unwrap();
        }
        for dir in [&scratch, &proc_root] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let data = data.canonicalize().unwrap();
        let conn = db::open(&data.join("wheel.db")).unwrap();
        let block = UidBlock::new(me, 64).unwrap();
        let gone = Uuid::new_v4();
        let slot = slots::slot_for(&conn, gone, block.slots()).unwrap();
        slots::retire(&conn, gone).unwrap();
        let ids = Ids {
            engine_gid: mine,
            ..Ids::for_block(me)
        };

        list_retired(&conn, &data, block).unwrap();
        let retired = recycle::read(&data, ids).unwrap().expect("a list");
        assert_eq!(retired.nodes[0].node, gone);

        let places = recycle::Places {
            data_dir: &data,
            scratch: &scratch,
            proc_root: &proc_root,
            temp: Vec::new(),
            sysvipc: proc_root.join("sysvipc"),
        };
        let mut notes = Vec::new();
        let freed = recycle::recycle(&places, &retired, ids, &mut Keep, &mut notes).unwrap();
        assert_eq!(freed, [me + 2 + slot], "{notes:?}");

        free_recycled(&conn, &data, block).unwrap();
        assert!(slots::all(&conn).unwrap().is_empty());
        assert!(!data.join(layout::ENGINE_TMP.name).join(RECYCLED).exists());
        assert!(recycle::read(&data, ids)
            .unwrap()
            .expect("a list")
            .nodes
            .is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_crash_between_the_list_and_the_release_never_leaves_a_free_uid_listed() {
        let data = std::env::temp_dir().join(format!("wheel-recycle-{}", Uuid::new_v4()));
        std::fs::create_dir_all(data.join("engine-tmp")).unwrap();
        let conn = db::open(&data.join("wheel.db")).unwrap();
        let block = UidBlock::new(20000, 64).unwrap();
        let gone = Uuid::new_v4();
        let slot = slots::slot_for(&conn, gone, block.slots()).unwrap();
        slots::retire(&conn, gone).unwrap();
        list_retired(&conn, &data, block).unwrap();
        let report = data.join("engine-tmp").join(RECYCLED);
        let clean = serde_json::json!({
            "version": 1,
            "base": 20000,
            "recycled": [20002 + slot],
        });
        std::fs::write(&report, clean.to_string()).unwrap();
        let listed = || {
            let text = std::fs::read(data.join("engine-tmp").join(RETIRED)).unwrap();
            let listed: serde_json::Value = serde_json::from_slice(&text).unwrap();
            listed["nodes"].as_array().unwrap().len()
        };

        // Stops the engine where a crash would: after the list, before the slot is free.
        conn.execute_batch(
            "CREATE TEMP TRIGGER crash BEFORE DELETE ON node_slots
             BEGIN SELECT RAISE(ABORT, 'crash'); END;",
        )
        .unwrap();
        free_recycled(&conn, &data, block).unwrap_err();
        assert_eq!(listed(), 0);
        assert!(slots::all(&conn).unwrap()[0].retired);
        assert!(report.exists());

        conn.execute_batch("DROP TRIGGER crash").unwrap();
        free_recycled(&conn, &data, block).unwrap();
        assert_eq!(listed(), 0);
        assert!(slots::all(&conn).unwrap().is_empty());
        assert!(!report.exists());
        std::fs::remove_dir_all(&data).unwrap();
    }
}
