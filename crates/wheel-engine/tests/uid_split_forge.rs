// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Uid split: a node cannot write itself a capability.
//!
//! Needs root, to own the database as one uid and drop a child to another:
//! `cargo test -p wheel-engine --test uid_split_forge -- --ignored`. Alone in
//! its own binary because the uid block is set once per process.

use std::os::unix::fs::{chown, PermissionsExt};
use std::path::{Path, PathBuf};

use uuid::Uuid;
use wheel_board::{AgentConfig, Node, NodeConfig, Position, VaultConfig};
use wheel_kernel::db::board;
use wheel_kernel::spawn::{child_command, run_children_in, NodeUid, UidBlock};

const BASE: u32 = 52000;

/// Exit 0 only if SQLite itself could be made to write both rows.
const FORGE: &str = r#"
import sqlite3, sys
db = sqlite3.connect(sys.argv[1])
for table in ("node_tokens", "wires"):
    columns = [c[1] for c in db.execute("pragma table_info(%s)" % table)]
    db.execute("insert into %s values (%s)" % (table, ",".join("?" * len(columns))), ["forged"] * len(columns))
db.commit()
"#;

/// The one wire that would hand an agent a vault's values, written as the engine writes it.
const FORGE_WIRE: &str = r#"
import sqlite3, sys
db = sqlite3.connect(sys.argv[1], timeout=10)
db.execute("INSERT INTO wires (from_id, to_id, type, created_at) VALUES (?,?,'read',?)",
           (sys.argv[2], sys.argv[3], "2026-01-01T00:00:00Z"))
db.commit()
"#;

fn mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// The data dir and the database, owned by `uid` and closed to everyone else, as the
/// engine leaves them: traversable, never listable.
fn own(data: &Path, uid: u32) {
    mode(data, 0o711);
    chown(data, Some(uid), Some(uid)).unwrap();
    for name in ["wheel.db", "wheel.db-wal", "wheel.db-shm"] {
        let path = data.join(name);
        if path.exists() {
            chown(&path, Some(uid), Some(uid)).unwrap();
            mode(&path, 0o600);
        }
    }
}

fn scratch() -> (PathBuf, PathBuf) {
    // SAFETY: takes no arguments and cannot fail.
    assert_eq!(unsafe { libc::geteuid() }, 0, "run as root");
    run_children_in(UidBlock::new(BASE, 64).unwrap()).unwrap();
    let data = std::env::temp_dir().join(format!("wheel-forge-{}", Uuid::new_v4()));
    std::fs::create_dir(&data).unwrap();
    let db = data.join("wheel.db");
    (data, db)
}

#[tokio::test]
#[ignore = "needs root; QA's process-backend job runs it"]
async fn a_node_cannot_write_a_token_or_a_wire_into_the_database() {
    let (data, db) = scratch();
    let conn = wheel_kernel::db::open(&db).unwrap();
    own(&data, BASE);

    let node = NodeUid::for_slot(0).unwrap();
    let out = child_command("python3", node, std::path::Path::new("/"))
        .args(["-I", "-c", FORGE])
        .arg(&db)
        .output()
        .await
        .unwrap();
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "a node wrote the database");
    // Refused at the file, not by a mistake in the forging script.
    assert!(why.contains("unable to open database"), "{why}");

    for table in ["node_tokens", "wires"] {
        let rows: i64 = conn
            .query_row(&format!("select count(*) from {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "{table}");
    }
    std::fs::remove_dir_all(&data).unwrap();
}

#[tokio::test]
#[ignore = "needs root; QA's process-backend job runs it"]
async fn a_wire_written_straight_into_the_database_gives_an_agent_nothing() {
    let (data, db) = scratch();
    let conn = wheel_kernel::db::open(&db).unwrap();
    board::ensure_tables(&conn).unwrap();
    let make = |name: &str, config| {
        let node = Node::new(
            Uuid::new_v4(),
            name.parse().unwrap(),
            Position::default(),
            config,
        );
        board::create(&conn, &node).unwrap();
        node.id
    };
    let agent = make("worker", NodeConfig::Agent(AgentConfig::default()));
    let vault = make("store", NodeConfig::Vault(VaultConfig { keys: vec![] }));
    own(&data, BASE);

    let node = NodeUid::for_slot(0).unwrap();
    let forge = || {
        let mut cmd = child_command("python3", node, Path::new("/"));
        cmd.args(["-I", "-c", FORGE_WIRE])
            .arg(&db)
            .args([agent.to_string(), vault.to_string()]);
        cmd
    };
    // What every wire check reads.
    let wired = || {
        let agent = board::get(&conn, agent).unwrap().unwrap();
        agent.wires.iter().any(|wire| wire.to == vault)
    };

    let out = forge().output().await.unwrap();
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "a node wrote the database");
    assert!(why.contains("unable to open database"), "{why}");
    assert!(!wired());

    // The control: the same statement does wire them for whoever can write the file.
    own(&data, node.uid().unwrap());
    let out = forge().output().await.unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(wired());
    std::fs::remove_dir_all(&data).unwrap();
}
