// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The engine's half of freeing a deleted node's uid (finding 070, H6). The engine lists its
//! retired slots; at the next start the host's root step removes what each uid left behind and
//! says which are clean; only then are they given out again.

use std::os::unix::fs::MetadataExt;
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

/// The parents that hold one directory per node, named by its id. The host removes these, and the
/// node's workspaces, with a retired node.
const PER_NODE: [&str; 5] = ["creds", "run", "oauth-staging", "tmp", "repos"];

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
        .map(|slot| entry(data_dir, slot.node, block.base() + 2 + slot.slot))
        .collect::<Result<_>>()?;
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

fn entry(data_dir: &Path, node: Uuid, uid: u32) -> Result<NodeEntry> {
    let key = node.to_string();
    let mut paths: Vec<_> = PER_NODE
        .iter()
        .map(|parent| format!("{parent}/{key}"))
        .collect();
    paths.extend(workspaces_of(data_dir, uid)?);
    Ok(NodeEntry {
        node,
        scratch_key: scratch_key(node),
        uid,
        paths,
        key,
    })
}

/// A deleted node's name is gone from the board, so its workspaces are the ones its uid owns.
fn workspaces_of(data_dir: &Path, uid: u32) -> Result<Vec<String>> {
    let entries = match std::fs::read_dir(data_dir.join(layout::WORKSPACES.name)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other.context("listing the workspaces")?,
    };
    let mut owned = Vec::new();
    for entry in entries {
        let entry = entry.context("listing the workspaces")?;
        // Not followed: a link's owner is whoever made it.
        let found = entry.metadata().context("inspecting a workspace")?;
        let name = entry.file_name();
        if let Some(name) = name
            .to_str()
            .filter(|_| found.is_dir() && found.uid() == uid)
        {
            owned.push(format!("{}/{name}", layout::WORKSPACES.name));
        }
    }
    owned.sort();
    Ok(owned)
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
        let paths = listed["nodes"][0]["paths"].to_string();
        assert!(paths.contains(&format!("repos/{gone}")), "{paths}");
        assert!(!paths.contains("ws/"), "{paths}");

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

    #[test]
    fn a_retired_nodes_workspaces_are_the_directories_its_uid_owns() {
        let data = std::env::temp_dir().join(format!("wheel-recycle-ws-{}", Uuid::new_v4()));
        std::fs::create_dir_all(data.join("ws/mine")).unwrap();
        std::fs::write(data.join("ws/a-file"), "").unwrap();
        std::os::unix::fs::symlink(&data, data.join("ws/a-link")).unwrap();
        let me = std::fs::metadata(&data).unwrap().uid();

        assert_eq!(workspaces_of(&data, me).unwrap(), ["ws/mine"]);
        assert!(workspaces_of(&data, me + 1).unwrap().is_empty());
        std::fs::remove_dir_all(&data).unwrap();
    }
}
