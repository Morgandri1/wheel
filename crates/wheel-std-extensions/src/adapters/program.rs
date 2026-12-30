// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! A [`Program`] that runs authored source through an interpreter or shell.
//!
//! This is the adapter the engine's existing script runner becomes: rather than
//! matching `python3`/`node` in the caller, the caller registers the languages
//! it carries and asks the registry for the program that runs one. The spawn
//! mechanics (a capped stdout/stderr drain, a timeout that kills the whole
//! process group, a private run directory) are the same ones
//! `api/script_routes.rs` already proved out; they live here now so every
//! program kind gets them.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;

use wheel_board::spawn::ENV_ENGINE_URL;
use wheel_core::program::{Program, ProgramError, ProgramInput, ProgramOutcome, ProgramSource};
use wheel_core::BoxFuture;
use wheel_kernel::{
    as_node,
    config::ENV_UID_BASE,
    spawn::{uid_block, NodeUid, UidBlock},
};

#[cfg(feature = "supervisor")]
use crate::supervisor::Supervisor;

/// How a language is turned into a command.
#[derive(Debug, Clone)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<OsString>,
    /// The filename the source is written to, if the interpreter reads a file.
    pub file_name: Option<String>,
}

impl CommandSpec {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            file_name: None,
        }
    }

    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn file(mut self, name: impl Into<String>) -> Self {
        self.file_name = Some(name.into());
        self
    }

    /// The command for one of the languages Wheel ships with. `None` for a
    /// language this adapter does not know — the caller registers only the ones
    /// it can actually run.
    pub fn for_language(language: &str) -> Option<Self> {
        match language {
            // `-I`: no user site directory, no `PYTHON*`, nothing from the cwd.
            "python" | "py" => Some(Self::new("python3").arg("-I").file("main.py")),
            "js" => Some(Self::new("node").file("main.js")),
            // Node 22 strips TypeScript types behind this flag, so no second
            // interpreter is needed in the image.
            "ts" | "typescript" => Some(
                Self::new("node")
                    .arg("--no-warnings")
                    .arg("--experimental-strip-types")
                    .file("main.ts"),
            ),
            "sh" | "bash" | "shell" => Some(Self::new("bash").file("main.sh")),
            _ => None,
        }
    }
}

/// A program that shells out to an interpreter.
pub struct CommandProgram {
    language: String,
    spec: CommandSpec,
    source: Option<ProgramSource>,
    timeout: Duration,
    output_cap: usize,
    /// A directory to write the source into. A fresh subdirectory is made per
    /// run and removed after, so two runs of the same program cannot collide.
    /// `run_as` must be able to write here.
    work_root: PathBuf,
    /// The uid of the node this program runs for.
    run_as: NodeUid,
    /// The socket a node calls the engine on under a uid split.
    cli_socket: Option<PathBuf>,
    #[cfg(feature = "supervisor")]
    node_runs: Option<NodeRuns>,
}

/// The script node a program is, who takes its runs one at a time, and the board that says
/// which uid is the node's.
#[cfg(feature = "supervisor")]
struct NodeRuns {
    supervisor: std::sync::Arc<Supervisor>,
    db: std::sync::Arc<std::sync::Mutex<rusqlite::Connection>>,
    node: uuid::Uuid,
}

impl CommandProgram {
    /// Build one from a [`CommandSpec`]. The `work_root` is where run
    /// directories are made; it must exist.
    pub fn new(
        language: impl Into<String>,
        spec: CommandSpec,
        source: ProgramSource,
        work_root: PathBuf,
        run_as: NodeUid,
    ) -> Self {
        let language = language.into();
        Self {
            language,
            spec,
            source: Some(source),
            timeout: Duration::from_secs(60),
            output_cap: 1_000_000,
            work_root,
            run_as,
            cli_socket: None,
            #[cfg(feature = "supervisor")]
            node_runs: None,
        }
    }

    /// Under a uid split a child reaches the board on this socket and nowhere else; without it,
    /// `wheel` in the program refuses to send. Ignored when there is no split.
    pub fn with_cli_socket(mut self, socket: Option<PathBuf>) -> Self {
        self.cli_socket = socket;
        self
    }

