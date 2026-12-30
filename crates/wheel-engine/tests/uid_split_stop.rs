// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Uid split: stopping a session ends everything under its uid, `setsid`
//! children included, and never the session that replaces it. And every kind of
//! child the engine starts is given temporary files of its node's own. And the
//! disk cap trims a node's build output as that node, and no other's.
//!
//! Needs root: `cargo test -p wheel-engine --test uid_split_stop -- --ignored`.
//! Its own `main` (no libtest), because the supervisor acts as a node by
//! running this same binary.

use std::ffi::OsString;
use std::os::unix::fs::{chown, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Path as UrlPath, State};
use wheel_core::derived::Script;
use wheel_engine::adapters::{AddressOnlyListener, EngineComponents, ScriptProgram};
use wheel_engine::api::{script_routes, AppState};
use wheel_engine::db::{self, board};
use wheel_engine::harness::{
    claude::ClaudeDriver, Harness, HarnessEvent, SpawnSpec, StartupFailure,
};
use wheel_engine::supervisor::{ClearReason, StopReason, Supervisor};
use wheel_engine::Config;
use wheel_kernel::config::{HarnessAuthPolicy, DEFAULT_STARTUP_DEADLINE_SECS};
use wheel_kernel::layout;
use wheel_kernel::spawn::{child_command, run_children_in, NodeUid, UidBlock};

const BASE: u32 = 52300;
const FETCH_UID: u32 = BASE + 61;
/// Small enough for the test to go over, and far more than a session leaves.
const NODE_CAP: u64 = 4 << 20;
const NAME: &str = "a_setsid_child_dies_with_its_session_and_the_next_session_lives";

/// Leaves a child outside its process group, records both, and reads until killed.
const STUB: &str = r#"#!/bin/sh
setsid sleep 300 </dev/null >/dev/null 2>&1 &
echo "$TMPDIR" > "$CLAUDE_CONFIG_DIR/tmpdir"
# A process of the harness's own, which is what an MCP server is.
sh -c 'printf "%s\n%s\n" "$TMPDIR" "$WHEEL_ENGINE_URL"' > "$CLAUDE_CONFIG_DIR/mcp-env"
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

/// Stands in for git on the engine's `PATH`: records who ran it and where its temporary files
/// go, and answers for the remote, which no test reaches.
fn shim_git(root: &Path) {
    let real = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("git"))
        .find(|git| git.is_file())
        .expect("git is installed");
    let log = root.join("git.log");
    std::fs::write(&log, "").unwrap();
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o666)).unwrap();
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let shim = bin.join("git");
    let script = format!(
        "#!/bin/sh\nprintf '%s|%s|%s\\n' \"$(id -u)\" \"$TMPDIR\" \"$*\" >> '{}'\n\
         case \" $* \" in *' fetch '*|*' ls-remote '*) exit 0 ;; esac\n\
         exec '{}' \"$@\"\n",
        log.display(),
        real.display()
    );
    std::fs::write(&shim, script).unwrap();
    for path in [&bin, &shim] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut path = OsString::from(bin);
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap());
    std::env::set_var("PATH", path);
}

/// The `(uid, TMPDIR)` of each git run so far.
fn git_log(root: &Path) -> Vec<(u32, PathBuf)> {
    std::fs::read_to_string(root.join("git.log"))
        .unwrap()
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, '|');
            Some((fields.next()?.parse().ok()?, fields.next()?.into()))
        })
        .collect()
}

/// Both inherit from the one child the engine starts; the MCP config names it again.
fn the_agent_and_its_mcp_child_get_the_nodes_tmpdir(cfg: &Config, node: uuid::Uuid, tmp: &Path) {
    let creds = cfg.creds_dir().join(node.to_string());
    let socket = format!("unix://{}", cfg.data_dir.join("sock/cli.sock").display());
    let said = |file: &str| std::fs::read_to_string(creds.join(file)).unwrap();
    assert_eq!(said("tmpdir").trim_end(), tmp.display().to_string());
    assert_eq!(said("mcp-env"), format!("{}\n{socket}\n", tmp.display()));

    let mcp = std::fs::read_to_string(cfg.node_run_dir(node).join("mcp.json")).unwrap();
    let mcp: serde_json::Value = serde_json::from_str(&mcp).unwrap();
    let env = &mcp["mcpServers"]["wheel"]["env"];
    assert_eq!(env["TMPDIR"], tmp.display().to_string());
    assert_eq!(env["WHEEL_ENGINE_URL"], socket);

    let held = std::fs::metadata(tmp).unwrap();
    assert_eq!(held.mode() & 0o777, 0o700);
    assert!(
        held.uid() > BASE + 1 && held.uid() < FETCH_UID,
        "{}",
        held.uid()
    );
}

