// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Finding 070: a node can squat a name in the project's scratch before another
//! node has it, but cannot take over one that node already holds.
//!
//! Needs root: `cargo test -p wheel-engine --test uid_split_scratch -- --ignored`.
//! Alone in its own binary because the uid block is set once per process.

use std::os::unix::fs::{chown, PermissionsExt};
use std::path::Path;

use wheel_kernel::spawn::{child_command, run_children_in, NodeUid, UidBlock};

const BASE: u32 = 52100;

/// Make `mine`, then report the errno of moving it over `theirs`.
const TAKE: &str = r#"
import os, sys
mine, theirs = sys.argv[1:]
os.mkdir(mine)
try:
    os.rename(mine, theirs)
except OSError as e:
    sys.exit(e.errno)
"#;

async fn python(node: NodeUid, script: &str, args: &[&Path]) -> std::process::Output {
    child_command("python3", node, Path::new("/"))
        .args(["-I", "-c", script])
        .args(args)
        .output()
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "needs root; QA's process-backend job runs it"]
async fn a_node_cannot_move_its_scratch_over_another_nodes() {
    // SAFETY: takes no arguments and cannot fail.
    assert_eq!(unsafe { libc::geteuid() }, 0, "run as root");
    run_children_in(UidBlock::new(BASE, 64).unwrap()).unwrap();

    let project = std::env::temp_dir().join(format!("wheel-scratch-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&project).unwrap();
    // As the host leaves S/<P>.
    chown(&project, Some(BASE), Some(BASE + 1)).unwrap();
    std::fs::set_permissions(&project, std::fs::Permissions::from_mode(0o1730)).unwrap();

    let (a, b) = (NodeUid::for_slot(0).unwrap(), NodeUid::for_slot(1).unwrap());
    let held = project.join("b");
    let made = python(b, "import os, sys; os.mkdir(sys.argv[1])", &[&held]).await;
    assert!(made.status.success(), "{made:?}");

    let out = python(a, TAKE, &[&project.join("a"), &held]).await;
    assert_eq!(out.status.code(), Some(libc::EPERM), "{out:?}");

    std::fs::remove_dir_all(&project).unwrap();
}
