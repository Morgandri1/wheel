// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or project root for terms.

//! The engine's coding-agent children, as [`Agent`]s.
//!
//! The engine's "agent" today is a Claude/Codex **child process** driven over
//! stdio, mediated by the [`Harness`](crate::harness::Harness) trait. Under the
//! redesign that is one [`AgentSource`] among many, and
//! [`HarnessAgent`] is the adapter that presents it through [`Agent`]: the
//! source kind is the CLI's (`claude-cli`, `codex-cli`), and a session drives
//! the child exactly as the supervisor's delivery loop does — encode a turn
//! with the harness, write it, parse lines back.
//!
//! ## What this does and does not replace
//!
//! The supervisor keeps owning the *long-lived* child per agent node (idle
//! parking, one-process-per-agent, the single-stdin-writer rule — §3c#12/#13).
//! [`HarnessAgent`] is for the other shape: a turn-scoped agent a caller opens,
//! drives and closes — the Workflow Builder's `claude --print` child is the
//! existing example. Both go through the same [`Harness`](crate::harness::Harness)
//! and the same `child_command`, so neither can drift from the other's spawn
//! rules (env_clear + allowlist, F015).

use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

use crate::harness::{Harness, HarnessEvent, SpawnSpec, StartupFailure};
use wheel_core::agent::{
    Agent, AgentError, AgentEvent, AgentSession, AgentSource, AgentTurn, Usage,
};
use wheel_core::BoxFuture;
use wheel_kernel::as_node::KillGuard;
use wheel_kernel::spawn::NodeUid;

/// The [`AgentSource`] kind a harness reports. Named `<cli>-cli` so it never
/// collides with an HTTP source's `claude`/`openai`.
pub fn source_kind(harness: wheel_board::Harness) -> &'static str {
    match harness {
        wheel_board::Harness::Claude => "claude-cli",
        wheel_board::Harness::Codex => "codex-cli",
    }
}

/// The reverse: which harness a source kind names, if any.
pub fn harness_for_source_kind(kind: &str) -> Option<wheel_board::Harness> {
    match kind {
        "claude-cli" | "claude" => Some(wheel_board::Harness::Claude),
        "codex-cli" | "codex" => Some(wheel_board::Harness::Codex),
        _ => None,
    }
}

/// How a [`HarnessAgent`] builds its child. A closure so the adapter does not
/// have to know the engine's config or where a prompt file lives — the caller
/// (the supervisor, the builder) supplies a `SpawnSpec`, and the spawn itself
/// still goes through `child_command`.
pub type SpawnBuilder = Arc<dyn Fn(&SpawnSpec) -> Command + Send + Sync>;

/// A coding-agent CLI, as an [`Agent`].
pub struct HarnessAgent {
    source: AgentSource,
    harness: Arc<dyn Harness>,
    spec: SpawnSpec,
    build: SpawnBuilder,
    /// Who `build`'s children run as, which is who has to kill them.
    run_as: NodeUid,
}

impl HarnessAgent {
    pub fn new(
        harness: Arc<dyn Harness>,
        kind: wheel_board::Harness,
        spec: SpawnSpec,
        build: SpawnBuilder,
        run_as: NodeUid,
    ) -> Self {
        let source = AgentSource {
            kind: source_kind(kind).into(),
            endpoint: harness.program().to_string(),
            model: spec.model.clone(),
            options: serde_json::Map::new(),
        };
        Self {
            source,
            harness,
            spec,
            build,
            run_as,
        }
    }
}

impl Agent for HarnessAgent {
    fn source(&self) -> &AgentSource {
        &self.source
    }

    fn kind(&self) -> &str {
        "harness"
    }

    fn open<'a>(
        &'a self,
        resume: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Box<dyn AgentSession>, AgentError>> {
        Box::pin(async move {
            let mut spec = self.spec.clone();
            if let Some(r) = resume {
                spec.resume = Some(r.to_string());
            }
            let mut cmd = (self.build)(&spec);
            let mut child = cmd.spawn().map_err(|e| {
                AgentError::unreachable(self.source.kind.clone(), self.source.endpoint.clone(), e)
            })?;
            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| AgentError::Misconfigured {
                    kind: self.source.kind.clone(),
                    reason: "the child's stdin was not piped".into(),
                })?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| AgentError::Misconfigured {
                    kind: self.source.kind.clone(),
                    reason: "the child's stdout was not piped".into(),
                })?;
            let stderr = child.stderr.take();
            let guard = KillGuard::new(&child, self.run_as);
            let session = HarnessSession {
                run_as: self.run_as,
                guard,
                harness: self.harness.clone(),
                source_kind: self.source.kind.clone(),
                stdin,
                stdout: BufReader::new(stdout).lines(),
                child,
                session_id: None,
                started: false,
                closed: false,
                stderr,
            };
            Ok(Box::new(session) as Box<dyn AgentSession>)
        })
    }
}

