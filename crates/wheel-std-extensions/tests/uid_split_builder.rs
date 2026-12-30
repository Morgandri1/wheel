// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! SEC-uid-split-builder-run-dir: a Builder turn starts only when the data dir and
//! `builder-run/` are exactly as the host's root step makes them.
//!
//! Needs root, to own directories as other uids and drop the child to one:
//! `cargo test -p wheel-std-extensions --test uid_split_builder -- --ignored`. Its own `main`
//! (no libtest), because the Builder acts as its uid by running this same binary.

use std::os::unix::fs::{chown, symlink, PermissionsExt};
use std::path::{Path, PathBuf};

use wheel_board::CredentialKind;
use wheel_kernel::as_node;
use wheel_kernel::config::{Config, HarnessAuthPolicy, DEFAULT_STARTUP_DEADLINE_SECS};
use wheel_kernel::layout::LayoutError;
use wheel_kernel::spawn::{run_children_in, UidBlock};
use wheel_std_extensions::builder::{
    spawn_turn, Builder, ResolvedCredential, DEFAULT_TIMEOUT, RUN_DIR,
};

const BASE: u32 = 54000;
const BUILDER_UID: u32 = BASE + 63;
const NODE_UID: u32 = BASE + 2;
const AGENT_GID: u32 = BASE + 1;
const OTHER_BUILDER_UID: u32 = BASE + 64 + 63;

struct Project {
    root: PathBuf,
    data: PathBuf,
    runs: PathBuf,
    ran: PathBuf,
}

impl Project {
    /// As the host leaves it, with a fake Builder program that leaves a mark and answers with the
    /// uid it runs as.
    fn new() -> Self {
        // SAFETY: takes no arguments and cannot fail.
        assert_eq!(unsafe { libc::geteuid() }, 0, "run as root");
        run_children_in(UidBlock::new(BASE, 64).unwrap()).unwrap();

        let root =
            std::env::temp_dir().join(format!("wheel-builder-split-{}", uuid::Uuid::new_v4()));
        let data = root.join("data");
        let marks = root.join("marks");
        for dir in [&root, &data, &marks] {
            std::fs::create_dir(dir).unwrap();
        }
        set(&root, 0, 0, 0o755);
        set(&data, BASE, BASE, 0o711);
        set(&marks, 0, 0, 0o777);

        let ran = marks.join("ran");
        let program = root.join("fake-claude");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\necho ran > '{}'\ncat >/dev/null\n[ \"$TMPDIR\" -ef \"$PWD\" ] && t=own || t=other\n\
                 printf '{{\"type\":\"result\",\"is_error\":false,\"result\":\"uid=%s tmpdir=%s\"}}\\n' \"$(id -u)\" \"$t\"\n",
                ran.display()
            ),
        )
        .unwrap();
        set(&program, 0, 0, 0o755);

