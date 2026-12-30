// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The engine's half of freeing a deleted node's uid (finding 070, H6). The engine lists its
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
    let nodes = slots::all(conn)?
        .into_iter()
        .filter(|slot| slot.retired)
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
    }
}

/// Free the slots the host reports clean, then list what is still retired. Run at boot, before
/// anything is given a slot.
pub fn free_recycled(conn: &Connection, data_dir: &Path, block: UidBlock) -> Result<()> {
    let report = data_dir.join(layout::ENGINE_TMP.name).join(RECYCLED);
    match std::fs::read(&report) {
        Ok(text) => {
            let recycled: Recycled =
                serde_json::from_slice(&text).context("parsing the recycled uids")?;
            anyhow::ensure!(
                recycled.version == 1 && recycled.base == block.base(),
                "the recycled uids are for version {} of block {}",
                recycled.version,
                recycled.base
            );
            for uid in recycled.recycled {
                // `release` frees only a retired slot, so a wrong report cannot free a live one.
                if let Some(slot) = uid.checked_sub(block.base() + 2) {
                    slots::release(conn, slot)?;
                }
            }
            std::fs::remove_file(&report).context("removing the recycled list")?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("reading the recycled uids"),
    }
    list_retired(conn, data_dir, block)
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
}