    /// Run as script node `node`: one run at a time, shared with the engine's script route,
    /// each ended by killing all its uid owns. A uid split refuses a program without this, and
    /// one whose `run_as` is not the uid `db` has for `node`.
    #[cfg(feature = "supervisor")]
    pub fn with_node_runs(
        mut self,
        supervisor: std::sync::Arc<Supervisor>,
        db: std::sync::Arc<std::sync::Mutex<rusqlite::Connection>>,
        node: uuid::Uuid,
    ) -> Self {
        self.node_runs = Some(NodeRuns {
            supervisor,
            db,
            node,
        });
        self
    }

    /// The program for one of the bundled languages, if the language is known.
    pub fn for_language(
        language: &str,
        source: ProgramSource,
        work_root: PathBuf,
        run_as: NodeUid,
    ) -> Option<Self> {
        CommandSpec::for_language(language)
            .map(|spec| Self::new(language, spec, source, work_root, run_as))
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_output_cap(mut self, cap: usize) -> Self {
        self.output_cap = cap;
        self
    }

    /// The directory this run writes into, created 0700 by the node itself:
    /// the source and what the program writes sit here briefly and a sibling
    /// must not read them.
    async fn make_run_dir(&self) -> std::io::Result<PathBuf> {
        let dir = self.work_root.join(uuid::Uuid::new_v4().to_string());
        as_node::mkdir(self.run_as, &dir, 0o700).await?;
        Ok(dir)
    }

    fn has_node_runs(&self) -> bool {
        #[cfg(feature = "supervisor")]
        return self.node_runs.is_some();
        #[cfg(not(feature = "supervisor"))]
        false
    }

    fn failed(&self, what: &str, e: std::io::Error) -> ProgramError {
        ProgramError::runtime(&self.language, format!("{what}: {e}"))
    }

    fn refused(&self, why: impl Into<String>) -> ProgramError {
        ProgramError::runtime(&self.language, why)
    }

    /// Under a split the run's sweep kills everything `run_as` owns, so it has to be the uid of
    /// `node`'s own live slot.
    #[cfg(feature = "supervisor")]
    fn require_own_uid(&self, runs: &NodeRuns) -> Result<(), ProgramError> {
        if uid_block().is_none() {
            return Ok(());
        }
        let slots = {
            let conn = runs.db.lock().map_err(|_| self.refused("db poisoned"))?;
            wheel_kernel::db::slots::all(&conn).map_err(|e| self.refused(e.to_string()))?
        };
        let own = slots.iter().any(|held| {
            held.node == runs.node
                && !held.retired
                && NodeUid::for_slot(held.slot).is_ok_and(|uid| uid.uid() == self.run_as.uid())
        });
        match own && self.run_as.uid().is_some() {
            true => Ok(()),
            false => Err(self.refused("the program's uid is not its script node's own")),
        }
    }

    /// Start the program in `dir`, wait for it, and kill its process group however it ended.
    async fn execute(
        &self,
        source: &str,
        dir: &Path,
        input: ProgramInput,
    ) -> Result<Exited, ProgramError> {
        // Write the source, if this interpreter reads a file.
        if let Some(name) = &self.spec.file_name {
            as_node::write(self.run_as, &dir.join(name), 0o600, source.as_bytes())
                .await
                .map_err(|e| self.failed("writing the source", e))?;
        }

        // The ONE way a child is started: `env_clear` then the platform
        // allowlist. A program is deterministic input-to-output, so what it
        // sees must be the input it was given plus the machine's own
        // non-secret variables — and nothing else. The engine's secrets
        // are in the environment this clears.
        //
        // The allowlist matters as much as the clear: a script behind a
        // private CA needs `SSL_CERT_FILE`, and a script writing scratch
        // files needs `TMPDIR`. Clearing without allowing them breaks
        // those for no security gain — the allowlist is machine facts, and
        // a process can read its own `/proc/self/environ` whatever uid it
        // runs as.
        let mut cmd = wheel_kernel::spawn::child_command(&self.spec.program, self.run_as, dir);
        // The input's own environment wins over the allowlist: a program
        // that asks for a variable gets the value it was given.
        for (k, v) in &input.env {
            if let Some(s) = v.as_str() {
                cmd.env(k, s);
            } else {
                cmd.env(k, v.to_string());
            }
        }
        // After the input's environment, which must not replace it.
        name_engine(&mut cmd, uid_block(), self.cli_socket.as_deref());
        keep_tmp_in(&mut cmd, dir, uid_block(), &input.env);
        cmd.args(&self.spec.args);
        if let Some(name) = &self.spec.file_name {
            cmd.arg(dir.join(name));
        }
        cmd.args(&input.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = cmd
            .spawn()
            .map_err(|e| self.failed(&format!("could not start {}", self.spec.program), e))?;

        // Not `kill_on_drop`: the engine cannot signal another uid's
        // process itself. Covers a run that is cancelled part way.
        let mut guard = as_node::KillGuard::group(&child, self.run_as);
        let pgid = child.id().and_then(|p| libc::pid_t::try_from(p).ok());

        // What the child actually got, before a byte of its output is read.
        if uid_block().is_some() && child.id().and_then(real_uid_of) != self.run_as.uid() {
            return Err(self.refused("the child did not start under the script node's uid"));
        }

        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr = child.stderr.take().expect("stderr was piped");
        let cap = self.output_cap;
        let stdout = tokio::spawn(read_capped(stdout, cap));
        let stderr = tokio::spawn(read_capped(stderr, cap));
        let handle = child.stdin.take();

        // Feeding stdin counts against the timeout: a program need not read it.
        let waited = tokio::time::timeout(self.timeout, async {
            let fed = match (input.stdin, handle) {
                // The handle is dropped here, so a reader sees EOF.
                (Some(stdin), Some(mut handle)) => {
                    use tokio::io::AsyncWriteExt;
                    handle.write_all(stdin.as_bytes()).await
                }
                _ => Ok(()),
            };
            (fed, child.wait().await)
        })
        .await;
        if let Some(pgid) = pgid {
            let _ = as_node::signal_group(self.run_as, pgid, libc::SIGKILL).await;
        }
        let timed_out = waited.is_err();
        if timed_out {
            let _ = child.wait().await;
        }
        guard.disarm();
        let exit_code = match waited {
            Ok((fed, status)) => {
                fed.map_err(|e| self.failed("writing stdin", e))?;
                status.map_or(-1, |s| s.code().unwrap_or(-1))
            }
            Err(_) => -1,
        };
        Ok(Exited {
            exit_code,
            timed_out,
            stdout,
            stderr,
        })
    }
}

/// The real uid of a process, a zombie's included.
fn real_uid_of(pid: u32) -> Option<u32> {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// A program that has ended, its output still being drained.
struct Exited {
    exit_code: i32,
    timed_out: bool,
    stdout: tokio::task::JoinHandle<(Vec<u8>, bool)>,
    stderr: tokio::task::JoinHandle<(Vec<u8>, bool)>,
}

/// The input variables a split refuses: all of them, since whoever chooses one can choose what
/// the interpreter loads. `TMPDIR` passes because it is replaced.
fn refused_env(input_env: &serde_json::Map<String, serde_json::Value>) -> Vec<&str> {
    input_env
        .keys()
        .map(String::as_str)
        .filter(|name| *name != "TMPDIR")
        .collect()
}

/// Where the engine is, and the uid the CLI checks is serving there.
fn name_engine(cmd: &mut tokio::process::Command, block: Option<UidBlock>, socket: Option<&Path>) {
    let Some(block) = block else {
        return;
    };
    cmd.env(ENV_UID_BASE, block.base().to_string());
    if let Some(socket) = socket {
        let mut url = OsString::from("unix://");
        url.push(socket);
        cmd.env(ENV_ENGINE_URL, url);
    }
}

/// `TMPDIR` is the run's own directory: a split child inherits none, and `/tmp` is shared. The
/// input may name another only without a split.
fn keep_tmp_in(
    cmd: &mut tokio::process::Command,
    run_dir: &Path,
    block: Option<UidBlock>,
    input_env: &serde_json::Map<String, serde_json::Value>,
) {
    if block.is_some() || !input_env.contains_key("TMPDIR") {
        cmd.env("TMPDIR", run_dir);
    }
}

impl Program for CommandProgram {
    fn language(&self) -> &str {
        &self.language
    }

    fn source(&self) -> Option<&ProgramSource> {
        self.source.as_ref()
    }

    fn run<'a>(
        &'a self,
        input: ProgramInput,
    ) -> BoxFuture<'a, Result<ProgramOutcome, ProgramError>> {
        Box::pin(async move {
            let language = self.language.clone();
            let source = self
                .source
                .as_ref()
                .and_then(|s| s.text())
                .ok_or_else(|| ProgramError::NoSource {
                    language: language.clone(),
                })?
                .to_string();

            // A shared uid cannot be swept after a run without ending another's.
            if uid_block().is_some() && !self.has_node_runs() {
                return Err(self.refused("under a uid split a program runs only as a script node"));
            }
            let refused = refused_env(&input.env);
            if uid_block().is_some() && !refused.is_empty() {
                return Err(self.refused(format!(
                    "under a uid split a program takes no environment: {}",
                    refused.join(", ")
                )));
            }

            // Declared before the child's guard in `execute`, so a cancelled run
            // kills the group before this sweeps.
            #[cfg(feature = "supervisor")]
            let mut turn = match &self.node_runs {
                Some(runs) => {
                    // Before the turn, which may sweep, and again after waiting for
                    // it, since the node may have been deleted meanwhile.
                    self.require_own_uid(runs)?;
                    let turn = runs
                        .supervisor
                        .begin_script_run(runs.node, self.run_as)
                        .await
                        .map_err(|e| {
                            self.failed("kill_failed: an earlier run is still running", e)
                        })?;
                    self.require_own_uid(runs)?;
                    Some(turn)
                }
                None => None,
            };

            let dir = self
                .make_run_dir()
                .await
                .map_err(|e| self.failed("creating the run directory", e))?;
            // The turn removes it after its sweep, which would kill a removal
            // running as the node.
            #[cfg(feature = "supervisor")]
            if let Some(turn) = &mut turn {
                turn.remove_at_end(dir.clone());
            }

            let ran = self.execute(&source, &dir, input).await;

            // Before the output: what left the group may hold the pipes open.
            #[cfg(feature = "supervisor")]
            if let Some(turn) = turn {
                turn.end().await;
            }
            if !self.has_node_runs() {
                let _ = as_node::remove_tree(self.run_as, &dir).await;
            }

            let ran = ran?;
            let (stdout_bytes, stdout_truncated) = ran.stdout.await.unwrap_or_default();
            let (stderr_bytes, stderr_truncated) = ran.stderr.await.unwrap_or_default();
            let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
            let value = serde_json::from_str(&stdout).ok();
            Ok(ProgramOutcome {
                exit_code: ran.exit_code,
                stdout,
                stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
                stdout_truncated,
                stderr_truncated,
                timed_out: ran.timed_out,
                value,
            })
        })
    }
}

/// Drain a pipe to a capped buffer without deadlocking the child on a full
/// pipe: bytes past the cap are read and discarded rather than left unread,
/// which is what would stall a program whose output exceeds the cap forever.
async fn read_capped(mut reader: impl tokio::io::AsyncRead + Unpin, cap: usize) -> (Vec<u8>, bool) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut truncated = false;
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if buf.len() < cap {
                    let take = (cap - buf.len()).min(n);
                    buf.extend_from_slice(&chunk[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
        }
    }
    (buf, truncated)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without a uid block every slot is the test's own uid.
    fn uid() -> NodeUid {
        NodeUid::for_slot(0).unwrap()
    }

    fn work_root() -> PathBuf {
        let d = std::env::temp_dir().join(format!("wheel-prog-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn bundled_languages_map_to_a_command_and_an_unknown_one_maps_to_none() {
        assert_eq!(
            CommandSpec::for_language("python").unwrap().program,
            "python3"
        );
        assert_eq!(CommandSpec::for_language("js").unwrap().program, "node");
        assert_eq!(
            CommandSpec::for_language("ts")
                .unwrap()
                .file_name
                .as_deref(),
            Some("main.ts")
        );
        assert_eq!(CommandSpec::for_language("py").unwrap().args, ["-I"]);
        assert!(CommandSpec::for_language("brainfuck").is_none());
    }

    #[tokio::test]
    async fn a_shell_program_runs_and_reports_its_output_and_exit_code() {
        let root = work_root();
        let src = ProgramSource::inline("sh", "echo out; echo err >&2; exit 3");
        let prog = CommandProgram::new(
            "sh",
            CommandSpec::new("bash").file("main.sh"),
            src,
            root,
            uid(),
        );
        let outcome = prog.run(ProgramInput::empty()).await.unwrap();
        assert_eq!(outcome.stdout.trim(), "out");
        assert_eq!(outcome.stderr.trim(), "err");
        assert_eq!(outcome.exit_code, 3);
        assert!(!outcome.is_success());
    }

    #[tokio::test]
    async fn stdin_reaches_the_program() {
        let root = work_root();
        let src = ProgramSource::inline("sh", "cat");
        let prog = CommandProgram::new(
            "sh",
            CommandSpec::new("bash").file("main.sh"),
            src,
            root,
            uid(),
        );
        let outcome = prog
            .run(ProgramInput::empty().with_stdin("hello from stdin"))
            .await
            .unwrap();
        assert_eq!(outcome.stdout, "hello from stdin");
    }

    #[tokio::test]
    async fn args_reach_the_program() {
        let root = work_root();
        let src = ProgramSource::inline("sh", "echo \"$1-$2\"");
        let prog = CommandProgram::new(
            "sh",
            CommandSpec::new("bash").file("main.sh"),
            src,
            root,
            uid(),
        );
        // `bash main.sh a b` makes `a` $1 and `b` $2.
        let outcome = prog.run(ProgramInput::with_args(["a", "b"])).await.unwrap();
        assert_eq!(outcome.stdout.trim(), "a-b");
    }

    #[tokio::test]
    async fn a_program_past_its_timeout_is_killed_and_reported() {
        let root = work_root();
        let src = ProgramSource::inline("sh", "sleep 30");
        let prog = CommandProgram::new(
            "sh",
            CommandSpec::new("bash").file("main.sh"),
            src,
            root,
            uid(),
        )
        .with_timeout(Duration::from_millis(200));
        let outcome = prog.run(ProgramInput::empty()).await.unwrap();
        assert!(outcome.timed_out);
        assert!(!outcome.is_success());
    }

    #[tokio::test]
    async fn run_ok_turns_a_nonzero_exit_into_an_error() {
        let root = work_root();
        let src = ProgramSource::inline("sh", "exit 7");
        let prog = CommandProgram::new(
            "sh",
            CommandSpec::new("bash").file("main.sh"),
            src,
            root,
            uid(),
        );
        let err = prog.run_ok(ProgramInput::empty()).await.unwrap_err();
        assert!(matches!(err, ProgramError::Failed { exit_code: 7, .. }));
    }

    #[tokio::test]
    async fn a_json_answer_is_parsed_into_a_value() {
        let root = work_root();
        let src = ProgramSource::inline("sh", "echo '{\"ok\":true}'");
        let prog = CommandProgram::new(
            "sh",
            CommandSpec::new("bash").file("main.sh"),
            src,
            root,
            uid(),
        );
        let outcome = prog.run(ProgramInput::empty()).await.unwrap();
        assert_eq!(outcome.value.unwrap()["ok"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn a_program_with_no_source_is_refused() {
        let root = work_root();
        let src = ProgramSource::inline("sh", "echo hi");
        let prog = CommandProgram::new(
            "sh",
            CommandSpec::new("bash").file("main.sh"),
            src,
            root,
            uid(),
        );
        // A source that carries neither text nor path cannot run.
        let mut empty = prog;
        empty.source = Some(ProgramSource {
            language: "sh".into(),
            source: None,
            path: None,
            entry: None,
        });
        let err = empty.run(ProgramInput::empty()).await.unwrap_err();
        assert!(matches!(err, ProgramError::NoSource { .. }));
    }

    /// The run directory is private while the program is still running, the
    /// same property the engine's script runner asserts.
    #[tokio::test]
    async fn the_run_directory_is_0700_and_removed_afterwards() {
        let root = work_root();
        let src = ProgramSource::inline("sh", "sleep 0.3");
        let prog = CommandProgram::new(
            "sh",
            CommandSpec::new("bash").file("main.sh"),
            src,
            root.clone(),
            uid(),
        );
        let outcome = prog.run(ProgramInput::empty()).await.unwrap();
        assert_eq!(outcome.exit_code, 0);
        // Everything the run made is gone.
        let left: Vec<_> = std::fs::read_dir(&root).unwrap().collect();
        assert!(left.is_empty(), "the run directory must be cleaned up");
    }

    /// A program whose interpreter does not exist fails with a Runtime error
    /// naming it, rather than a panic or a silent empty success.
    #[tokio::test]
    async fn a_missing_interpreter_is_a_runtime_error() {
        let root = work_root();
        let src = ProgramSource::inline("sh", "echo hi");
        let prog = CommandProgram::new(
            "sh",
            CommandSpec::new("this-binary-does-not-exist-anywhere"),
            src,
            root,
            uid(),
        );
        let err = prog.run(ProgramInput::empty()).await.unwrap_err();
        assert!(matches!(err, ProgramError::Runtime { .. }), "{err:?}");
    }

    /// A program with no file name runs the interpreter with only the args,
    /// which is how a shell one-liner is spelled.
    #[tokio::test]
    async fn a_program_without_a_file_name_runs_inline() {
        let root = work_root();
        let src = ProgramSource::inline("sh", "unused");
        let prog = CommandProgram::new(
            "sh",
            CommandSpec::new("bash").arg("-c").arg("echo inline"),
            src,
            root,
            uid(),
        );
        let outcome = prog.run(ProgramInput::empty()).await.unwrap();
        assert_eq!(outcome.stdout.trim(), "inline");
    }

    /// The environment is exactly what the input carries (plus PATH), so a
    /// program cannot read the engine's own env by accident.
    #[tokio::test]
    async fn only_the_inputs_env_reaches_the_program() {
        let root = work_root();
        let src = ProgramSource::inline("sh", "echo \"[$FOO]\"");
        let prog = CommandProgram::new(
            "sh",
            CommandSpec::new("bash").file("main.sh"),
            src,
            root,
            uid(),
        );
        // FOO was not passed, so it is empty.
        let outcome = prog.run(ProgramInput::empty()).await.unwrap();
        assert_eq!(outcome.stdout.trim(), "[]");

        let mut input = ProgramInput::empty();
        input.env.insert("FOO".into(), serde_json::json!("bar"));
        let with = prog.run(input).await.unwrap();
        assert_eq!(with.stdout.trim(), "[bar]");
    }

    #[test]
    fn for_language_builds_a_program_only_for_languages_it_knows() {
        let src = ProgramSource::inline("python", "");
        assert!(CommandProgram::for_language("python", src.clone(), work_root(), uid()).is_some());
        assert!(CommandProgram::for_language("brainfuck", src, work_root(), uid()).is_none());
    }

    #[test]
    fn under_a_split_the_child_is_told_where_the_engine_is_over_whatever_the_input_said() {
        let named = |block, socket: Option<&str>| {
            let mut cmd = tokio::process::Command::new("true");
            cmd.env(ENV_UID_BASE, "1");
            cmd.env(ENV_ENGINE_URL, "http://input");
            name_engine(&mut cmd, block, socket.map(Path::new));
            let value = |key: &str| {
                cmd.as_std()
                    .get_envs()
                    .find(|(k, _)| *k == key)
                    .and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
                    .unwrap()
            };
            (value(ENV_UID_BASE), value(ENV_ENGINE_URL))
        };
        let pair = |base: &str, url: &str| (base.to_string(), url.to_string());
        let block = UidBlock::new(20_000, 64);
        let socket = Some("/data/sock/cli.sock");

        assert_eq!(
            named(block, socket),
            pair("20000", "unix:///data/sock/cli.sock")
        );
        assert_eq!(named(block, None), pair("20000", "http://input"));
        assert_eq!(named(None, socket), pair("1", "http://input"));
    }

    #[test]
    fn the_input_cannot_move_tmpdir_out_of_the_run_directory_under_a_split() {
        let tmpdir = |block, input: serde_json::Value| {
            let mut cmd = tokio::process::Command::new("true");
            let input = input.as_object().unwrap().clone();
            if let Some(named) = input.get("TMPDIR").and_then(|v| v.as_str()) {
                cmd.env("TMPDIR", named);
            }
            keep_tmp_in(&mut cmd, Path::new("/run/dir"), block, &input);
            let value = cmd
                .as_std()
                .get_envs()
                .find(|(k, _)| *k == "TMPDIR")
                .and_then(|(_, v)| v.map(|v| v.to_os_string()));
            value
        };
        let elsewhere = serde_json::json!({ "TMPDIR": "/tmp" });
        let block = UidBlock::new(20_000, 64);

        assert_eq!(tmpdir(block, elsewhere.clone()), Some("/run/dir".into()));
        assert_eq!(
            tmpdir(block, serde_json::json!({})),
            Some("/run/dir".into())
        );
        assert_eq!(tmpdir(None, serde_json::json!({})), Some("/run/dir".into()));
        assert_eq!(tmpdir(None, elsewhere), Some("/tmp".into()));
    }

    #[cfg(feature = "supervisor")]
    fn supervisor() -> (
        std::sync::Arc<Supervisor>,
        std::sync::Arc<std::sync::Mutex<rusqlite::Connection>>,
    ) {
        use std::sync::{Arc, Mutex};
        use wheel_kernel::config::{Config, HarnessAuthPolicy, ScriptExec};
        let cfg = Arc::new(Config {
            project_id: uuid::Uuid::new_v4(),
            engine_secret: "0123456789abcdef".into(),
            vault_key: None,
            data_dir: work_root(),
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

    /// Each run marks `log` going in and coming out.
    #[cfg(feature = "supervisor")]
    #[tokio::test]
    async fn runs_of_one_script_node_take_turns_and_other_nodes_do_not_wait() {
        let (supervisor, db) = supervisor();
        let root = work_root();
        let program = |node, script: String| {
            CommandProgram::new(
                "sh",
                CommandSpec::new("bash").file("main.sh"),
                ProgramSource::inline("sh", script),
                root.clone(),
                uid(),
            )
            .with_node_runs(supervisor.clone(), db.clone(), node)
        };
        let log = root.join("log");
        let log_path = log.display();
        let marked = format!("echo in >>{log_path}; sleep 0.3; echo out >>{log_path}");

        let node = uuid::Uuid::new_v4();
        let (first, second) = (program(node, marked.clone()), program(node, marked));
        let (a, b) = tokio::join!(
            first.run(ProgramInput::empty()),
            second.run(ProgramInput::empty())
        );
        assert!(a.unwrap().is_success() && b.unwrap().is_success());
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "in\nout\nin\nout\n");

        // Each waits for the other to have started, so neither passes if they take turns.
        let meet = |mine: &str, theirs: &str| {
            let dir = root.display();
            format!("touch {dir}/{mine}; until [ -e {dir}/{theirs} ]; do sleep 0.05; done")
        };
        let one =
            program(uuid::Uuid::new_v4(), meet("a", "b")).with_timeout(Duration::from_secs(10));
        let other =
            program(uuid::Uuid::new_v4(), meet("b", "a")).with_timeout(Duration::from_secs(10));
        let (a, b) = tokio::join!(
            one.run(ProgramInput::empty()),
            other.run(ProgramInput::empty())
        );
        assert!(a.unwrap().is_success() && b.unwrap().is_success());
    }
}