/// One live CLI child.
struct HarnessSession {
    harness: Arc<dyn Harness>,
    source_kind: String,
    stdin: tokio::process::ChildStdin,
    // The line buffer lives in the struct, so dropping a `next()` future loses
    // no bytes — the cancellation rule the harness driver established.
    stdout: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    child: Child,
    run_as: NodeUid,
    /// In place of `kill_on_drop`, which cannot signal another uid's process.
    guard: KillGuard,
    session_id: Option<String>,
    started: bool,
    closed: bool,
    stderr: Option<tokio::process::ChildStderr>,
}

impl HarnessSession {
    fn map_event(&mut self, event: HarnessEvent) -> AgentEvent {
        match event {
            HarnessEvent::Init { session_id } => {
                self.session_id = Some(session_id.clone());
                AgentEvent::Started { session_id }
            }
            HarnessEvent::Text { text, .. } => AgentEvent::Delta { text },
            HarnessEvent::Result {
                is_error,
                text,
                turns,
                cost_usd,
                ..
            } => AgentEvent::Complete {
                text,
                is_error,
                usage: Usage {
                    turns,
                    cost_usd,
                    ..Usage::default()
                },
            },
            HarnessEvent::RateLimit { status, window, .. } => AgentEvent::Unknown {
                raw: format!("rate_limit status={status} window={window:?}"),
            },
            HarnessEvent::Unknown { raw } => AgentEvent::Unknown { raw },
        }
    }
}

impl HarnessSession {
    /// Kill the child and reap it. A child that could not be signalled is left
    /// to the guard, which says so.
    async fn stop(&mut self) {
        match wheel_kernel::as_node::kill(&mut self.child, self.run_as).await {
            Ok(()) => self.guard.disarm(),
            Err(e) => tracing::error!(error = %e, "could not kill a harness child"),
        }
    }
}

impl AgentSession for HarnessSession {
    fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    fn send<'a>(&'a mut self, turn: AgentTurn) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async move {
            if self.closed {
                return Err(AgentError::Closed {
                    reason: "session already closed".into(),
                });
            }
            // The harness owns the exact bytes on stdin (`encode_turn` wraps the
            // envelope in a stream-json user turn). A turn whose role is not a
            // user turn is still written through the harness, because the CLI
            // has one input shape.
            let line = self.harness.encode_turn(&turn.content);
            self.stdin
                .write_all(line.as_bytes())
                .await
                .map_err(|e| AgentError::unreachable(self.source_kind.clone(), "stdin", e))?;
            self.stdin
                .flush()
                .await
                .map_err(|e| AgentError::unreachable(self.source_kind.clone(), "stdin", e))
        })
    }

    fn next(&mut self) -> BoxFuture<'_, Result<AgentEvent, AgentError>> {
        Box::pin(async move {
            if self.closed {
                return Ok(AgentEvent::Closed { reason: None });
            }
            // One line per call: a `next()` returns after a single parsed
            // event, so a dropped future (as `select!` does) loses nothing —
            // the reader's buffer lives in `self`.
            match self.stdout.next_line().await {
                Ok(Some(line)) => {
                    let event = self.harness.parse_line(&line);
                    let mapped = self.map_event(event);
                    if let AgentEvent::Started { .. } = &mapped {
                        self.started = true;
                    }
                    Ok(mapped)
                }
                Ok(None) => {
                    // The child closed stdout: read its exit and report it.
                    self.closed = true;
                    let status = self.child.wait().await.ok();
                    let reason = match status.and_then(|s| s.code()) {
                        Some(code) if code != 0 => {
                            let stderr = drain_stderr(&mut self.stderr).await;
                            Some(format!("exited {code}: {stderr}"))
                        }
                        _ => None,
                    };
                    Ok(AgentEvent::Closed { reason })
                }
                Err(e) => {
                    self.closed = true;
                    Err(AgentError::unreachable(
                        self.source_kind.clone(),
                        "stdout",
                        e,
                    ))
                }
            }
        })
    }

    fn interrupt(&mut self) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            // The CLI's own turn cannot be cancelled without killing it, which
            // is what `interrupt` already means for a supervisor `Running`.
            self.stop().await;
            Ok(())
        })
    }

    fn close(&mut self) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            self.closed = true;
            self.stop().await;
            Ok(())
        })
    }
}

