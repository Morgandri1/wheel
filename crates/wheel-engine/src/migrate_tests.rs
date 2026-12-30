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
    std::fs::create_dir_all(dir.join("engine-tmp")).unwrap();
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

fn written(data: &Data) -> PathBuf {
    data.0.join("engine-tmp").join(MANIFEST)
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

    let nodes = migrate_uids(&data.0, block()).unwrap();
    let of = |id: Uuid| nodes.iter().find(|n| n.node == id).unwrap();
    assert_eq!(of(one).paths, [format!("creds/{one}"), "ws/one".into()]);
    assert_eq!(of(two).paths, [format!("run/{two}")]);
    assert_ne!(of(one).uid, of(two).uid);
    assert!(nodes.iter().all(|n| (20002..20061).contains(&n.uid)));
    assert_eq!(of(one).key, one.to_string());

    let file = std::fs::metadata(written(&data)).unwrap();
    assert_eq!(file.mode() & 0o777, 0o600);
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(written(&data)).unwrap()).unwrap();
    let mut fields: Vec<_> = json.as_object().unwrap().keys().collect();
    fields.sort();
    assert_eq!(fields, ["base", "nodes", "version"]);
    assert_eq!(migrate_uids(&data.0, block()).unwrap(), nodes);
}

/// No store can be a node's own before the split, so one found there is never claimed.
#[test]
fn a_store_planted_under_a_nodes_id_is_left_out_of_the_manifest() {
    let data = data();
    let victim = agent(&data, "victim");
    let planted = data.0.join("repos").join(victim.to_string()).join("s.git");
    for dir in ["hooks", "objects/info"] {
        std::fs::create_dir_all(planted.join(dir)).unwrap();
    }
    for file in ["hooks/post-checkout", "config", "objects/info/alternates"] {
        std::fs::write(planted.join(file), "planted").unwrap();
    }

    let nodes = migrate_uids(&data.0, block()).unwrap();

    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].paths, Vec::<String>::new());
}

#[test]
fn nodes_whose_scratch_keys_collide_are_refused_and_named() {
    let data = data();
    let conn = db::open(&data.0.join("wheel.db")).unwrap();
    for (name, last) in [("one", 1u128), ("two", 2)] {
        let node = Node::new(
            Uuid::from_u128(0x1234_5678_9abc_4000_8000_0000_0000_0000 | last),
            name.parse().unwrap(),
            Position::default(),
            NodeConfig::Agent(AgentConfig::default()),
        );
        board::create(&conn, &node).unwrap();
    }
    let why = format!("{:#}", migrate_uids(&data.0, block()).unwrap_err());
    assert!(why.contains("scratch_key_collision"), "{why}");
    assert!(why.contains("one") && why.contains("two"), "{why}");
    assert!(!written(&data).exists());
}

#[test]
fn a_second_name_for_the_database_is_left_behind() {
    let data = data();
    let one = agent(&data, "one");
    let (db_path, planted) = (data.0.join("wheel.db"), data.0.join("planted"));
    std::fs::hard_link(&db_path, &planted).unwrap();

    migrate_uids(&data.0, block()).unwrap();

    let kept = std::fs::metadata(&db_path).unwrap();
    assert_eq!((kept.nlink(), kept.mode() & 0o777), (1, 0o600));
    assert_ne!(kept.ino(), std::fs::metadata(&planted).unwrap().ino());
    let conn = db::open(&db_path).unwrap();
    assert!(board::get(&conn, one).unwrap().is_some());
}

#[test]
fn a_linked_database_keeps_the_rows_still_in_its_log() {
    let data = data();
    agent(&data, "one");
    let (db_path, planted) = (data.0.join("wheel.db"), data.0.join("planted"));
    // Held open, as a crashed engine leaves it: nothing has checkpointed the log.
    let held = db::open(&db_path).unwrap();
    held.execute_batch("PRAGMA wal_autocheckpoint=0").unwrap();
    let late = Node::new(
        Uuid::new_v4(),
        "late".parse().unwrap(),
        Position::default(),
        NodeConfig::Agent(AgentConfig::default()),
    );
    board::create(&held, &late).unwrap();
    let log = std::fs::metadata(data.0.join("wheel.db-wal")).unwrap();
    assert!(log.len() > 0);
    std::fs::hard_link(&db_path, &planted).unwrap();
    let old = std::fs::metadata(&db_path).unwrap();
    assert_eq!(other_names(&data.0, &old), [planted]);

    migrate_uids(&data.0, block()).unwrap();

    assert_eq!(std::fs::metadata(&db_path).unwrap().nlink(), 1);
    let left = std::fs::metadata(data.0.join("wheel.db-wal"));
    assert!(left.map_or(true, |now| now.ino() != log.ino()));
    let conn = db::open(&db_path).unwrap();
    assert!(board::get(&conn, late.id).unwrap().is_some());
}

#[test]
fn a_linked_database_file_refuses_the_migration() {
    for name in ["wheel.db-wal", "wheel.db-journal"] {
        let data = data();
        agent(&data, "one");
        let path = data.0.join(name);
        let _ = std::fs::remove_file(&path);
        symlink(data.0.join("elsewhere"), &path).unwrap();
        let why = format!("{:#}", migrate_uids(&data.0, block()).unwrap_err());
        assert!(why.contains("database_untrusted"), "{name}: {why}");
        assert!(!written(&data).exists());
    }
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
    assert!(!written(&data).exists());
    // Nothing was written on the way to refusing: the tokens are still there.
    let conn = db::open(&data.0.join("wheel.db")).unwrap();
    let tokens: i64 = conn
        .query_row("SELECT count(*) FROM node_tokens", [], |r| r.get(0))
        .unwrap();
    assert_eq!(tokens, 2);
}

#[test]
fn a_check_refuses_what_the_run_would_and_writes_nothing() {
    let data = data();
    {
        let conn = db::open(&data.0.join("wheel.db")).unwrap();
        let workspaces = serde_json::json!(
            [{ "path": "src", "git": { "url": "https://example.invalid/r" } }]
        );
        let config = AgentConfig {
            workspaces: serde_json::from_value(workspaces).unwrap(),
            ..AgentConfig::default()
        };
        let node = Node::new(
            Uuid::new_v4(),
            "one".parse().unwrap(),
            Position::default(),
            NodeConfig::Agent(config),
        );
        board::create(&conn, &node).unwrap();
        db::tokens::mint(&conn, node.id).unwrap();
    }

    check_uids(&data.0, block()).unwrap();
    assert_eq!(
        migration_notes(&data.0).unwrap(),
        ["INFO: one: workspace src is fetched anonymously"]
    );
    assert!(!written(&data).exists());
    let conn = db::open(&data.0.join("wheel.db")).unwrap();
    let tokens: i64 = conn
        .query_row("SELECT count(*) FROM node_tokens", [], |r| r.get(0))
        .unwrap();
    assert_eq!(tokens, 1);
    drop(conn);

    std::fs::create_dir(data.0.join("wheel.db-journal")).unwrap();
    let why = check_uids(&data.0, block()).unwrap_err();
    assert!(why.to_string().contains("database_untrusted"), "{why:#}");
}
