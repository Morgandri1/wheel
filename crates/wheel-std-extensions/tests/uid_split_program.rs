// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! A script program's child under a uid split keeps its temporary files to the node.
//!
//! Needs root, to own the work root as a node's uid and drop the child to it:
//! `cargo test -p wheel-std-extensions --test uid_split_program -- --ignored`. Its own `main`
//! (no libtest), because the program acts as a node by running this same binary.

use std::os::unix::fs::{chown, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use wheel_core::program::{Program, ProgramInput, ProgramSource};
use wheel_kernel::as_node;
use wheel_kernel::config::{Config, HarnessAuthPolicy, ScriptExec};
use wheel_kernel::db::slots;
use wheel_kernel::spawn::{run_children_in, NodeUid, UidBlock};
use wheel_std_extensions::adapters::program::{CommandProgram, CommandSpec};
use wheel_std_extensions::supervisor::Supervisor;

const BASE: u32 = 56000;
const NAME: &str = "a_program_childs_tmpdir_is_its_run_directory_whatever_the_input_says";
const REFUSAL_NAME: &str =
    "another_nodes_uid_and_an_input_environment_are_refused_before_anything_runs";
const SWEEP_NAME: &str = "nothing_a_run_left_behind_outlives_it_and_another_uids_process_does";

type Db = Arc<Mutex<rusqlite::Connection>>;

fn supervisor(data_dir: PathBuf) -> (Arc<Supervisor>, Db) {
    let cfg = Arc::new(Config {
        project_id: uuid::Uuid::new_v4(),
        engine_secret: "0123456789abcdef".into(),
        vault_key: None,
        data_dir,
        listen: wheel_board::ListenAddr::parse("tcp://127.0.0.1:7999").unwrap(),
        json_logs: false,
        tool_allow_hosts: Vec::new(),
        startup_deadline_secs: wheel_kernel::config::DEFAULT_STARTUP_DEADLINE_SECS,
        harness_auth: HarnessAuthPolicy::default(),
        script_execution: ScriptExec::Isolated,
        ingress_diagnostic_logging: false,
    });
    let db = Arc::new(Mutex::new(wheel_kernel::db::open_memory().unwrap()));
    let events = Arc::new(wheel_kernel::events::Bus::new());
    (Arc::new(Supervisor::new(cfg, db.clone(), events)), db)
}

/// A script node holding slot `slot`, which the slots before it must already fill.
fn node_in_slot(db: &Db, slot: u32) -> uuid::Uuid {
    let node = uuid::Uuid::new_v4();
    let held = slots::slot_for(&db.lock().unwrap(), node, 64).unwrap();
    assert_eq!(held, slot);
    node
}

/// Running: neither gone nor a zombie waiting for its parent.
fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| !stat.contains(") Z "))
}

async fn a_program_childs_tmpdir_is_its_run_directory_whatever_the_input_says() {
    run_children_in(UidBlock::new(BASE, 64).unwrap()).unwrap();
    let node = NodeUid::for_slot(0).unwrap();
    let uid = node.uid().unwrap();

    let work = std::env::temp_dir().join(format!("wheel-program-split-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&work).unwrap();
    chown(&work, Some(uid), Some(uid)).unwrap();
    std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o700)).unwrap();

    let source = ProgramSource::inline(
        "sh",
        "[ \"$TMPDIR\" -ef \"$PWD\" ] && t=own || t=other\necho \"$(id -u) $t\"",
    );
    let (supervisor, db) = supervisor(work.clone());
    let own = node_in_slot(&db, 0);
    let program = CommandProgram::new(
        "sh",
        CommandSpec::new("bash").file("main.sh"),
        source,
        work.clone(),
        node,
    );
    let refused = program.run(ProgramInput::empty()).await.unwrap_err();
    assert!(refused.to_string().contains("script node"), "{refused}");
    let program = program.with_node_runs(supervisor, db, own);
    let mut input = ProgramInput::empty();
    input.env.insert("TMPDIR".into(), serde_json::json!("/tmp"));

    let outcome = program.run(input).await.unwrap();
    assert_eq!(
        outcome.stdout.trim(),
        format!("{uid} own"),
        "{}",
        outcome.stderr
    );
    std::fs::remove_dir_all(&work).unwrap();
}