/// Read whatever a dying child wrote to stderr, for the reason it exited.
async fn drain_stderr(stderr: &mut Option<tokio::process::ChildStderr>) -> String {
    use tokio::io::AsyncReadExt;
    let Some(stderr) = stderr.as_mut() else {
        return String::new();
    };
    let mut buf = Vec::new();
    let _ = stderr.read_to_end(&mut buf).await;
    let text = String::from_utf8_lossy(&buf);
    text.lines().rev().take(3).collect::<Vec<_>>().join("; ")
}

/// Classify a child that exited during startup — the `AgentError` counterpart
/// of the harness's [`StartupFailure`], so a caller that only knows [`Agent`]
/// still gets a distinguishable "needs auth".
pub fn agent_error_from_startup(kind: &str, failure: StartupFailure) -> AgentError {
    match failure {
        StartupFailure::NeedsAuth => AgentError::NeedsAuth {
            kind: kind.to_string(),
            reason: "the CLI has no usable credentials".into(),
        },
        StartupFailure::Misconfigured(reason) => AgentError::Misconfigured {
            kind: kind.to_string(),
            reason,
        },
    }
}

/// The registry of coding-agent CLIs the engine carries, keyed by source kind.
///
/// It reports what the build *has a driver for* (`harness::has_driver`), which
/// is the same question node creation and `GET /v1/engine` ask — so a client
/// that saw `claude-cli` advertised can resolve it here.
pub struct EngineAgents;

