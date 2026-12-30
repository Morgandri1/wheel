// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `POST /v1/scripts/:id/run` — run a Script node as the project owner, from
//! the board.
//!
//! §3's CLI grammar gives an agent `wheel run <script>` over a `read` wire,
//! but there was never an operator-authenticated equivalent: Web's script
//! inspector shipped a permanently-disabled Run button with a comment saying
//! exactly that (`web/src/components/inspector/script-panel.tsx`). This is
//! that route. It answers the owner directly — no wire to check, the same as
//! `POST /v1/tables/:id/query` needing none for the project's own owner.

use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;
use uuid::Uuid;

use crate::config::ScriptExec;
use wheel_board::{NodeConfig, NodeType, ScriptConfig, ScriptLanguage};
use wheel_kernel::as_node::KillGuard;
use wheel_kernel::db::slots::Slot;
use wheel_kernel::spawn::{NodeUid, UidBlock};

use super::{script_gate, ApiError, ApiResult, AppState};
use crate::db::board;

/// Per-stream cap. There is no documented ceiling for a script's own output
/// (§3's "Read ceilings" only covers table/ls paging), so this picks a number
/// in the same spirit as the tool executor's 5 MiB HTTP response cap (§3d#3):
/// generous for real output, small enough that a script that never stops
/// writing cannot grow the engine's memory without bound.
const MAX_SCRIPT_OUTPUT: usize = 1_000_000;

#[derive(Debug, Default, Deserialize)]
pub struct RunBody {
    #[serde(default)]
    pub args: Vec<String>,
}

fn require_script(s: &AppState, id: Uuid) -> ApiResult<(wheel_board::Node, ScriptConfig)> {
    let conn = s.db.lock().map_err(|_| ApiError::internal("db poisoned"))?;
    let node = board::get(&conn, id)
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found(id.to_string()))?;
    match node.config.clone() {
        NodeConfig::Script(cfg) => Ok((node, cfg)),
        _ => Err(ApiError::invalid(format!(
            "{} is a {} node, not a script",
            node.name,
            node.node_type()
        ))),
    }
}

/// `POST /v1/scripts/:id/run` — write the node's CURRENT `config.source` to
/// its run directory and execute it, so the response always reflects what the
/// inspector shows, not whatever was last saved to disk.
pub async fn run(
    State(s): State<AppState>,
    Path(id): Path<Uuid>,
    body: Option<Json<RunBody>>,
) -> ApiResult<Json<serde_json::Value>> {
    let cfg = s.cfg.clone();
    run_if(&s, id, body, || {
        script_gate::trusted_refusal(&cfg, wheel_kernel::spawn::uid_block())
    })
    .await
}

/// [`run`], with the check a trusted run has to pass supplied by the caller.
async fn run_if(
    s: &AppState,
    id: Uuid,
    body: Option<Json<RunBody>>,
    trusted_refusal: impl FnOnce() -> Option<String>,
) -> ApiResult<Json<serde_json::Value>> {
    // Every child on a project shares one uid today, so a script can read every
    // sibling node's token file and reach whatever the host's network can, with
    // no SSRF policy of its own (docs/proposals/script-execution-scope.md). Off
    // by default; `trusted` is the operator accepting exactly that, and still
    // needs what the run reads to be out of the agents' reach (`script_gate`).
    //
    // `1` alone is discipline, not enforcement (ADVERSARY review of this
    // PR): nothing stops a future deploy, a copied `.env`, or someone who has
    // forgotten why it is off from flipping it on a still-single-uid box, and
    // nothing here would catch that. `execute` below checks the fact that
    // actually matters -- whether the spawned child is PROVABLY isolated --
    // against reality, not against this flag's say-so.
    if s.cfg.script_execution == ScriptExec::Off {
        return Err(ApiError::config(
            "script execution is disabled on this deployment pending per-node isolation \
             (F007) and an adversary egress review -- see docs/proposals/script-execution-scope.md",
        ));
    }
    let trusted = s.cfg.script_execution == ScriptExec::Trusted;
    if let Some(why) = trusted.then(trusted_refusal).flatten() {
        return Err(ApiError::config(format!(
            "trusted script execution refused: {why}"
        )));
    }
    let (node, cfg) = require_script(s, id)?;
    debug_assert_eq!(node.node_type(), NodeType::Script);
    let args = body.map(|Json(b)| b.args).unwrap_or_default();
    execute(s, id, &cfg, &args, !trusted).await
}

