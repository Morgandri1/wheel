// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! A script program's child under a uid split keeps its temporary files to the node.
//!
//! Needs root, to own the work root as a node's uid and drop the child to it:
//! `cargo test -p wheel-std-extensions --test uid_split_program -- --ignored`. Its own `main`
//! (no libtest), because the program acts as a node by running this same binary.

use std::os::unix::fs::{chown, PermissionsExt};

use wheel_core::program::{Program, ProgramInput, ProgramSource};
use wheel_kernel::as_node;
use wheel_kernel::spawn::{run_children_in, NodeUid, UidBlock};
use wheel_std_extensions::adapters::program::{CommandProgram, CommandSpec};

const BASE: u32 = 56000;
const NAME: &str = "a_program_childs_tmpdir_is_its_run_directory_whatever_the_input_says";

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
    let program = CommandProgram::new(
        "sh",
        CommandSpec::new("bash").file("main.sh"),
        source,
        work.clone(),
        node,
    );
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

fn main() {
    let mut args = std::env::args_os().skip(1).peekable();
    if args.next_if(|a| a == as_node::SUBCOMMAND).is_some() {
        std::process::exit(as_node::serve(args));
    }
    if !args.any(|a| a == "--ignored" || a == "--include-ignored") {
        println!("test {NAME} ... ignored, needs root; QA's process-backend job runs it");
        return;
    }
    // SAFETY: takes no arguments and cannot fail.
    assert_eq!(unsafe { libc::geteuid() }, 0, "run as root");
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(a_program_childs_tmpdir_is_its_run_directory_whatever_the_input_says());
    println!("test {NAME} ... ok");
}
