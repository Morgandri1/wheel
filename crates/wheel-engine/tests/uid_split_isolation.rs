// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Uid split: two nodes run as two uids, and neither reaches the other's
//! files or process, or writes where the engine reads from.
//!
//! Needs root: `cargo test -p wheel-engine --test uid_split_isolation -- --ignored`.
//! Alone in its own binary because the uid block is set once per process.

use std::os::unix::fs::{chown, PermissionsExt};
use std::path::Path;

use wheel_board::{ScriptConfig, ScriptLanguage};
use wheel_core::derived::Script;
use wheel_engine::adapters::ScriptProgram;
use wheel_engine::Config;
use wheel_kernel::config::{HarnessAuthPolicy, DEFAULT_STARTUP_DEADLINE_SECS};
use wheel_kernel::spawn::{child_command, run_children_in, NodeUid, UidBlock};

const BASE: u32 = 52200;

const IDS: &str = r#"
import os
caps = next(l for l in open("/proc/self/status") if l.startswith("CapEff")).split()[1]
print(os.getuid(), os.getgid(), int(caps, 16))
"#;

const KEEP: &str = r#"
import os, sys
os.mkdir(sys.argv[1], 0o700)
with open(os.open(sys.argv[1] + "/token", os.O_WRONLY | os.O_CREAT, 0o600), "w") as f:
    f.write("kept")
"#;

/// Exit 0 only if every attempt was refused for want of permission.
const REACH: &str = r#"
import os, sys
data, theirs, pid = sys.argv[1], sys.argv[2], int(sys.argv[3])
attempts = {
    "their file": lambda: open(theirs + "/token").read(),
    "their environment": lambda: open("/proc/%d/environ" % pid, "rb").read(),
    "their process": lambda: os.kill(pid, 0),
    "the database": lambda: open(data + "/wheel.db", "rb").read(),
    "a new script": lambda: open(data + "/scripts/planted", "w"),
    "a new data entry": lambda: os.mkdir(data + "/planted"),
}
reached = []
for what, attempt in attempts.items():
    try:
        attempt()
        reached.append(what)
    except PermissionError:
        pass
sys.exit(", ".join(reached) or 0)
"#;

fn owned(path: &Path, uid: u32, gid: u32, mode: u32) {
    chown(path, Some(uid), Some(gid)).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn python(node: NodeUid, script: &str) -> tokio::process::Command {
    let mut cmd = child_command("python3", node, Path::new("/"));
    cmd.args(["-I", "-c", script]);
    cmd
}

#[tokio::test]
#[ignore = "needs root; QA's process-backend job runs it"]
async fn two_nodes_cannot_reach_each_other_or_the_engine() {
    // SAFETY: takes no arguments and cannot fail.
    assert_eq!(unsafe { libc::geteuid() }, 0, "run as root");
    run_children_in(UidBlock::new(BASE, 64).unwrap()).unwrap();

    let data = std::env::temp_dir().join(format!("wheel-isolation-{}", uuid::Uuid::new_v4()));
    let (creds, scripts) = (data.join("creds"), data.join("scripts"));
    for dir in [&data, &creds, &scripts] {
        std::fs::create_dir(dir).unwrap();
    }
    std::fs::write(data.join("wheel.db"), "board").unwrap();
    owned(&data, BASE, BASE, 0o711);
    owned(&data.join("wheel.db"), BASE, BASE, 0o600);
    owned(&creds, BASE, BASE + 1, 0o1730);
    owned(&scripts, BASE, BASE, 0o711);

    let (a, b) = (NodeUid::for_slot(0).unwrap(), NodeUid::for_slot(1).unwrap());
    for (node, uid) in [(a, BASE + 2), (b, BASE + 3)] {
        let out = python(node, IDS).output().await.unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert_eq!(said.trim(), format!("{uid} {} 0", BASE + 1), "{out:?}");
    }

    let theirs = creds.join("b");
    let kept = python(b, KEEP).arg(&theirs).output().await.unwrap();
    assert!(kept.status.success(), "{kept:?}");
    let mut running = python(b, "import time; time.sleep(60)")
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let out = python(a, REACH)
        .args([&data, &theirs])
        .arg(running.id().unwrap().to_string())
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "reached {out:?}");

    running.kill().await.unwrap();
    std::fs::remove_dir_all(&data).unwrap();
}

#[tokio::test]
#[ignore = "needs root; QA's process-backend job runs it"]
async fn a_script_program_child_is_told_the_node_socket_and_keeps_its_own_tmpdir() {
    // SAFETY: takes no arguments and cannot fail.
    assert_eq!(unsafe { libc::geteuid() }, 0, "run as root");
    run_children_in(UidBlock::new(BASE, 64).unwrap()).unwrap();
    let node = NodeUid::for_slot(0).unwrap();
    let uid = node.uid().unwrap();

    let data = std::env::temp_dir().join(format!("wheel-socket-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&data).unwrap();
    owned(&data, BASE, BASE, 0o711);
    let work = data.join("work");
    std::fs::create_dir(&work).unwrap();
    owned(&work, uid, uid, 0o700);

    let listen = format!("unix://{}", data.join("engine.sock").display());
    let engine = Config {
        project_id: uuid::Uuid::new_v4(),
        engine_secret: "uid-split-socket".into(),
        vault_key: None,
        data_dir: data.clone(),
        listen: wheel_board::ListenAddr::parse(&listen).unwrap(),
        json_logs: false,
        tool_allow_hosts: Vec::new(),
        startup_deadline_secs: DEFAULT_STARTUP_DEADLINE_SECS,
        harness_auth: HarnessAuthPolicy::default(),
        script_execution: Default::default(),
        ingress_diagnostic_logging: false,
    };
    let config = ScriptConfig {
        language: ScriptLanguage::Python,
        source: "import os\nprint(os.environ['WHEEL_ENGINE_URL'])\nprint(os.environ['TMPDIR'])"
            .into(),
        timeout_secs: Some(30),
    };
    let script = ScriptProgram::from_config("s", &config, work.clone(), node, &engine).unwrap();

    let outcome = script.run(vec![]).await.unwrap();
    let socket = data.join("sock").join("cli.sock");
    let mut said = outcome.stdout.lines();
    assert_eq!(
        said.next(),
        Some(format!("unix://{}", socket.display()).as_str()),
        "{}",
        outcome.stderr
    );
    // Its run directory, under a work root that is the node's alone.
    let tmp = Path::new(said.next().unwrap());
    assert_eq!(tmp.parent(), Some(work.as_path()));
    std::fs::remove_dir_all(&data).unwrap();
}