/// The engine's own real uid does not survive `child_command`'s `env_clear`,
/// so this is read once per call from the OS rather than assumed to be
/// whatever the process started as.
fn own_real_uid() -> u32 {
    // SAFETY: getuid takes no arguments and cannot fail.
    unsafe { libc::getuid() }
}

/// A spawned child's real uid, read from procfs. `None` when it cannot be
/// determined -- a race with the child exiting, a non-Linux host, anything --
/// which [`uids_prove_isolation`] treats as UNPROVEN, not as isolated.
#[cfg(target_os = "linux")]
fn real_uid_of(pid: u32) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    // "Uid:\t<real>\t<effective>\t<saved>\t<filesystem>"
    let line = status.lines().find(|l| l.starts_with("Uid:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

/// Procfs does not exist here, so a child's real uid can never be read --
/// which is the correct, honest answer: this route cannot prove isolation on
/// a platform it has no way to inspect, so it must refuse. Production always
/// runs this engine under Linux/Docker (§5b); this arm exists so a macOS
/// `cargo build`/`cargo test` still compiles rather than needing `cfg(test)`
/// everywhere this is used.
#[cfg(not(target_os = "linux"))]
fn real_uid_of(_pid: u32) -> Option<u32> {
    None
}

/// What has to be true before this engine runs a script: the uid the child
/// actually has is this script node's alone. Not the engine's, not a system
/// uid, and no other node's, live or retired. Without a split that holds for
/// no uid at all.
///
/// `child` is `None` when it could not be read, which is unproven and so
/// refused.
fn uids_prove_isolation(
    own: u32,
    child: Option<u32>,
    block: Option<UidBlock>,
    node: Uuid,
    slots: &[Slot],
) -> bool {
    let (Some(uid), Some(block)) = (child, block) else {
        return false;
    };
    // Node uids start two above the base; the system uids follow the last one.
    let slot = uid.checked_sub(block.base() + 2);
    let Some(slot) = slot.filter(|slot| *slot < block.slots()) else {
        return false;
    };
    let mut holders = slots.iter().filter(|held| held.slot == slot);
    let sole = holders.next().filter(|_| holders.next().is_none());
    uid != own && sole.is_some_and(|held| held.node == node && !held.retired)
}

fn isolation_unproven() -> ApiError {
    ApiError::config(
        "script execution refused: this engine cannot prove the spawned child would run under a \
         uid of the script's own (per-node isolation, F007, is not in effect) -- see \
         docs/proposals/script-execution-scope.md",
    )
}

/// [`uids_prove_isolation`] of `uid`, against the slots as they are now: there is a split, and
/// `uid` is the one of `node`'s own live slot.
fn require_own_uid(s: &AppState, node: Uuid, uid: Option<u32>) -> ApiResult<()> {
    let slots = {
        let conn = s.db.lock().map_err(|_| ApiError::internal("db poisoned"))?;
        wheel_kernel::db::slots::all(&conn).map_err(|e| ApiError::internal(e.to_string()))?
    };
    let block = wheel_kernel::spawn::uid_block();
    match uids_prove_isolation(own_real_uid(), uid, block, node, &slots) {
        true => Ok(()),
        false => Err(isolation_unproven()),
    }
}

/// [`run`] passes `enforce_isolation: false` only under [`ScriptExec::Trusted`], which nothing but
/// the operator's environment can set and `script_gate` has to allow; the tests below also pass it, to exercise the
/// spawn/capture/timeout mechanics on their own.
async fn execute(
    s: &AppState,
    id: Uuid,
    cfg: &ScriptConfig,
    args: &[String],
    enforce_isolation: bool,
) -> ApiResult<Json<serde_json::Value>> {
    let run_as = {
        let conn = s.db.lock().map_err(|_| ApiError::internal("db poisoned"))?;
        crate::supervisor::node_uid(&conn, id).map_err(|e| ApiError::internal(e.to_string()))?
    };
    // Nothing is spawned, or done as `run_as`, unless that is the script's own uid. The check on
    // the spawned child stays as the second gate.
    if enforce_isolation {
        require_own_uid(s, id, run_as.uid())?;
    }
    // Declared before the child's guard, so an early return kills the group
    // before this sweeps.
    let mut live = s
        .supervisor
        .begin_script_run(id, run_as)
        .await
        .map_err(|e| {
            ApiError::internal(format!("kill_failed: an earlier run is still running: {e}"))
        })?;
    // The node may have been deleted while this waited for its turn.
    require_script(s, id)?;
    if enforce_isolation {
        require_own_uid(s, id, run_as.uid())?;
    }
    let RunDirs { dir, tmp } = run_dirs(s, id, run_as).await?;
    live.remove_at_end(tmp.clone());
    let file = dir.join(cfg.language.main_file());
    if let Err(e) = write_source(&file, &cfg.source, run_as) {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(ApiError::internal(format!(
            "writing the script source: {e}"
        )));
    }

    let (program, mut argv) = interpreter(cfg.language);
    argv.extend(args.iter().map(std::ffi::OsString::from));

    let mut cmd = crate::supervisor::child_command(program, run_as, &dir);
    cmd.args(&argv)
        // Without one, python and node take the engine user's home and load
        // `usercustomize.py` and `~/.node_modules` from it.
        .env("HOME", script_gate::RUN_HOME)
        .env("TMPDIR", &tmp)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // Its own process group, so a timeout reaches whatever the script itself started.
        .process_group(0);
    cmd.envs(crate::supervisor::engine_env(&s.cfg));

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                "spawn_failed",
                format!("could not start {program}: {e}"),
            ));
        }
    };
    let pid = child.id();
    let pgid = pid.and_then(|pid| libc::pid_t::try_from(pid).ok());
    // Not `kill_on_drop`: the engine cannot signal another uid's process.
    let mut guard = KillGuard::group(&child, run_as);

    // ADVERSARY review of this PR: `WHEEL_SCRIPT_EXEC` is discipline, not enforcement. This is
    // the enforcement -- checked against the just-spawned child's ACTUAL uid, as early as
    // possible and before a byte of its output is read, so a deployment that flipped the flag
    // without per-node isolation actually in effect gets a clear refusal instead of an agent's
    // (or the board owner's) code quietly running with no isolation from its siblings.
    if enforce_isolation {
        let own = own_real_uid();
        let child_uid = pid.and_then(real_uid_of);
        let slots = {
            let conn = s.db.lock().map_err(|_| ApiError::internal("db poisoned"))?;
            wheel_kernel::db::slots::all(&conn).map_err(|e| ApiError::internal(e.to_string()))?
        };
        let block = wheel_kernel::spawn::uid_block();
        if !uids_prove_isolation(own, child_uid, block, id, &slots) {
            kill_group(run_as, pgid).await;
            let _ = child.wait().await;
            guard.disarm();
            let _ = std::fs::remove_dir_all(&dir);
            return Err(isolation_unproven());
        }
    }

    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let (stop_reading, stopped) = tokio::sync::watch::channel(false);
    let out_task = tokio::spawn(read_capped(stdout, MAX_SCRIPT_OUTPUT, stopped.clone()));
    let err_task = tokio::spawn(read_capped(stderr, MAX_SCRIPT_OUTPUT, stopped));

    let timeout = std::time::Duration::from_secs(cfg.timeout_secs() as u64);
    let waited = tokio::time::timeout(timeout, child.wait()).await;
    let timed_out = waited.is_err();
    // The whole group is what §3's "engine kills a script at `timeout_secs`"
    // promise has to mean, and what a finished script left in it goes too.
    kill_group(run_as, pgid).await;
    if timed_out {
        let _ = child.wait().await;
    }
    guard.disarm();
    // Before the output: what left the group may hold the pipes open.
    live.end().await;
    let stop = tokio::spawn(async move {
        tokio::time::sleep(PIPE_GRACE).await;
        let _ = stop_reading.send(true);
    });
    let exit_code = match waited {
        Ok(Ok(status)) => status.code(),
        _ => None,
    };
    let (stdout_bytes, stdout_truncated) = out_task.await.unwrap_or_default();
    let (stderr_bytes, stderr_truncated) = err_task.await.unwrap_or_default();
    stop.abort();

    let _ = std::fs::remove_dir_all(&dir);

    Ok(Json(serde_json::json!({
        "stdout": String::from_utf8_lossy(&stdout_bytes),
        "stderr": String::from_utf8_lossy(&stderr_bytes),
        "exit_code": exit_code,
        "timed_out": timed_out,
        "stdout_truncated": stdout_truncated,
        "stderr_truncated": stderr_truncated,
    })))
}