async fn run_sweep() {
    let node = NodeUid::for_slot(0).unwrap();
    let uid = node.uid().unwrap();
    let other = NodeUid::for_slot(1).unwrap().uid().unwrap();

    let work = std::env::temp_dir().join(format!("wheel-program-sweep-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&work).unwrap();
    chown(&work, Some(uid), Some(uid)).unwrap();
    std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o700)).unwrap();

    let mut bystander = std::process::Command::new("sleep")
        .arg("60")
        .uid(other)
        .gid(other)
        .spawn()
        .unwrap();

    // A session of its own, out of reach of the group kill, holding none of the pipes.
    let source = ProgramSource::inline(
        "sh",
        "setsid sh -c \"trap '' TERM; echo \\$\\$ >pid; exec sleep 60\" \
         </dev/null >/dev/null 2>&1 &\n\
         until [ -s pid ]; do sleep 0.05; done\n\
         cat pid",
    );
    let (supervisor, db) = supervisor(work.clone());
    let own = node_in_slot(&db, 0);
    let program = CommandProgram::new(
        "sh",
        CommandSpec::new("bash").file("main.sh"),
        source,
        work.clone(),
        node,
    )
    .with_node_runs(supervisor, db, own);

    let outcome = program.run(ProgramInput::empty()).await.unwrap();
    let left: u32 = outcome.stdout.trim().parse().expect(&outcome.stderr);
    // SIGKILL is delivered, not waited for.
    for _ in 0..100 {
        if !alive(left) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(!alive(left), "the grandchild outlived its run");
    assert!(alive(bystander.id()), "another uid's process was swept");
    bystander.kill().unwrap();
    bystander.wait().unwrap();
    std::fs::remove_dir_all(&work).unwrap();
}

async fn run_refusals() {
    let node = NodeUid::for_slot(0).unwrap();
    let uid = node.uid().unwrap();

    let work = std::env::temp_dir().join(format!("wheel-program-refuse-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&work).unwrap();
    chown(&work, Some(uid), Some(uid)).unwrap();
    std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Running as the program's uid: a sweep would take it.
    let mut resident = std::process::Command::new("sleep")
        .arg("60")
        .uid(uid)
        .gid(uid)
        .spawn()
        .unwrap();

    let (supervisor, db) = supervisor(work.clone());
    let own = node_in_slot(&db, 0);
    let another = node_in_slot(&db, 1);
    let program = |as_node| {
        CommandProgram::new(
            "sh",
            CommandSpec::new("bash").file("main.sh"),
            ProgramSource::inline("sh", "true"),
            work.clone(),
            node,
        )
        .with_node_runs(supervisor.clone(), db.clone(), as_node)
    };

    for stranger in [another, uuid::Uuid::new_v4()] {
        let refused = program(stranger).run(ProgramInput::empty()).await;
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("not its script node's own"), "{refused}");
    }
    let mut input = ProgramInput::empty();
    input
        .env
        .insert("BASH_ENV".into(), serde_json::json!("/tmp/x"));
    let refused = program(own).run(input).await.unwrap_err().to_string();
    assert!(refused.contains("BASH_ENV"), "{refused}");

    assert!(alive(resident.id()), "a refused run swept the uid");
    assert!(std::fs::read_dir(&work).unwrap().next().is_none());
    resident.kill().unwrap();
    resident.wait().unwrap();
    std::fs::remove_dir_all(&work).unwrap();
}

fn main() {
    let mut args = std::env::args_os().skip(1).peekable();
    if args.next_if(|a| a == as_node::SUBCOMMAND).is_some() {
        std::process::exit(as_node::serve(args));
    }
    if !args.any(|a| a == "--ignored" || a == "--include-ignored") {
        for name in [NAME, SWEEP_NAME, REFUSAL_NAME] {
            println!("test {name} ... ignored, needs root; QA's process-backend job runs it");
        }
        return;
    }
    // SAFETY: takes no arguments and cannot fail.
    assert_eq!(unsafe { libc::geteuid() }, 0, "run as root");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(a_program_childs_tmpdir_is_its_run_directory_whatever_the_input_says());
    println!("test {NAME} ... ok");
    runtime.block_on(run_sweep());
    println!("test {SWEEP_NAME} ... ok");
    runtime.block_on(run_refusals());
    println!("test {REFUSAL_NAME} ... ok");
}