        let runs = data.join(RUN_DIR);
        Self {
            root,
            data,
            runs,
            ran,
        }
    }

    fn runs_dir(&self, uid: u32, gid: u32, mode: u32) {
        std::fs::create_dir(&self.runs).unwrap();
        set(&self.runs, uid, gid, mode);
    }

    async fn turn(&self) -> anyhow::Result<String> {
        let cfg = Config {
            project_id: uuid::Uuid::new_v4(),
            engine_secret: "0123456789abcdef".into(),
            vault_key: None,
            data_dir: self.data.clone(),
            listen: wheel_board::ListenAddr::parse("tcp://127.0.0.1:7999").unwrap(),
            json_logs: false,
            tool_allow_hosts: Vec::new(),
            startup_deadline_secs: DEFAULT_STARTUP_DEADLINE_SECS,
            harness_auth: HarnessAuthPolicy::default(),
            script_execution: Default::default(),
            ingress_diagnostic_logging: false,
        };
        let program = self.root.join("fake-claude");
        let builder = Builder::with_program(program.to_str().unwrap(), DEFAULT_TIMEOUT);
        let credential = ResolvedCredential {
            var: "ANTHROPIC_API_KEY",
            value: "sk-ant-api03-key".into(),
            kind: CredentialKind::ApiKey,
        };
        let permit = builder.try_begin().unwrap();
        let mut frames = spawn_turn(&builder, &cfg, permit, credential, "hello".into()).await?;
        Ok(frames.recv().await.expect("one frame"))
    }

    /// The turn is refused by the layout check, and nothing was started.
    async fn refusal(&self) -> LayoutError {
        let err = self.turn().await.expect_err("the turn started");
        assert!(!self.ran.exists(), "a child was spawned: {err:#}");
        err.downcast::<LayoutError>()
            .unwrap_or_else(|e| panic!("not a layout error: {e:#}"))
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Owner first: `chown` may clear mode bits.
fn set(path: &Path, uid: u32, gid: u32, mode: u32) {
    chown(path, Some(uid), Some(gid)).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

async fn the_host_made_directory_passes_and_the_turn_runs_as_the_builder() {
    let p = Project::new();
    p.runs_dir(BUILDER_UID, BUILDER_UID, 0o700);

    let frame = p.turn().await.unwrap();
    assert!(frame.starts_with("event: done"), "{frame}");
    assert!(
        frame.contains(&format!("uid={BUILDER_UID} tmpdir=own")),
        "{frame}"
    );
    assert!(p.ran.exists());
}

async fn a_run_directory_owned_by_the_engine_or_a_node_is_refused() {
    for owner in [BASE, NODE_UID] {
        let p = Project::new();
        p.runs_dir(owner, BUILDER_UID, 0o700);
        match p.refusal().await {
            LayoutError::WrongOwner { path, want, got } => {
                assert_eq!((path, want, got), (p.runs.clone(), BUILDER_UID, owner));
            }
            other => panic!("{owner}: {other}"),
        }
    }
}

async fn another_projects_run_directory_is_refused() {
    let p = Project::new();
    p.runs_dir(OTHER_BUILDER_UID, OTHER_BUILDER_UID, 0o700);
    assert!(matches!(
        p.refusal().await,
        LayoutError::WrongOwner { got, .. } if got == OTHER_BUILDER_UID
    ));
}

async fn a_run_directory_in_the_wrong_group_is_refused() {
    let p = Project::new();
    p.runs_dir(BUILDER_UID, AGENT_GID, 0o700);
    assert!(matches!(
        p.refusal().await,
        LayoutError::WrongGroup { got, .. } if got == AGENT_GID
    ));
}

async fn a_run_directory_others_can_enter_is_refused() {
    for mode in [0o750, 0o701] {
        let p = Project::new();
        p.runs_dir(BUILDER_UID, BUILDER_UID, mode);
        assert!(matches!(
            p.refusal().await,
            LayoutError::WrongMode { got, .. } if got == mode
        ));
    }
}

async fn a_link_to_a_good_directory_is_refused_and_not_followed() {
    let p = Project::new();
    let elsewhere = p.root.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    set(&elsewhere, BUILDER_UID, BUILDER_UID, 0o700);
    symlink(&elsewhere, &p.runs).unwrap();

    assert!(matches!(
        p.refusal().await,
        LayoutError::Symlink { path } if path == p.runs
    ));
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
}

async fn a_file_in_its_place_is_refused() {
    let p = Project::new();
    std::fs::write(&p.runs, "").unwrap();
    set(&p.runs, BUILDER_UID, BUILDER_UID, 0o700);
    assert!(matches!(p.refusal().await, LayoutError::NotADir { .. }));
}

async fn a_bad_data_directory_is_reported_before_the_run_directory() {
    let p = Project::new();
    p.runs_dir(BASE, BASE, 0o777);
    set(&p.data, BASE, BASE, 0o777);
    assert!(matches!(
        p.refusal().await,
        LayoutError::WrongMode { path, .. } if path == p.data
    ));
}

macro_rules! cases {
    ($($case:ident),* $(,)?) => {
        const NAMES: &[&str] = &[$(stringify!($case)),*];

        async fn run() {
            $(
                $case().await;
                println!("test {} ... ok", stringify!($case));
            )*
        }
    };
}

cases!(
    the_host_made_directory_passes_and_the_turn_runs_as_the_builder,
    a_run_directory_owned_by_the_engine_or_a_node_is_refused,
    another_projects_run_directory_is_refused,
    a_run_directory_in_the_wrong_group_is_refused,
    a_run_directory_others_can_enter_is_refused,
    a_link_to_a_good_directory_is_refused_and_not_followed,
    a_file_in_its_place_is_refused,
    a_bad_data_directory_is_reported_before_the_run_directory,
);

fn main() {
    let mut args = std::env::args_os().skip(1).peekable();
    if args.next_if(|a| a == as_node::SUBCOMMAND).is_some() {
        std::process::exit(as_node::serve(args));
    }
    if !args.any(|a| a == "--ignored" || a == "--include-ignored") {
        for name in NAMES {
            println!("test {name} ... ignored, needs root; QA's process-backend job runs it");
        }
        return;
    }
    tokio::runtime::Runtime::new().unwrap().block_on(run());
}