fn a_mirror_fetch_childs_tmpdir_is_the_fetch_uids_own(cfg: &Config, runs: &[(u32, PathBuf)]) {
    let fetch: Vec<_> = runs.iter().filter(|(uid, _)| *uid == FETCH_UID).collect();
    assert!(!fetch.is_empty(), "no fetch ran: {runs:?}");
    let under = cfg.data_dir.join(layout::FETCH_RUN.name);
    for (_, tmp) in fetch {
        assert!(tmp.starts_with(&under) && tmp.ends_with("tmp"), "{tmp:?}");
    }
}

fn a_workspace_git_childs_tmpdir_is_the_nodes_own(
    cfg: &Config,
    node: uuid::Uuid,
    runs: &[(u32, PathBuf)],
) {
    let theirs: Vec<_> = runs.iter().filter(|(uid, _)| *uid != FETCH_UID).collect();
    assert!(!theirs.is_empty(), "no workspace git ran: {runs:?}");
    for (uid, tmp) in theirs {
        assert!(*uid > BASE + 1 && *uid < FETCH_UID, "{uid}");
        assert_eq!(*tmp, cfg.node_run_dir(node));
    }
}

fn state(
    cfg: &Arc<Config>,
    db: &Arc<Mutex<rusqlite::Connection>>,
    events: &Arc<wheel_kernel::events::Bus>,
    sup: &Arc<Supervisor>,
) -> AppState {
    let listener = AddressOnlyListener::new(wheel_core::Address::new("test", "engine"));
    AppState {
        cfg: cfg.clone(),
        supervisor: sup.clone(),
        db: db.clone(),
        events: events.clone(),
        ingress_rate: Arc::new(Default::default()),
        logins: sup.logins(),
        builder: Arc::new(Default::default()),
        update: None,
        components: Arc::new(EngineComponents::new(
            db.clone(),
            cfg,
            None,
            Arc::new(listener),
        )),
    }
}

async fn a_script_runs_tmpdir_is_its_own(state: AppState) {
    let script = wheel_board::Node::new(
        uuid::Uuid::new_v4(),
        "job".parse().unwrap(),
        wheel_board::Position::default(),
        wheel_board::NodeConfig::Script(script_config()),
    );
    board::create(&state.db.lock().unwrap(), &script).unwrap();
    let own = state.cfg.data_dir.join("tmp").join(script.id.to_string());

    let out = script_routes::run(State(state), UrlPath(script.id), None)
        .await
        .unwrap()
        .0;
    assert_eq!(out["exit_code"], 0, "{out}");
    let said = Path::new(out["stdout"].as_str().unwrap().trim_end());
    assert_eq!(said.parent(), Some(own.as_path()), "{out}");
}

fn script_config() -> wheel_board::ScriptConfig {
    wheel_board::ScriptConfig {
        language: wheel_board::ScriptLanguage::Python,
        source: "import os\nprint(os.environ['TMPDIR'])".into(),
        timeout_secs: Some(30),
    }
}

async fn a_script_program_childs_tmpdir_is_its_run_directory(cfg: &Config, root: &Path) {
    let node = NodeUid::for_slot(9).unwrap();
    let uid = node.uid().unwrap();
    let work = root.join("work");
    owned(&work, uid, uid, 0o700);

    let script =
        ScriptProgram::from_config("s", &script_config(), work.clone(), node, cfg).unwrap();
    let out = script.run(vec![]).await.unwrap();
    let said = Path::new(out.stdout.trim_end());
    assert_eq!(said.parent(), Some(work.as_path()), "{}", out.stderr);
}

fn uid_of(db: &Mutex<rusqlite::Connection>, node: uuid::Uuid) -> NodeUid {
    let slots = wheel_kernel::db::slots::all(&db.lock().unwrap()).unwrap();
    let held = slots.iter().find(|held| held.node == node).unwrap();
    NodeUid::for_slot(held.slot).unwrap()
}

/// Try to make a file of twice the cap as `node`.
async fn fill(node: NodeUid, file: &Path) -> std::process::Output {
    let size = (NODE_CAP * 2).to_string();
    child_command("python3", node, Path::new("/"))
        .args([
            "-I",
            "-c",
            "import sys; open(sys.argv[1], 'wb').write(b'x' * int(sys.argv[2]))",
        ])
        .arg(file)
        .arg(size)
        .output()
        .await
        .unwrap()
}