/// How long a finished run's output is waited for while something else still
/// holds its pipes.
const PIPE_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

struct RunDirs {
    /// The source and the cwd: the engine's, and only readable by the run.
    dir: PathBuf,
    /// The node's own, for whatever the script has to write.
    tmp: PathBuf,
}

/// Modes are set explicitly, since the engine's umask would close them. Under a
/// split another uid has to read the source; otherwise only this one does.
/// The command that runs the source in the run directory, its working directory. The file is
/// named relatively: any uid can read a command line, and the path is what keeps the source from
/// the uids that may traverse to it.
fn interpreter(language: ScriptLanguage) -> (&'static str, Vec<std::ffi::OsString>) {
    let file = language.main_file().into();
    match language {
        // `-I`: no user site directory, no `PYTHON*`, nothing from the cwd.
        ScriptLanguage::Python => ("python3", vec!["-I".into(), file]),
        ScriptLanguage::Js => ("node", vec![file]),
        // Node 22 strips TypeScript types natively behind this flag rather
        // than needing a second interpreter (`ts-node`/`tsx`) in the image.
        ScriptLanguage::Ts => (
            "node",
            vec![
                "--no-warnings".into(),
                "--experimental-strip-types".into(),
                file,
            ],
        ),
    }
}

fn modes(run_as: NodeUid) -> (u32, u32) {
    match run_as.uid() {
        // Passed through, not listed: a sibling that learns a run's path still finds nothing.
        Some(_) => (0o711, 0o644),
        None => (0o700, 0o600),
    }
}

