// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Uid split: stopping a session ends everything under its uid, `setsid`
//! children included, and never the session that replaces it.
//!
//! Needs root: `cargo test -p wheel-engine --test uid_split_stop -- --ignored`.
//! Its own `main` (no libtest), because the supervisor acts as a node by
//! running this same binary.

use std::ffi::OsString;
use std::os::unix::fs::{chown, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wheel_engine::db::{self, board};
use wheel_engine::harness::{
    claude::ClaudeDriver, Harness, HarnessEvent, SpawnSpec, StartupFailure,
};
use wheel_engine::supervisor::{ClearReason, StopReason, Supervisor};
use wheel_engine::Config;
use wheel_kernel::config::{HarnessAuthPolicy, DEFAULT_STARTUP_DEADLINE_SECS};
use wheel_kernel::layout;
use wheel_kernel::spawn::{run_children_in, UidBlock};

const BASE: u32 = 52300;
const NAME: &str = "a_setsid_child_dies_with_its_session_and_the_next_session_lives";

/// Leaves a child outside its process group, records both, and reads until killed.
const STUB: &str = r#"#!/bin/sh
setsid sleep 300 </dev/null >/dev/null 2>&1 &
echo "$TMPDIR" > "$CLAUDE_CONFIG_DIR/tmpdir"
echo "$$ $!" >> "$CLAUDE_CONFIG_DIR/pids"
exec cat >/dev/null
"#;

struct Stub(String);

impl Harness for Stub {
    fn program(&self) -> &str {
        &self.0
    }
    fn argv(&self, _spec: &SpawnSpec) -> Vec<OsString> {
        Vec::new()
    }
    fn env(&self, spec: &SpawnSpec) -> Vec<(String, String)> {
        ClaudeDriver.env(spec)
    }
    fn encode_turn(&self, envelope: &str) -> String {
        Harness::encode_turn(&ClaudeDriver, envelope)
    }
    fn parse_line(&self, line: &str) -> HarnessEvent {
        ClaudeDriver.parse_line(line)
    }
    fn classify_startup_failure(&self, code: Option<i32>, stderr: &str) -> StartupFailure {
        Harness::classify_startup_failure(&ClaudeDriver, code, stderr)
    }
}

fn owned(path: &Path, uid: u32, gid: u32, mode: u32) {
    std::fs::create_dir_all(path).unwrap();
    chown(path, Some(uid), Some(gid)).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .is_ok_and(|s| !s.lines().any(|l| l.starts_with("State:\tZ")))
}

async fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The `(leader, setsid child)` of each session so far.
fn sessions(pids: &Path) -> Vec<[u32; 2]> {
    std::fs::read_to_string(pids)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (a, b) = line.split_once(' ')?;
            Some([a.parse().ok()?, b.parse().ok()?])
        })
        .collect()
}

async fn run(root: PathBuf) {
    let block = UidBlock::new(BASE, 64).unwrap();
    let project = uuid::Uuid::new_v4();
    let data = root.join("data");
    for dir in layout::HOST_DIRS {
        let (uid, gid) = dir.owner.ids(block);
        owned(&data.join(dir.name), uid, gid, dir.mode);
    }
    let scratch = Path::new(layout::SCRATCH_ROOT);
    owned(scratch, 0, 0, layout::SCRATCH_ROOT_MODE);
    let own = scratch.join(&project.simple().to_string()[..12]);
    let (uid, gid) = layout::PROJECT_SCRATCH.owner.ids(block);
    owned(&own, uid, gid, layout::PROJECT_SCRATCH.mode);

    let stub = root.join("stub");
    std::fs::write(&stub, STUB).unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

    let cfg = Arc::new(Config {
        project_id: project,
        engine_secret: "uid-split-stop".into(),
        vault_key: None,
        data_dir: data,
        listen: wheel_board::ListenAddr::parse("tcp://127.0.0.1:7999").unwrap(),
        json_logs: false,
        tool_allow_hosts: Vec::new(),
        startup_deadline_secs: DEFAULT_STARTUP_DEADLINE_SECS,
        harness_auth: HarnessAuthPolicy::default(),
        script_execution: Default::default(),
        ingress_diagnostic_logging: false,
    });
    run_children_in(block).unwrap();

    let conn = db::open(&cfg.db_path()).unwrap();
    let node = wheel_board::Node::new(
        uuid::Uuid::new_v4(),
        "one".parse().unwrap(),
        wheel_board::Position::default(),
        wheel_board::NodeConfig::Agent(wheel_board::AgentConfig::default()),
    );
    board::create(&conn, &node).unwrap();
    let db = Arc::new(Mutex::new(conn));
    let sup = Arc::new(Supervisor::with_harness(
        cfg.clone(),
        db,
        Arc::new(wheel_kernel::events::Bus::new()),
        Arc::new(Stub(stub.display().to_string())),
    ));
    let pids = cfg.creds_dir().join(node.id.to_string()).join("pids");

    sup.start(node.id).await.unwrap();
    until("the first session", || sessions(&pids).len() == 1).await;
    let first = sessions(&pids)[0];
    assert!(first.iter().all(|&p| alive(p)), "{first:?}");

    // The agent and its MCP server keep temporary files where only this node can.
    let tmp = own.join(&node.id.simple().to_string()[..12]).join("tmp");
    let said = std::fs::read_to_string(cfg.creds_dir().join(node.id.to_string()).join("tmpdir"));
    assert_eq!(said.unwrap().trim_end(), tmp.display().to_string());
    let mcp = std::fs::read_to_string(cfg.node_run_dir(node.id).join("mcp.json")).unwrap();
    let mcp: serde_json::Value = serde_json::from_str(&mcp).unwrap();
    assert_eq!(
        mcp["mcpServers"]["wheel"]["env"]["TMPDIR"],
        tmp.display().to_string()
    );
    let held = std::fs::metadata(&tmp).unwrap();
    assert_eq!(held.mode() & 0o777, 0o700);
    assert!(
        held.uid() > BASE + 1 && held.uid() < BASE + 61,
        "{}",
        held.uid()
    );

    sup.clear_context(node.id, ClearReason::User).await.unwrap();
    sup.start(node.id).await.unwrap();
    until("the second session", || sessions(&pids).len() == 2).await;
    let second = sessions(&pids)[1];
    until("the first session to be gone", || {
        !first.iter().any(|&p| alive(p))
    })
    .await;
    // The first session's teardown has its own tasks; give them time to do harm.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(second.iter().all(|&p| alive(p)), "{second:?}");

    sup.stop(node.id, StopReason::User).await.unwrap();
    until("the second session to be gone", || {
        !second.iter().any(|&p| alive(p))
    })
    .await;
    std::fs::remove_dir_all(&own).unwrap();
}

fn main() {
    if let Some(code) = wheel_engine::serve_as_node() {
        std::process::exit(code);
    }
    if !std::env::args().any(|a| a == "--ignored" || a == "--include-ignored") {
        println!("test {NAME} ... ignored, needs root; QA's process-backend job runs it");
        return;
    }
    // SAFETY: takes no arguments and cannot fail.
    assert_eq!(unsafe { libc::geteuid() }, 0, "run as root");
    let root = std::env::temp_dir().join(format!("wheel-stop-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(run(root.clone()));
    std::fs::remove_dir_all(&root).unwrap();
    println!("test {NAME} ... ok");
}
