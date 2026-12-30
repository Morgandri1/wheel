// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Which uid slot each node holds (docs/plans/engine-uid-split.md).
//!
//! A slot is a uid, and files and processes can outlive the node that had it.
//! So deleting a node only retires its slot; [`release`] makes it free again,
//! once the host has removed everything that uid still owned.
//!
//! There is no foreign key to `nodes`: a retired slot has to outlive its node.

use rusqlite::{params, Connection, OptionalExtension};
use uuid::Uuid;
use wheel_board::Timestamp;

#[derive(Debug, thiserror::Error)]
pub enum SlotError {
    #[error("uid_slots_exhausted: all {cap} of this project's uid slots are taken")]
    Exhausted { cap: u32 },
    #[error("the node_slots table holds something that is not a slot: {0}")]
    Corrupt(String),
    #[error(transparent)]
    Db(#[from] rusqlite::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    pub slot: u32,
    pub node: Uuid,
    pub retired: bool,
}

/// The slot `node` holds, allocating the lowest free one below `cap` if it has
/// none. A full table is an error: two nodes are never given one slot.
///
/// Pass the number [`crate::spawn::UidBlock::slots`] gives.
pub fn slot_for(conn: &Connection, node: Uuid, cap: u32) -> Result<u32, SlotError> {
    let held: Option<i64> = conn
        .query_row(
            "SELECT slot FROM node_slots WHERE node_id = ?1 AND retired_at IS NULL",
            params![node.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(slot) = held {
        return u32::try_from(slot)
            .ok()
            .filter(|s| *s < cap)
            .ok_or_else(|| SlotError::Corrupt(format!("slot {slot} of {cap}")));
    }
    let taken: Vec<u32> = all(conn)?.iter().map(|s| s.slot).collect();
    let slot = (0..cap)
        .find(|s| !taken.contains(s))
        .ok_or(SlotError::Exhausted { cap })?;
    conn.execute(
        "INSERT INTO node_slots (slot, node_id) VALUES (?1, ?2)",
        params![slot, node.to_string()],
    )?;
    Ok(slot)
}

/// Stop `node` using its slot, without freeing it. Safe to repeat.
pub fn retire(conn: &Connection, node: Uuid) -> Result<(), SlotError> {
    conn.execute(
        "UPDATE node_slots SET retired_at = ?2 WHERE node_id = ?1 AND retired_at IS NULL",
        params![node.to_string(), Timestamp::now().to_rfc3339()],
    )?;
    Ok(())
}

/// Free a retired slot. Returns whether it was one: an active slot is never
/// freed. Only for after its uid owns nothing and runs nothing.
pub fn release(conn: &Connection, slot: u32) -> Result<bool, SlotError> {
    let freed = conn.execute(
        "DELETE FROM node_slots WHERE slot = ?1 AND retired_at IS NOT NULL",
        params![slot],
    )?;
    Ok(freed > 0)
}

/// Every slot that is taken, retired ones included, in slot order.
pub fn all(conn: &Connection) -> Result<Vec<Slot>, SlotError> {
    let mut statement =
        conn.prepare("SELECT slot, node_id, retired_at IS NOT NULL FROM node_slots ORDER BY slot")?;
    let rows = statement
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|(slot, node, retired)| {
            let corrupt = || SlotError::Corrupt(format!("slot {slot} of node {node:?}"));
            Ok(Slot {
                slot: u32::try_from(slot).map_err(|_| corrupt())?,
                node: node.parse().map_err(|_| corrupt())?,
                retired,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[test]
    fn a_node_keeps_its_slot_and_no_two_share_one() {
        let conn = db::open_memory().unwrap();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        assert_eq!(slot_for(&conn, a, 2).unwrap(), 0);
        assert_eq!(slot_for(&conn, b, 2).unwrap(), 1);
        assert_eq!(slot_for(&conn, a, 2).unwrap(), 0);
        let full = slot_for(&conn, Uuid::new_v4(), 2).unwrap_err();
        assert!(matches!(full, SlotError::Exhausted { cap: 2 }), "{full}");
        assert!(full.to_string().contains("uid_slots_exhausted"));
        // A cap below what is held is not quietly honoured.
        assert!(matches!(slot_for(&conn, b, 1), Err(SlotError::Corrupt(_))));
    }

    #[test]
    fn a_retired_slot_is_not_reused_until_it_is_released() {
        let conn = db::open_memory().unwrap();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        assert_eq!(slot_for(&conn, a, 3).unwrap(), 0);
        assert!(!release(&conn, 0).unwrap(), "an active slot was freed");
        retire(&conn, a).unwrap();
        retire(&conn, a).unwrap();
        assert_eq!(slot_for(&conn, b, 3).unwrap(), 1);
        // The same id again is a new node: its old uid's files are still there.
        assert_eq!(slot_for(&conn, a, 3).unwrap(), 2);
        let retired: Vec<u32> = all(&conn)
            .unwrap()
            .iter()
            .filter(|s| s.retired)
            .map(|s| s.slot)
            .collect();
        assert_eq!(retired, [0]);
        assert!(release(&conn, 0).unwrap());
        assert_eq!(slot_for(&conn, Uuid::new_v4(), 3).unwrap(), 0);
    }

    #[test]
    fn deleting_a_node_retires_its_slot() {
        let conn = db::open_memory().unwrap();
        let node = wheel_board::Node::new(
            Uuid::new_v4(),
            "gone".parse().unwrap(),
            wheel_board::Position::default(),
            wheel_board::NodeConfig::Vault(wheel_board::VaultConfig { keys: vec![] }),
        );
        db::board::create(&conn, &node).unwrap();
        slot_for(&conn, node.id, 3).unwrap();
        db::board::delete(&conn, node.id).unwrap();
        assert_eq!(
            all(&conn).unwrap(),
            [Slot {
                slot: 0,
                node: node.id,
                retired: true
            }]
        );
    }
}
