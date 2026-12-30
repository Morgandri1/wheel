// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Finding 070: a node cannot write itself a capability.
//!
//! Needs root, to own the database as one uid and drop a child to another:
//! `cargo test -p wheel-engine --test uid_split_forge -- --ignored`. Alone in
//! its own binary because the uid block is set once per process.

use std::os::unix::fs::{chown, PermissionsExt};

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

fn mode(path: &std::path::Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[tokio::test]
#[ignore = "needs root; QA's process-backend job runs it"]
async fn a_node_cannot_write_a_token_or_a_wire_into_the_database() {
    // SAFETY: takes no arguments and cannot fail.
    assert_eq!(unsafe { libc::geteuid() }, 0, "run as root");
    run_children_in(UidBlock::new(BASE, 64).unwrap()).unwrap();

    let data = std::env::temp_dir().join(format!("wheel-forge-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&data).unwrap();
    let db = data.join("wheel.db");
    let conn = wheel_kernel::db::open(&db).unwrap();
    // As the engine leaves it: traversable, never listable, and closed.
    mode(&data, 0o711);
    chown(&data, Some(BASE), Some(BASE)).unwrap();
    for name in ["wheel.db", "wheel.db-wal", "wheel.db-shm"] {
        let path = data.join(name);
        if path.exists() {
            chown(&path, Some(BASE), Some(BASE)).unwrap();
            mode(&path, 0o600);
        }
    }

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