async fn run_dirs(s: &AppState, id: Uuid, run_as: NodeUid) -> ApiResult<RunDirs> {
    let made =
        |e: std::io::Error| ApiError::internal(format!("creating the script's run directory: {e}"));
    let run = Uuid::new_v4().to_string();
    // Per run, so nothing an earlier run left is waiting in it.
    let tmp = s.cfg.data_dir.join("tmp").join(id.to_string()).join(&run);
    wheel_kernel::as_node::mkdir(run_as, &tmp, 0o700)
        .await
        .map_err(made)?;

    let node_dir = s.cfg.scripts_dir().join(id.to_string());
    let dir = node_dir.join(&run);
    std::fs::create_dir_all(&dir).map_err(made)?;
    let (dir_mode, _) = modes(run_as);
    let set =
        |path: &std::path::Path, mode| std::fs::set_permissions(path, Permissions::from_mode(mode));
    // Traversable but not listable under a split, so one script cannot find another's runs.
    let node_mode = run_as.uid().map_or(dir_mode, |_| 0o711);
    set(&s.cfg.scripts_dir(), node_mode)
        .and_then(|()| set(&node_dir, node_mode))
        .and_then(|()| set(&dir, dir_mode))
        .map_err(|e| {
            let _ = std::fs::remove_dir_all(&dir);
            made(e)
        })?;
    Ok(RunDirs { dir, tmp })
}

fn write_source(file: &std::path::Path, source: &str, run_as: NodeUid) -> std::io::Result<()> {
    std::fs::write(file, source)?;
    std::fs::set_permissions(file, Permissions::from_mode(modes(run_as).1))
}

async fn kill_group(run_as: NodeUid, pgid: Option<libc::pid_t>) {
    let Some(pgid) = pgid else { return };
    if let Err(e) = wheel_kernel::as_node::signal_group(run_as, pgid, libc::SIGKILL).await {
        if e.raw_os_error() != Some(libc::ESRCH) {
            tracing::error!(pgid, error = %e, "could not kill a script's processes");
        }
    }
}

