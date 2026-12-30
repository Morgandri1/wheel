// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

use std::os::unix::fs::{symlink, MetadataExt};
use std::path::PathBuf;

use uuid::Uuid;
use wheel_board::{AgentConfig, Node, NodeConfig, Position};

use super::*;

struct Data(PathBuf);

impl Drop for Data {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn data() -> Data {
    let dir = std::env::temp_dir().join(format!("wheel-migrate-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    Data(dir)
}

fn agent(data: &Data, name: &str) -> Uuid {
    let conn = db::open(&data.0.join("wheel.db")).unwrap();
    let node = Node::new(
        Uuid::new_v4(),
        name.parse().unwrap(),
        Position::default(),
        NodeConfig::Agent(AgentConfig::default()),
    );
    board::create(&conn, &node).unwrap();
    db::tokens::mint(&conn, node.id).unwrap();
    node.id
}

fn block() -> UidBlock {
    UidBlock::new(20000, 64).unwrap()
}

#[test]
fn each_node_is_given_its_own_uid_over_its_own_directories() {
    let data = data();
    let (one, two) = (agent(&data, "one"), agent(&data, "two"));
    for dir in [
        format!("creds/{one}"),
        format!("run/{two}"),
        "ws/one".into(),
    ] {
        std::fs::create_dir_all(data.0.join(dir)).unwrap();
    }
    // Planted before the split: never handed to anyone.
    symlink(&data.0, data.0.join("ws/two")).unwrap();

    let entries = migrate_uids(&data.0, block()).unwrap();
    let uid_of = |path: String| {
        entries
            .iter()
            .find(|entry| entry.path == path)
            .map(|entry| entry.uid)
    };
    assert_eq!(entries.len(), 3, "{entries:?}");
    let first = uid_of(format!("creds/{one}")).unwrap();
    assert_eq!(uid_of("ws/one".into()), Some(first));
    assert_ne!(uid_of(format!("run/{two}")).unwrap(), first);
    assert!(entries.iter().all(|e| (20002..20061).contains(&e.uid)));

    let written = std::fs::metadata(data.0.join(MANIFEST)).unwrap();
    assert_eq!(written.mode() & 0o777, 0o600);
    assert_eq!(migrate_uids(&data.0, block()).unwrap(), entries);
}

#[test]
fn every_node_token_ends_at_migration() {
    let data = data();
    agent(&data, "one");
    migrate_uids(&data.0, block()).unwrap();
    let conn = db::open(&data.0.join("wheel.db")).unwrap();
    let left: i64 = conn
        .query_row("SELECT count(*) FROM node_tokens", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 0);
}

#[test]
fn a_board_with_more_nodes_than_uids_writes_no_manifest() {
    let data = data();
    agent(&data, "one");
    agent(&data, "two");
    // Six ids leave room for one node.
    let refused = migrate_uids(&data.0, UidBlock::new(20000, 6).unwrap());
    let why = format!("{:#}", refused.unwrap_err());
    assert!(why.contains("uid_slots_exhausted"), "{why}");
    assert!(!data.0.join(MANIFEST).exists());
}