impl EngineAgents {
    /// The harnesses this build can drive, as source kinds.
    pub fn available() -> Vec<&'static str> {
        wheel_board::Harness::ALL
            .into_iter()
            .filter(|h| crate::harness::has_driver(*h))
            .map(source_kind)
            .collect()
    }

    /// Whether this build has a driver for a source kind.
    pub fn has(kind: &str) -> bool {
        harness_for_source_kind(kind)
            .map(crate::harness::has_driver)
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::claude::ProgramDriver;
    use wheel_board::{AgentConfig, Node, NodeConfig, Position};

    fn scratch(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "wheel-harness-agent-{tag}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Written by a child, not by this process. A writable descriptor held here
    /// is inherited by whatever another test forks meanwhile, and until that
    /// execs, running the stub fails with "Text file busy".
    fn write_stub(path: &std::path::Path, body: &str) {
        use std::io::Write as _;
        let mut writer = std::process::Command::new("sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(path)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = writer.stdin.take().unwrap();
        input.write_all(body.as_bytes()).unwrap();
        drop(input);
        assert!(writer.wait().unwrap().success());
    }

    /// A `HarnessAgent` driving one of the QA fake binaries, spawn-built the
    /// way the supervisor builds a child (`child_command` + the harness's
    /// argv/env), so this exercises the real spawn path.
    fn agent_over(program: String, spec: SpawnSpec) -> HarnessAgent {
        let harness: Arc<dyn Harness> = Arc::new(ProgramDriver(program.clone()));
        let program_for_build = program.clone();
        let harness_for_build = harness.clone();
        let run_as = NodeUid::for_slot(0).unwrap();
        let build: SpawnBuilder = Arc::new(move |spec: &SpawnSpec| {
            let mut cmd = crate::supervisor::child_command(&program_for_build, run_as, &spec.cwd);
            cmd.args(harness_for_build.argv(spec));
            for (k, v) in harness_for_build.env(spec) {
                cmd.env(k, v);
            }
            cmd.stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            cmd
        });
        HarnessAgent::new(harness, wheel_board::Harness::Claude, spec, build, run_as)
    }

    fn spec_for(dir: &std::path::Path) -> SpawnSpec {
        let prompt_file = dir.join("prompt.txt");
        std::fs::write(&prompt_file, "test").unwrap();
        SpawnSpec {
            run_as: wheel_kernel::spawn::NodeUid::for_slot(0).unwrap(),
            prompt: None,
            mcp_servers: None,
            node_id: uuid::Uuid::nil(),
            node_name: "worker".into(),
            model: None,
            prompt_file,
            mcp_config: None,
            resume: None,
            config_dir: dir.to_path_buf(),
            cwd: dir.to_path_buf(),
        }
    }

    #[tokio::test]
    async fn a_harness_agent_drives_a_real_child_end_to_end() {
        let dir = scratch("happy");
        std::fs::write(dir.join("fake.json"), "{}").unwrap();
        let program =
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../qa/harness/fake-claude").to_string();
        let agent = agent_over(program, spec_for(&dir));

        let mut session = agent.open(None).await.unwrap();
        // First event: Started with a session id.
        let started = loop {
            match session.next().await.unwrap() {
                AgentEvent::Started { session_id } => break session_id,
                AgentEvent::Closed { .. } => panic!("child exited before starting"),
                _ => continue,
            }
        };
        assert!(!started.is_empty());

        session.send(AgentTurn::user("hello there")).await.unwrap();
        // Drive to a Complete.
        loop {
            match session.next().await.unwrap() {
                AgentEvent::Complete { is_error, .. } => {
                    assert!(!is_error);
                    break;
                }
                AgentEvent::Closed { reason } => panic!("child exited early: {reason:?}"),
                _ => continue,
            }
        }
        session.close().await.unwrap();
    }

    /// `ask` drives the whole open/send/read/close loop against a real child.
    #[tokio::test]
    async fn a_harness_agent_answers_ask() {
        let dir = scratch("ask");
        std::fs::write(dir.join("fake.json"), "{}").unwrap();
        let program =
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../qa/harness/fake-claude").to_string();
        let agent = agent_over(program, spec_for(&dir));
        let reply = agent.ask(AgentTurn::user("say hi")).await.unwrap();
        assert!(reply.session_id.is_some());
    }

    /// A program that exits immediately is `Closed`, not a hang — the fault
    /// mode that would otherwise stall a caller forever.
    #[tokio::test]
    async fn a_child_that_exits_at_once_is_reported_as_closed() {
        let dir = scratch("early-exit");
        let program = dir.join("exit-now.sh");
        write_stub(&program, "#!/bin/sh\nexit 1\n");
        let agent = agent_over(program.display().to_string(), spec_for(&dir));
        let mut session = agent.open(None).await.unwrap();
        // The first event is Closed (with a reason, since it exited non-zero),
        // never a hang.
        match session.next().await.unwrap() {
            AgentEvent::Closed { reason } => assert!(reason.is_some(), "a non-zero exit names it"),
            other => panic!("expected Closed, got {other:?}"),
        }
        // A second call reports Closed again, not an error.
        assert!(matches!(
            session.next().await.unwrap(),
            AgentEvent::Closed { .. }
        ));
    }

    /// `interrupt` kills the child, and `close` is idempotent afterwards.
    #[tokio::test]
    async fn interrupt_then_close_is_idempotent() {
        let dir = scratch("interrupt");
        std::fs::write(dir.join("fake.json"), "{}").unwrap();
        let program =
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../qa/harness/fake-claude").to_string();
        let agent = agent_over(program, spec_for(&dir));
        let mut session = agent.open(None).await.unwrap();
        let _ = session.next().await.unwrap(); // Started
        session.interrupt().await.unwrap();
        session.close().await.unwrap();
        session.close().await.unwrap();
    }

    /// A rate-limit line from the CLI surfaces as `Unknown` carrying the
    /// status, not as a fabricated turn-complete. Driven through a mock harness
    /// so the mapping is asserted directly, independent of what the QA fake
    /// chooses to emit.
    #[tokio::test]
    async fn a_rate_limit_line_surfaces_as_unknown_not_a_turn() {
        struct RateLimitHarness;
        impl Harness for RateLimitHarness {
            fn program(&self) -> &str {
                "true"
            }
            fn argv(&self, _spec: &SpawnSpec) -> Vec<std::ffi::OsString> {
                Vec::new()
            }
            fn env(&self, _spec: &SpawnSpec) -> Vec<(String, String)> {
                Vec::new()
            }
            fn encode_turn(&self, envelope: &str) -> String {
                format!("{envelope}\n")
            }
            fn parse_line(&self, _line: &str) -> HarnessEvent {
                HarnessEvent::RateLimit {
                    session_id: Some("s".into()),
                    status: "allowed_warning".into(),
                    window: Some("seven_day".into()),
                    utilization: Some(0.7),
                    resets_at: Some(1789146000),
                }
            }
            fn classify_startup_failure(&self, _c: Option<i32>, _e: &str) -> StartupFailure {
                StartupFailure::Misconfigured("none".into())
            }
        }

        // A `cat` child so the process is live and answers a line to stdout.
        let dir = scratch("ratelimit");
        let harness: Arc<dyn Harness> = Arc::new(RateLimitHarness);
        let run_as = NodeUid::for_slot(0).unwrap();
        let build: SpawnBuilder = {
            let h = harness.clone();
            Arc::new(move |spec: &SpawnSpec| {
                let mut cmd = crate::supervisor::child_command("cat", run_as, &spec.cwd);
                let _ = h.argv(spec);
                cmd.stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null());
                cmd
            })
        };
        let agent = HarnessAgent::new(
            harness,
            wheel_board::Harness::Claude,
            spec_for(&dir),
            build,
            run_as,
        );
        let mut session = agent.open(None).await.unwrap();
        // `cat` echoes the turn back, and the mock parses every line as a
        // RateLimit event — which must map to `Unknown`, not a turn.
        session.send(AgentTurn::user("go")).await.unwrap();
        let event = session.next().await.unwrap();
        match event {
            AgentEvent::Unknown { raw } => {
                assert!(raw.contains("rate_limit"), "{raw}");
                assert!(raw.contains("allowed_warning"), "{raw}");
            }
            other => panic!("a rate-limit must be Unknown, got {other:?}"),
        }
        session.close().await.unwrap();
    }

    /// The adapter reports the harness's source kind, so an agent node that
    /// declares one resolves here.
    #[test]
    fn a_harness_agent_names_its_source() {
        let dir = scratch("source");
        let spec = spec_for(&dir);
        let agent = agent_over("claude".into(), spec);
        assert_eq!(agent.source().kind, "claude-cli");
        assert_eq!(agent.kind(), "harness");
        assert_eq!(
            harness_for_source_kind(&agent.source().kind),
            Some(wheel_board::Harness::Claude)
        );
    }

    /// A node that names an agent source kind resolves to the registered
    /// implementation — the loop the engine closes between the board and the
    /// registry.
    #[test]
    fn a_node_type_that_names_a_kind_resolves_in_the_registry() {
        let dir = scratch("registry");
        let spec = spec_for(&dir);
        let agent = agent_over("claude".into(), spec);
        let ex = wheel_core::Extensions::builder()
            .agent("harness", Arc::new(agent))
            .build();
        let resolved = ex.agent_for_source_kind("claude-cli").unwrap();
        assert_eq!(resolved.source().kind, "claude-cli");
        let _ = Node::new(
            uuid::Uuid::new_v4(),
            "w".parse().unwrap(),
            Position::default(),
            NodeConfig::Agent(AgentConfig::default()),
        );
    }

    #[test]
    fn a_harness_maps_to_a_cli_source_kind_and_back() {
        assert_eq!(source_kind(wheel_board::Harness::Claude), "claude-cli");
        assert_eq!(source_kind(wheel_board::Harness::Codex), "codex-cli");
        assert_eq!(
            harness_for_source_kind("claude-cli"),
            Some(wheel_board::Harness::Claude)
        );
        assert_eq!(harness_for_source_kind("openai"), None);
    }

    #[test]
    fn the_engine_advertises_exactly_the_harnesses_it_can_drive() {
        let available = EngineAgents::available();
        for h in wheel_board::Harness::ALL {
            assert_eq!(
                EngineAgents::has(source_kind(h)),
                crate::harness::has_driver(h),
                "{h}"
            );
        }
        assert!(available.contains(&"claude-cli"), "{available:?}");
        assert!(
            !EngineAgents::has("openai"),
            "no HTTP agent is registered as a CLI"
        );
    }

    #[test]
    fn a_startup_failure_becomes_a_distinguishable_agent_error() {
        let needs_auth = agent_error_from_startup("claude-cli", StartupFailure::NeedsAuth);
        assert!(matches!(needs_auth, AgentError::NeedsAuth { .. }));
        let misconfig = agent_error_from_startup(
            "claude-cli",
            StartupFailure::Misconfigured("bad flag".into()),
        );
        assert!(matches!(misconfig, AgentError::Misconfigured { .. }));
    }
}