/// Drain a child's pipe to a capped buffer without deadlocking the child on a
/// full pipe: bytes past the cap are read and discarded rather than left
/// unread, which is what would stall a script whose output exceeds the cap
/// forever instead of letting it exit. `stopped` ends the drain early, and the
/// output is then reported as truncated.
async fn read_capped(
    mut reader: impl tokio::io::AsyncRead + Unpin,
    cap: usize,
    mut stopped: tokio::sync::watch::Receiver<bool>,
) -> (Vec<u8>, bool) {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut truncated = false;
    loop {
        let read = tokio::select! {
            read = reader.read(&mut chunk) => read,
            Ok(_) = stopped.wait_for(|stop| *stop) => {
                truncated = true;
                break;
            }
        };
        match read {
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
    use crate::api::test_state;

    fn script_node(s: &AppState, language: ScriptLanguage, source: &str, timeout: u32) -> Uuid {
        let node = wheel_board::Node::new(
            Uuid::new_v4(),
            format!("s-{}", Uuid::new_v4().simple()).parse().unwrap(),
            wheel_board::Position::default(),
            NodeConfig::Script(ScriptConfig {
                language,
                source: source.to_string(),
                timeout_secs: Some(timeout),
            }),
        );
        let conn = s.db.lock().unwrap();
        board::create(&conn, &node).unwrap();
        node.id
    }

    fn script_cfg(language: ScriptLanguage, source: &str, timeout: u32) -> ScriptConfig {
        ScriptConfig {
            language,
            source: source.to_string(),
            timeout_secs: Some(timeout),
        }
    }

    // --- the uid isolation gate (ADVERSARY review of this PR) ------------------------------

    #[test]
    fn only_a_uid_of_the_scripts_own_proves_isolation() {
        let block = UidBlock::new(20000, 64);
        let (script, other) = (Uuid::new_v4(), Uuid::new_v4());
        let held = |slot, node, retired| Slot {
            slot,
            node,
            retired,
        };
        let mine = [held(0, script, false), held(1, other, false)];
        let proves =
            |child, block, slots: &[Slot]| uids_prove_isolation(20000, child, block, script, slots);
        assert!(proves(Some(20002), block, &mine));
        // Unread, unsplit, the engine's, the agents' group, another node's,
        // unallocated, and the system uids.
        assert!(!proves(None, block, &mine));
        assert!(!proves(Some(20002), None, &mine));
        for uid in [0, 20000, 20001, 20003, 20004, 20061, 20062, 20063, 20064] {
            assert!(!proves(Some(uid), block, &mine), "{uid}");
        }
        let shared = [held(0, script, false), held(0, other, false)];
        assert!(
            !proves(Some(20002), block, &shared),
            "two nodes on one slot"
        );
        let retired = [held(0, script, true)];
        assert!(!proves(Some(20002), block, &retired));
    }

    #[tokio::test]
    async fn a_run_returns_while_something_it_left_still_holds_its_output() {
        let s = test_state();
        let source = "import subprocess\n\
                      print('done', flush=True)\n\
                      subprocess.Popen(['sleep', '20'], start_new_session=True)\n";
        let cfg = script_cfg(ScriptLanguage::Python, source, 30);
        let id = script_node(&s, ScriptLanguage::Python, source, 30);
        let started = std::time::Instant::now();
        let Json(out) = execute(&s, id, &cfg, &[], false).await.unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(15));
        assert_eq!(out["stdout"], "done\n");
        assert_eq!(out["stdout_truncated"], true);
    }

    /// The end-to-end proof this review asked for: under today's reality (nothing in this
    /// engine calls setuid/setgid -- F007 is unbuilt) every real, spawned child shares the
    /// engine's own uid, so `run` must refuse EVEN WITH THE FLAG ON. This is what makes the
    /// gate structural rather than a second flag someone could also forget to check: it is
    /// provably true in any environment this test runs in, including production, until a real
    /// uid drop lands and changes what `real_uid_of` actually reads.
    #[tokio::test]
    async fn run_refuses_a_real_script_even_with_the_flag_enabled_because_isolation_is_unproven() {
        let s = test_state();
        assert!(
            s.cfg.script_execution == ScriptExec::Isolated,
            "test_state() enables the flag; the isolation check must be what refuses this"
        );
        let id = script_node(&s, ScriptLanguage::Python, "print('should not run')", 10);
        let err = run(State(s), Path(id), None).await.unwrap_err();
        assert!(matches!(
            err,
            ApiError(StatusCode::SERVICE_UNAVAILABLE, "config", _)
        ));
        assert!(err.2.contains("F007"), "{}", err.2);
    }

    #[tokio::test]
    async fn trusted_runs_a_python_script_and_returns_its_output_and_exit_code() {
        let mut s = test_state();
        s.cfg = std::sync::Arc::new(crate::config::Config {
            script_execution: ScriptExec::Trusted,
            ..(*s.cfg).clone()
        });
        let source = "import sys\nprint('ran', sys.argv[1])\nsys.exit(3)";
        let id = script_node(&s, ScriptLanguage::Python, source, 10);
        let body = Some(Json(RunBody {
            args: vec!["here".into()],
        }));

        // No directory here is out of this uid's reach, so the check is stood in for.
        let Json(out) = run_if(&s, id, body, || None).await.unwrap();

        assert_eq!(out["stdout"], "ran here\n", "{out}");
        assert_eq!(out["exit_code"], 3, "{out}");
        assert_eq!(out["timed_out"], false, "{out}");
    }

    #[tokio::test]
    async fn trusted_refuses_without_a_uid_split() {
        let mut s = test_state();
        s.cfg = std::sync::Arc::new(crate::config::Config {
            script_execution: ScriptExec::Trusted,
            ..(*s.cfg).clone()
        });
        let id = script_node(&s, ScriptLanguage::Python, "print('should not run')", 10);

        let err = run(State(s), Path(id), None).await.unwrap_err();

        assert_eq!((err.0, err.1), (StatusCode::SERVICE_UNAVAILABLE, "config"));
        assert!(err.2.contains("shared_uid"), "{}", err.2);
    }

    /// docs/proposals/script-execution-scope.md's gate, as code: a deployment
    /// that has not opted in must refuse to run ANY script, not merely warn.
    #[tokio::test]
    async fn script_execution_is_refused_when_the_deployment_has_not_opted_in() {
        let mut s = test_state();
        s.cfg = std::sync::Arc::new(crate::config::Config {
            script_execution: ScriptExec::Off,
            ..(*s.cfg).clone()
        });
        let id = script_node(&s, ScriptLanguage::Python, "print('should not run')", 10);
        let err = run(State(s), Path(id), None).await.unwrap_err();
        assert!(matches!(
            err,
            ApiError(StatusCode::SERVICE_UNAVAILABLE, "config", _)
        ));
    }

    // --- execution mechanics -----------------------------------------------------------------
    //
    // These call `execute(..., false)` directly rather than going through `run`, because the
    // isolation gate above refuses every real child in any environment these tests run in
    // (there is no way to spawn a genuinely different-uid process without real privileges to
    // drop to). `false` is reachable ONLY from this test module -- `run`'s one call site
    // hardcodes `true` -- so this bypass cannot exist in a build that serves real traffic.
    // What these tests are FOR is the mechanics: does stdout/stderr/exit-code/timeout capture
    // actually work, independent of whether it is safe to reach in production.

    #[tokio::test]
    async fn a_python_script_returns_its_stdout_stderr_and_exit_code() {
        let s = test_state();
        let cfg = script_cfg(
            ScriptLanguage::Python,
            "import sys\nprint('out')\nprint('err', file=sys.stderr)\nsys.exit(3)\n",
            10,
        );
        let out = execute(
            &s,
            script_node(&s, cfg.language, &cfg.source, 10),
            &cfg,
            &[],
            false,
        )
        .await
        .unwrap()
        .0;
        assert_eq!(out["stdout"], "out\n");
        assert_eq!(out["stderr"], "err\n");
        assert_eq!(out["exit_code"], 3);
        assert_eq!(out["timed_out"], false);
    }

    #[tokio::test]
    async fn a_run_has_no_home_and_loads_nothing_from_the_users() {
        let s = test_state();
        for (language, source) in [
            (
                ScriptLanguage::Python,
                "import os, site, sys\nhome = os.path.expanduser('~')\n\
                 assert sys.flags.isolated and os.getcwd() not in sys.path and '' not in sys.path\n\
                 print(home == '/nonexistent', site.ENABLE_USER_SITE, 'NODE_PATH' in os.environ)\n",
            ),
            (
                ScriptLanguage::Js,
                "const home = require('os').homedir();\n\
                 const lookup = require('module').globalPaths;\n\
                 console.log(home === '/nonexistent' ? 'True' : 'False',\n\
                   lookup.filter((p) => p.includes('/.node_')).every((p) => p.startsWith(home))\n\
                     ? 'False' : 'True',\n\
                   'NODE_PATH' in process.env ? 'True' : 'False');\n",
            ),
        ] {
            let cfg = script_cfg(language, source, 10);
            let out = execute(
                &s,
                script_node(&s, cfg.language, &cfg.source, 10),
                &cfg,
                &[],
                false,
            )
            .await
            .unwrap()
            .0;
            assert_eq!(out["stdout"], "True False False\n", "{out}");
        }
    }

    #[tokio::test]
    async fn a_scripts_tmpdir_is_its_own_runs() {
        let s = test_state();
        let cfg = script_cfg(
            ScriptLanguage::Python,
            "import os, tempfile\nprint(os.environ['TMPDIR'])\ntempfile.TemporaryFile().close()\n",
            10,
        );
        let id = script_node(&s, cfg.language, &cfg.source, 10);
        let out = execute(&s, id, &cfg, &[], false).await.unwrap().0;
        assert_eq!(out["exit_code"], 0, "{out}");
        let own = s.cfg.data_dir.join("tmp").join(id.to_string());
        let said = out["stdout"].as_str().unwrap().trim_end();
        assert_eq!(std::path::Path::new(said).parent(), Some(own.as_path()));
    }

    #[tokio::test]
    async fn args_reach_the_script() {
        let s = test_state();
        let cfg = script_cfg(
            ScriptLanguage::Python,
            "import sys\nprint(sys.argv[1:])\n",
            10,
        );
        let out = execute(
            &s,
            script_node(&s, cfg.language, &cfg.source, 10),
            &cfg,
            &["a".to_string(), "b".to_string()],
            false,
        )
        .await
        .unwrap()
        .0;
        assert_eq!(out["stdout"], "['a', 'b']\n");
    }

    #[tokio::test]
    async fn a_script_past_its_timeout_is_killed_and_reported() {
        let s = test_state();
        let cfg = script_cfg(ScriptLanguage::Python, "import time\ntime.sleep(30)\n", 1);
        let out = execute(
            &s,
            script_node(&s, cfg.language, &cfg.source, 10),
            &cfg,
            &[],
            false,
        )
        .await
        .unwrap()
        .0;
        assert_eq!(out["timed_out"], true);
        assert!(out["exit_code"].is_null());
    }

    #[test]
    fn no_command_line_names_where_the_source_is() {
        for language in [
            ScriptLanguage::Python,
            ScriptLanguage::Js,
            ScriptLanguage::Ts,
        ] {
            let (_, argv) = interpreter(language);
            assert_eq!(argv.last().unwrap(), language.main_file());
            assert!(argv.iter().all(|a| !a.to_string_lossy().contains('/')));
        }
    }

    /// ADVERSARY review of this PR: the run directory holds the script's source and its
    /// captured output, and must be locked down the same way the OAuth renewal scratch dir
    /// is (`supervisor/refresh.rs`) rather than left at whatever `create_dir_all`'s default
    /// mode is. Caught by actually stat-ing it WHILE a script is still running, not by
    /// reading the code that sets it.
    #[tokio::test]
    async fn the_run_directory_is_locked_down_while_the_script_is_still_running() {
        use std::os::unix::fs::PermissionsExt;

        let s = test_state();
        let source = "import time\ntime.sleep(2)\n";
        let id = script_node(&s, ScriptLanguage::Python, source, 10);
        let cfg = script_cfg(ScriptLanguage::Python, source, 10);
        let handle = tokio::spawn({
            let s = s.clone();
            async move { execute(&s, id, &cfg, &[], false).await }
        });

        let base = s.cfg.scripts_dir().join(id.to_string());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let dir = loop {
            if let Some(Ok(entry)) = std::fs::read_dir(&base).ok().and_then(|mut d| d.next()) {
                break entry.path();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the run directory never appeared"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };

        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "run directory must be 0700, was {mode:o}");

        let _ = handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_non_script_node_is_refused() {
        let s = test_state();
        let node = wheel_board::Node::new(
            Uuid::new_v4(),
            "c".parse().unwrap(),
            wheel_board::Position::default(),
            NodeConfig::Ctx(wheel_board::CtxConfig {
                markdown: String::new(),
            }),
        );
        let id = node.id;
        {
            let conn = s.db.lock().unwrap();
            board::create(&conn, &node).unwrap();
        }
        let err = run(State(s), Path(id), None).await.unwrap_err();
        assert!(matches!(
            err,
            ApiError(StatusCode::BAD_REQUEST, "invalid", _)
        ));
    }

    #[tokio::test]
    async fn a_missing_node_is_404() {
        let s = test_state();
        let err = run(State(s), Path(Uuid::new_v4()), None).await.unwrap_err();
        assert!(matches!(
            err,
            ApiError(StatusCode::NOT_FOUND, "not_found", _)
        ));
    }
}