/// Both nodes end up over their cap; only the one that starts is trimmed.
async fn a_start_trims_its_own_build_output_and_no_one_elses(
    sup: &Arc<Supervisor>,
    db: &Mutex<rusqlite::Connection>,
    project_scratch: &Path,
    a: uuid::Uuid,
) {
    let other = wheel_board::Node::new(
        uuid::Uuid::new_v4(),
        "two".parse().unwrap(),
        wheel_board::Position::default(),
        wheel_board::NodeConfig::Agent(wheel_board::AgentConfig::default()),
    );
    board::create(&db.lock().unwrap(), &other).unwrap();
    let b = other.id;
    // Its first start makes its directories.
    sup.start(b).await.unwrap();
    sup.stop(b, StopReason::User).await.unwrap();

    let target = |node: uuid::Uuid| {
        project_scratch
            .join(&node.simple().to_string()[..12])
            .join("target")
    };
    for node in [a, b] {
        let out = fill(uid_of(db, node), &target(node).join("built")).await;
        assert!(out.status.success(), "{out:?}");
    }
    let out = fill(uid_of(db, a), &target(b).join("planted")).await;
    assert!(
        !out.status.success(),
        "one node wrote another's build output"
    );
    assert!(!target(b).join("planted").exists());

    sup.start(b).await.unwrap();
    assert!(!target(b).join("built").exists(), "not trimmed");
    let kept = std::fs::metadata(target(a).join("built")).unwrap();
    assert_eq!(kept.len(), NODE_CAP * 2);
    sup.stop(b, StopReason::User).await.unwrap();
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
        listen: wheel_board::ListenAddr::parse(&format!(
            "unix://{}",
            root.join("engine.sock").display()
        ))
        .unwrap(),
        json_logs: false,
        tool_allow_hosts: Vec::new(),
        startup_deadline_secs: DEFAULT_STARTUP_DEADLINE_SECS,
        harness_auth: HarnessAuthPolicy::default(),
        script_execution: wheel_engine::config::ScriptExec::Isolated,
        ingress_diagnostic_logging: false,
    });
    run_children_in(block).unwrap();

    let conn = db::open(&cfg.db_path()).unwrap();
    let node = wheel_board::Node::new(
        uuid::Uuid::new_v4(),
        "one".parse().unwrap(),
        wheel_board::Position::default(),
        wheel_board::NodeConfig::Agent(wheel_board::AgentConfig {
            // Public, so the address check passes; the shim answers for it.
            workspaces: vec![serde_json::from_value(serde_json::json!(
                { "path": "src", "git": { "url": "https://example.com/o/r.git" } }
            ))
            .unwrap()],
            ..Default::default()
        }),
    );
    board::create(&conn, &node).unwrap();
    let db = Arc::new(Mutex::new(conn));
    let events = Arc::new(wheel_kernel::events::Bus::new());
    let sup = Arc::new(Supervisor::with_harness(
        cfg.clone(),
        db.clone(),
        events.clone(),
        Arc::new(Stub(stub.display().to_string())),
    ));
    let pids = cfg.creds_dir().join(node.id.to_string()).join("pids");

    sup.start(node.id).await.unwrap();
    until("the first session", || sessions(&pids).len() == 1).await;
    let first = sessions(&pids)[0];
    assert!(first.iter().all(|&p| alive(p)), "{first:?}");

    let tmp = own.join(&node.id.simple().to_string()[..12]).join("tmp");
    the_agent_and_its_mcp_child_get_the_nodes_tmpdir(&cfg, node.id, &tmp);
    a_mirror_fetch_childs_tmpdir_is_the_fetch_uids_own(&cfg, &git_log(&root));
    a_workspace_git_childs_tmpdir_is_the_nodes_own(&cfg, node.id, &git_log(&root));
    a_script_runs_tmpdir_is_its_own(state(&cfg, &db, &events, &sup)).await;
    a_script_program_childs_tmpdir_is_its_run_directory(&cfg, &root).await;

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
    a_start_trims_its_own_build_output_and_no_one_elses(&sup, &db, &own, node.id).await;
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
    // Before there is a second thread to read the environment.
    shim_git(&root);
    std::env::set_var("WHEEL_SCRATCH_NODE_CAP_BYTES", NODE_CAP.to_string());
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(run(root.clone()));
    std::fs::remove_dir_all(&root).unwrap();
    println!("test {NAME} ... ok");
}
