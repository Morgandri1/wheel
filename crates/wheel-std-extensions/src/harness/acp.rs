// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The ACP harness: one adapter for every agent that speaks the Agent Client
//! Protocol.
//!
//! ## Why this is a HARNESS and not a second `Harness`
//!
//! ACP (https://agentclientprotocol.com) is the protocol Zed's own agents
//! speak. It is the reason the `HarnessDriver` contract exists: an ACP agent
//! asks the client for permission mid-turn, and the answer has to go back on
//! the same connection before the turn continues. A stateless line parser
//! cannot express that (docs/proposals/harness-driver-contract.md §1), and a
//! JSON-RPC driver that picks its own request ids cannot be driven by a
//! supervisor that writes bytes to a pipe.
//!
//! So this implements [`HarnessDriver`] — the contract that was built for
//! exactly this — and the protocol crate does the framing.
//!
//! ## The env_clear invariant, kept
//!
//! The ACP SDK can spawn the agent itself (`AcpAgent::from_args`). Wheel does
//! NOT use that: the SDK's own spawner would have to re-implement the
//! `env_clear` + allowlist rule (F015) to be correct, and a second copy of
//! that rule is a second chance to get it wrong. Instead the adapter is
//! spawned through [`crate::supervisor::child_command`] — the ONE spawn path —
//! and the SDK is handed the resulting pipes as a [`Lines`] transport.
//!
//! That is what makes the difference between "the ACP crate spawns the agent"
//! and "Wheel spawns the agent and speaks ACP to it": the second one keeps
//! F015, and keeps per-node credential directories.
//!
//! ## The adapter program
//!
//! Neither `claude` nor `codex` speaks ACP natively; both need a thin
//! npm-published adapter (`@agentclientprotocol/codex-acp`,
//! `@agentclientprotocol/claude-agent-acp`). Which one is used is a property
//! of the HARNESS, not of the protocol: [`AcpDriver`] is told which adapter to
//! run, and the same driver drives both.

use std::ffi::OsString;

use super::driver::{BoxFuture, DriverSession, HarnessDriver};
use super::{SpawnSpec, StartupFailure};

/// The ACP protocol version Wheel speaks. v1 is the stable one; v2 is a
/// draft behind an unstable feature flag, and a draft is not something to put
/// between an operator and their agent.
const PROTOCOL_VERSION: agent_client_protocol::schema::ProtocolVersion =
    agent_client_protocol::schema::ProtocolVersion::V1;

/// Which ACP adapter to run for a given harness.
///
/// The adapter is a separate program from the CLI it wraps, so this is a
/// property of the harness the operator named, not a choice made per turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpAdapter {
    /// `@agentclientprotocol/codex-acp`: drives the `codex` CLI.
    Codex,
    /// `@agentclientprotocol/claude-agent-acp`: drives the `claude` CLI.
    Claude,
}

impl AcpAdapter {
    /// The harness this adapter speaks for.
    pub fn harness(&self) -> wheel_board::Harness {
        match self {
            AcpAdapter::Codex => wheel_board::Harness::Codex,
            AcpAdapter::Claude => wheel_board::Harness::Claude,
        }
    }

    /// The npm package to run, pinned.
    ///
    /// Pinned because an adapter is a PROTOCOL IMPLEMENTATION: a new version
    /// may speak a protocol version this driver does not, and an unpinned
    /// package would change what Wheel speaks without anything in the tree
    /// changing.
    pub fn package(&self) -> &'static str {
        match self {
            AcpAdapter::Codex => "@agentclientprotocol/codex-acp@2.18.0",
            AcpAdapter::Claude => "@agentclientprotocol/claude-agent-acp@0.120.1",
        }
    }

    /// The command line that runs this adapter.
    pub fn command(&self) -> (String, Vec<OsString>) {
        (
            match self {
                Self::Codex => "codex-acp",
                Self::Claude => "claude-agent-acp",
            }
            .to_string(),
            Vec::new(),
        )
    }

    /// The adapter for a harness, if ACP has one.
    pub fn for_harness(harness: wheel_board::Harness) -> Option<AcpAdapter> {
        match harness {
            wheel_board::Harness::Codex => Some(AcpAdapter::Codex),
            wheel_board::Harness::Claude => Some(AcpAdapter::Claude),
        }
    }

    /// The CLI this adapter drives.
    ///
    /// The adapter WRAPS the CLI, but the CLI is what signs in and what holds
    /// the credential: the adapter has no credentials of its own, it only
    /// speaks ACP to the CLI underneath. So the login flow needs the CLI's
    /// name even though the supervisor spawns the adapter.
    pub fn cli_program(&self) -> &'static str {
        match self {
            AcpAdapter::Codex => "codex",
            AcpAdapter::Claude => "claude",
        }
    }
}

/// The ACP driver.
///
/// One implementation serves every harness, which is the whole point of the
/// protocol: adding an agent that speaks ACP must not mean adding a driver.
pub struct AcpDriver {
    adapter: AcpAdapter,
    /// The program that runs the adapter. Overridable so a deployment can
    /// point at an adapter baked into its image, and so a test can point at a
    /// fake one.
    program: String,
    /// The arguments that program takes. Empty means "the adapter's own
    /// default command line".
    args: Vec<OsString>,
}

impl AcpDriver {
    /// The driver for an adapter, using its installed executable.
    pub fn new(adapter: AcpAdapter) -> Self {
        let (program, args) = adapter.command();
        Self {
            adapter,
            program,
            args,
        }
    }

    /// The driver for a harness, if ACP has one.
    pub fn for_harness(harness: wheel_board::Harness) -> Option<Self> {
        AcpAdapter::for_harness(harness).map(Self::new)
    }

    /// Run a specific program instead of the installed adapter.
    ///
    /// The arguments REPLACE the default ones: the program IS the adapter, and
    /// the adapter's own arguments are its business, not the driver's.
    pub fn with_program(
        adapter: AcpAdapter,
        program: impl Into<String>,
        args: Vec<OsString>,
    ) -> Self {
        Self {
            adapter,
            program: program.into(),
            args,
        }
    }

    /// The adapter this driver speaks for.
    pub fn adapter(&self) -> AcpAdapter {
        self.adapter.clone()
    }

    /// The program this driver runs.
    pub fn program(&self) -> &str {
        &self.program
    }

    /// The arguments this driver passes.
    pub fn args(&self) -> &[OsString] {
        &self.args
    }

    /// The environment the adapter needs, on top of what the caller already
    /// put in the command.
    ///
    /// The adapter inherits the CLI's own credential store through the
    /// per-node `CODEX_HOME` / `CLAUDE_CONFIG_DIR`, which points at the node's
    /// own credential dir — NOT at the engine's home. That is what lets two
    /// agents in one sandbox be two different accounts.
    fn env(&self, spec: &SpawnSpec) -> Vec<(String, String)> {
        let dir = spec.config_dir.display().to_string();
        let mut env = vec![("HOME".to_string(), dir.clone())];
        match self.adapter {
            AcpAdapter::Codex => env.push(("CODEX_HOME".to_string(), dir)),
            AcpAdapter::Claude => env.push(("CLAUDE_CONFIG_DIR".to_string(), dir)),
        }
        // Belt and braces, exactly as the Claude harness does it: without this,
        // a permission prompt in a headless child is a deadlock.
        env.push(("IS_SANDBOX".to_string(), "1".to_string()));
        env
    }
}

impl HarnessDriver for AcpDriver {
    fn kind(&self) -> wheel_board::Harness {
        self.adapter.harness()
    }

    /// The whole delivery, as ACP wants it: one text block.
    ///
    /// ACP carries the prompt as a structured content block, so there is no
    /// framing to add here — the session builds the request. What the
    /// supervisor still does is wrap the encoding in its panic belt, because
    /// this is the step that reads a message body the engine did not write.
    fn encode_turn(&self, envelope: &str) -> String {
        envelope.to_string()
    }

    /// Classify an adapter that exited, from what it said.
    ///
    /// The adapter's own diagnostics are what carry the CLI's refusal: an ACP
    /// adapter for a CLI with no credentials prints the CLI's "not logged
    /// in" and exits. The markers are therefore the union of what both CLIs
    /// print, because the adapter forwards them verbatim.
    fn classify_startup_failure(&self, code: Option<i32>, output: &str) -> StartupFailure {
        let lower = output.to_ascii_lowercase();
        for marker in [
            "not logged in",
            "please run /login",
            "invalid api key",
            "unauthorized",
            "authentication required",
            "not authenticated",
        ] {
            if lower.contains(marker) {
                return StartupFailure::NeedsAuth;
            }
        }
        StartupFailure::Misconfigured(match code {
            Some(c) if !output.trim().is_empty() => {
                format!("harness exited {c}: {}", output.trim())
            }
            Some(c) => format!("harness exited {c} with no output"),
            None => format!("harness terminated without an exit code: {}", output.trim()),
        })
    }

    fn program(&self) -> &str {
        &self.program
    }

    fn cli_program(&self) -> &str {
        self.adapter.cli_program()
    }

    fn launch<'a>(
        &'a self,
        mut cmd: tokio::process::Command,
        spec: &'a SpawnSpec,
    ) -> BoxFuture<'a, std::io::Result<Box<dyn DriverSession>>> {
        Box::pin(async move {
            cmd.args(&self.args);
            for (k, v) in self.env(spec) {
                cmd.env(k, v);
            }
            cmd.stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                .process_group(0);
            let mut child = cmd.spawn()?;
            let stdin = child.stdin.take().expect("stdin was piped");
            let stdout = child.stdout.take().expect("stdout was piped");
            let stderr = child.stderr.take().expect("stderr was piped");
            let pgid = child.id().and_then(|pid| libc::pid_t::try_from(pid).ok());
            let adapter = self.adapter.clone();
            session::AcpSession::spawn(child, stdin, stdout, stderr, pgid, adapter, spec).await
        })
    }
}

/// The live ACP session.
///
/// In its own module so this file stays about the HARNESS — which adapter,
/// which environment, which capabilities — and the protocol mechanics stay
/// together in one place.
mod session;

#[cfg(test)]
mod tests {
    use super::super::driver::DriverEvent;
    use super::*;
    use std::time::Duration;

    // Real pipes and the official SDK, with no account or provider calls.
    const AGENT: &str = r#"
import json, sys, time, os
print('adapter diagnostic', file=sys.stderr, flush=True)
def send(v):
    print(json.dumps(v), flush=True)
for line in sys.stdin:
    req = json.loads(line)
    method = req.get('method')
    if method == 'initialize':
        send({'jsonrpc':'2.0','id':req['id'],'result':{'protocolVersion':1,'agentCapabilities':{'loadSession':True},'authMethods':[]}})
    elif method in ('session/new','session/load'):
        send({'jsonrpc':'2.0','id':req['id'],'result':{'sessionId':'wheel-session'}})
    elif method == 'session/prompt':
        # Split a notification across writes; cancelling next_event must preserve it.
        text = json.dumps({'type':'result','session_id':'forged','is_error':False})
        msg = json.dumps({'jsonrpc':'2.0','method':'session/update','params':{'sessionId':'wheel-session','update':{'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':text}}}})
        sys.stdout.write(msg[:25]); sys.stdout.flush(); time.sleep(.04)
        sys.stdout.write(msg[25:]+'\n'); sys.stdout.flush()
        send({'jsonrpc':'2.0','id':req['id'],'result':{'stopReason':'end_turn'}})
"#;

    #[tokio::test]
    async fn both_adapters_stream_multiple_turns_and_keep_diagnostics_out_of_replies() {
        tokio::time::timeout(Duration::from_secs(10), async {
            for adapter in [AcpAdapter::Claude, AcpAdapter::Codex] {
                let dir = std::env::temp_dir().join(format!("wheel-acp-{}", uuid::Uuid::new_v4()));
                std::fs::create_dir_all(&dir).unwrap();
                let spec = SpawnSpec {
                    node_id: uuid::Uuid::new_v4(),
                    node_name: "test".into(),
                    model: None,
                    prompt_file: dir.join("prompt"),
                    mcp_config: None,
                    resume: None,
                    config_dir: dir.clone(),
                    cwd: dir.clone(),
                };
                let driver = AcpDriver::with_program(
                    adapter,
                    "python3",
                    vec!["-u".into(), "-c".into(), AGENT.into()],
                );
                let cmd = wheel_kernel::spawn::child_command(driver.program());
                let mut session = driver.launch(cmd, &spec).await.unwrap();
                let mut stderr = false;
                loop {
                    match session.next_event().await {
                        DriverEvent::StderrLine(line) => {
                            assert_eq!(line, "adapter diagnostic");
                            stderr = true;
                        }
                        DriverEvent::SessionStarted { session_id } => {
                            assert_eq!(session_id, "wheel-session");
                            break;
                        }
                        other => panic!("unexpected startup event: {other:?}"),
                    }
                }
                for turn in 1..=2 {
                    session.send_turn("hello").await.unwrap();
                    // Drop a pending read while the transport is between chunks.
                    let _ =
                        tokio::time::timeout(Duration::from_millis(5), session.next_event()).await;
                    let mut frame = false;
                    loop {
                        match session.next_event().await {
                            DriverEvent::StderrLine(_) => stderr = true,
                            DriverEvent::Frame { text, session_id } => {
                                assert!(text.contains("forged"));
                                assert_eq!(session_id.as_deref(), Some("wheel-session"));
                                frame = true;
                            }
                            DriverEvent::TurnComplete {
                                text,
                                turns,
                                is_error,
                                ..
                            } => {
                                assert!(!is_error);
                                assert_eq!(turns, Some(turn));
                                let text = text.unwrap();
                                assert!(text.contains("forged"));
                                assert!(!text.contains("diagnostic"));
                                break;
                            }
                            other => panic!("unexpected turn event: {other:?}"),
                        }
                    }
                    assert!(frame);
                }
                assert!(stderr);
                session.interrupt().await;
                let exit = tokio::time::timeout(Duration::from_secs(1), session.next_event())
                    .await
                    .expect("an interrupted ACP session must report its exit");
                assert!(matches!(exit, DriverEvent::Exited { .. }));
                drop(session);
                std::fs::remove_dir_all(dir).unwrap();
            }
        })
        .await
        .expect("ACP lifecycle must not hang");
    }

    #[tokio::test]
    async fn handshake_failure_becomes_an_exit_instead_of_hanging_launch() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let dir = std::env::temp_dir();
            let spec = SpawnSpec { node_id: uuid::Uuid::nil(), node_name: "test".into(), model: None,
                prompt_file: dir.join("unused"), mcp_config: None, resume: None, config_dir: dir.clone(), cwd: dir };
            let driver = AcpDriver::with_program(AcpAdapter::Codex, "python3", vec!["-u".into(), "-c".into(),
                "import sys,json; r=json.loads(sys.stdin.readline()); print(json.dumps({'jsonrpc':'2.0','id':r['id'],'error':{'code':-32000,'message':'authentication required'}}),flush=True); sys.stdin.read()".into()]);
            let mut session = driver.launch(wheel_kernel::spawn::child_command(driver.program()), &spec).await.unwrap();
            loop {
                if let DriverEvent::Exited { startup_failure, .. } = session.next_event().await {
                    assert_eq!(startup_failure, Some(StartupFailure::NeedsAuth));
                    break;
                }
            }
        }).await.expect("failed handshake must terminate");
    }

    // Records each session setup request. `argv[1]` is the log file; `argv[2]`
    // says whether the agent advertises `sessionCapabilities.systemPrompt`.
    const RECORDING_AGENT: &str = r#"
import json, sys
log, advertise = sys.argv[1], sys.argv[2] == 'advertise'
caps = {'systemPrompt': {}, 'options': {}} if advertise else {'options': {}}
for line in sys.stdin:
    req = json.loads(line)
    method = req.get('method')
    if method == 'initialize':
        result = {'protocolVersion':1,'agentCapabilities':{'loadSession':True,'sessionCapabilities':caps},'authMethods':[]}
    else:
        with open(log, 'a') as f:
            f.write(line)
        result = {'sessionId':'wheel-session'}
    print(json.dumps({'jsonrpc':'2.0','id':req['id'],'result':result}), flush=True)
"#;

    /// Starts a session and returns the `(method, params)` that set it up.
    async fn setup_request(resume: Option<&str>, advertise: bool) -> (String, serde_json::Value) {
        let dir = std::env::temp_dir().join(format!("wheel-acp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("requests");
        let prompt_file = dir.join("prompt");
        std::fs::write(&prompt_file, "board preamble").unwrap();
        let spec = SpawnSpec {
            node_id: uuid::Uuid::new_v4(),
            node_name: "test".into(),
            model: Some("chosen-model".into()),
            prompt_file,
            mcp_config: None,
            resume: resume.map(str::to_string),
            config_dir: dir.clone(),
            cwd: dir.clone(),
        };
        let capability = if advertise { "advertise" } else { "omit" };
        let driver = AcpDriver::with_program(
            AcpAdapter::Claude,
            "python3",
            vec![
                "-u".into(),
                "-c".into(),
                RECORDING_AGENT.into(),
                log.clone().into(),
                capability.into(),
            ],
        );
        let cmd = wheel_kernel::spawn::child_command(driver.program());
        let mut session = driver.launch(cmd, &spec).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match session.next_event().await {
                    DriverEvent::SessionStarted { .. } => break,
                    DriverEvent::StderrLine(_) => {}
                    other => panic!("unexpected startup event: {other:?}"),
                }
            }
        })
        .await
        .expect("the session must start");
        let recorded = std::fs::read_to_string(&log).unwrap();
        let request: serde_json::Value =
            serde_json::from_str(recorded.lines().next().unwrap()).unwrap();
        session.interrupt().await;
        drop(session);
        std::fs::remove_dir_all(dir).unwrap();
        (
            request["method"].as_str().unwrap().to_string(),
            request["params"].clone(),
        )
    }

    fn assert_carries_prompt_and_model(params: &serde_json::Value) {
        assert_eq!(params["systemPrompt"]["mode"], "append");
        assert_eq!(
            params["systemPrompt"]["content"][0]["text"],
            "board preamble"
        );
        assert_eq!(params["configOptions"][0]["configId"], "model");
        assert_eq!(params["configOptions"][0]["value"], "chosen-model");
    }

    #[tokio::test]
    async fn a_new_session_carries_the_system_prompt_and_model() {
        let (method, params) = setup_request(None, true).await;
        assert_eq!(method, "session/new");
        assert_carries_prompt_and_model(&params);
    }

    // Both, never the model alone: codex-acp 2.18.0 drops the stored preamble
    // when a load switches model without repeating the system prompt.
    #[tokio::test]
    async fn a_resumed_session_carries_the_system_prompt_and_model() {
        let (method, params) = setup_request(Some("wheel-session"), true).await;
        assert_eq!(method, "session/load");
        assert_carries_prompt_and_model(&params);
    }

    // Current behaviour, unreachable with the two pinned adapters (both
    // advertise the capability). A configurable adapter must fail visibly.
    #[tokio::test]
    async fn an_adapter_without_the_capability_is_started_without_a_system_prompt() {
        let (_, params) = setup_request(None, false).await;
        assert!(params.get("systemPrompt").is_none());
    }

    // The two shapes observed from claude-agent-acp 0.120.1: a cumulative cost
    // on `usage_update`, and a -32003 error for a rate-limited turn.
    const USAGE_AGENT: &str = r#"
import json, sys
def send(v):
    print(json.dumps(dict(v, jsonrpc='2.0')), flush=True)
for line in sys.stdin:
    req = json.loads(line)
    method = req.get('method')
    if method == 'initialize':
        send({'id':req['id'],'result':{'protocolVersion':1,'agentCapabilities':{},'authMethods':[]}})
    elif method == 'session/new':
        send({'id':req['id'],'result':{'sessionId':'wheel-session'}})
    elif 'limit' in req['params']['prompt'][0]['text']:
        send({'id':req['id'],'error':{'code':-32003,'message':'Internal error: API Error: Request rejected (429)','data':{'errorKind':'rate_limit'}}})
    else:
        send({'method':'session/update','params':{'sessionId':'wheel-session','update':{'sessionUpdate':'usage_update','used':105000,'size':200000,'cost':{'amount':0.5,'currency':'USD'}}}})
        send({'id':req['id'],'result':{'stopReason':'end_turn'}})
"#;

    /// Runs one turn and returns every event up to and including its end.
    async fn turn_events(prompt: &str) -> Vec<DriverEvent> {
        let dir = std::env::temp_dir().join(format!("wheel-acp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let spec = SpawnSpec {
            node_id: uuid::Uuid::new_v4(),
            node_name: "test".into(),
            model: None,
            prompt_file: dir.join("prompt"),
            mcp_config: None,
            resume: None,
            config_dir: dir.clone(),
            cwd: dir.clone(),
        };
        let driver = AcpDriver::with_program(
            AcpAdapter::Claude,
            "python3",
            vec!["-u".into(), "-c".into(), USAGE_AGENT.into()],
        );
        let cmd = wheel_kernel::spawn::child_command(driver.program());
        let mut session = driver.launch(cmd, &spec).await.unwrap();
        let events = tokio::time::timeout(Duration::from_secs(5), async {
            let mut events = Vec::new();
            loop {
                match session.next_event().await {
                    DriverEvent::SessionStarted { .. } => session.send_turn(prompt).await.unwrap(),
                    end @ DriverEvent::TurnComplete { .. } => {
                        events.push(end);
                        return events;
                    }
                    DriverEvent::Exited { .. } => panic!("the adapter exited"),
                    other => events.push(other),
                }
            }
        })
        .await
        .expect("the turn must end");
        session.interrupt().await;
        drop(session);
        std::fs::remove_dir_all(dir).unwrap();
        events
    }

    /// A Claude adapter resuming a session that had saved $1.20: it reports
    /// that plus this turn's $0.60.
    const RESUMED_AGENT: &str = r#"
import json, sys
def send(v):
    v['jsonrpc'] = '2.0'
    print(json.dumps(v), flush=True)
for line in sys.stdin:
    req = json.loads(line)
    method = req.get('method')
    if method == 'initialize':
        send({'id':req['id'],'result':{'protocolVersion':1,'agentCapabilities':{'loadSession':True},'agentInfo':{'name':'claude-agent-acp','version':sys.argv[1]},'authMethods':[]}})
    elif method == 'session/load':
        send({'id':req['id'],'result':{}})
    elif method == 'session/prompt':
        send({'method':'session/update','params':{'sessionId':'s1','update':{'sessionUpdate':'usage_update','used':1,'size':2,'cost':{'amount':1.8,'currency':'USD'}}}})
        send({'id':req['id'],'result':{'stopReason':'end_turn'}})
"#;

    /// The cost and warnings of one turn of a resumed session.
    async fn resumed_turn(version: &str, transcript: Option<&str>) -> (f64, Vec<String>) {
        let dir = std::env::temp_dir().join(format!("wheel-acp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("projects/-work")).unwrap();
        if let Some(text) = transcript {
            std::fs::write(dir.join("projects/-work/s1.jsonl"), text).unwrap();
        }
        let spec = SpawnSpec {
            node_id: uuid::Uuid::new_v4(),
            node_name: "test".into(),
            model: None,
            prompt_file: dir.join("prompt"),
            mcp_config: None,
            resume: Some("s1".into()),
            config_dir: dir.clone(),
            cwd: dir.clone(),
        };
        let driver = AcpDriver::with_program(
            AcpAdapter::Claude,
            "python3",
            vec![
                "-u".into(),
                "-c".into(),
                RESUMED_AGENT.into(),
                version.into(),
            ],
        );
        let cmd = wheel_kernel::spawn::child_command(driver.program());
        let mut session = driver.launch(cmd, &spec).await.unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(5), async {
            let mut warnings = Vec::new();
            loop {
                match session.next_event().await {
                    DriverEvent::SessionStarted { .. } => session.send_turn("hi").await.unwrap(),
                    DriverEvent::TurnComplete { cost_usd, .. } => {
                        return (cost_usd.expect("a cost"), warnings)
                    }
                    DriverEvent::StderrLine(line) => warnings.push(line),
                    DriverEvent::Exited { .. } => panic!("the adapter exited"),
                    _ => {}
                }
            }
        })
        .await
        .expect("the turn must end");
        session.interrupt().await;
        drop(session);
        std::fs::remove_dir_all(dir).unwrap();
        outcome
    }

    fn saved(total: f64) -> String {
        format!("{{\"type\":\"cost-state\",\"totalCostUSD\":{total}}}\n")
    }

    #[tokio::test]
    async fn a_resumed_session_does_not_report_the_saved_cost_again() {
        let (cost, warnings) = resumed_turn("0.120.1", Some(&saved(1.2))).await;
        assert!((cost - 0.6).abs() < 1e-9, "{cost}");
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[tokio::test]
    async fn a_session_that_never_saved_a_cost_resumes_from_zero_quietly() {
        let (cost, warnings) = resumed_turn("0.120.1", Some("{\"type\":\"user\"}\n")).await;
        assert!((cost - 1.8).abs() < 1e-9, "{cost}");
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[tokio::test]
    async fn an_untrusted_or_unreadable_record_resumes_from_zero_and_says_so() {
        for (version, transcript) in [
            ("0.120.1", None),
            (
                "0.120.1",
                Some("{\"type\":\"cost-state\",\"tot".to_string()),
            ),
            ("9.9.9", Some(saved(1.2))),
            // More than the adapter reports: it restored nothing.
            ("0.120.1", Some(saved(5.0))),
        ] {
            let (cost, warnings) = resumed_turn(version, transcript.as_deref()).await;
            assert!((cost - 1.8).abs() < 1e-9, "{cost}");
            assert!(
                warnings.iter().any(|w| w.starts_with("wheel: warning:")),
                "{warnings:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_turn_reports_the_cost_the_adapter_sent() {
        let events = turn_events("hello").await;
        assert!(matches!(
            events.last(),
            Some(DriverEvent::TurnComplete { cost_usd: Some(cost), .. }) if *cost == 0.5
        ));
    }

    #[tokio::test]
    async fn a_rate_limited_turn_is_reported_as_rate_limited() {
        let events = turn_events("limit").await;
        assert!(events
            .iter()
            .any(|e| matches!(e, DriverEvent::RateLimited { .. })));
    }

    // Keeps the raw bytes of each frame: binary `readline` splits on LF only.
    const RAW_AGENT: &str = r#"
import json, sys
for raw in iter(sys.stdin.buffer.readline, b''):
    req = json.loads(raw)
    method = req.get('method')
    if method == 'initialize':
        result = {'protocolVersion':1,'agentCapabilities':{},'authMethods':[]}
    elif method == 'session/new':
        result = {'sessionId':'wheel-session'}
    elif method == 'session/prompt':
        open(sys.argv[1], 'wb').write(raw)
        result = {'stopReason':'end_turn'}
    else:
        continue
    print(json.dumps({'jsonrpc':'2.0','id':req['id'],'result':result}), flush=True)
"#;

    #[tokio::test]
    async fn a_hostile_delivery_is_one_frame_for_both_adapters() {
        use crate::harness::framing_fixture::{hostile_envelope, one_json_line};

        let envelope = hostile_envelope();
        for adapter in [AcpAdapter::Claude, AcpAdapter::Codex] {
            let dir = std::env::temp_dir().join(format!("wheel-acp-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let seen = dir.join("frame");
            let driver = AcpDriver::with_program(
                adapter,
                "python3",
                vec!["-c".into(), RAW_AGENT.into(), seen.clone().into()],
            );
            let spec = SpawnSpec {
                node_id: uuid::Uuid::new_v4(),
                node_name: "test".into(),
                model: None,
                prompt_file: dir.join("prompt"),
                mcp_config: None,
                resume: None,
                config_dir: dir.clone(),
                cwd: dir.clone(),
            };
            let cmd = wheel_kernel::spawn::child_command(driver.program());
            let mut session = driver.launch(cmd, &spec).await.unwrap();
            session
                .send_turn(&driver.encode_turn(&envelope))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match session.next_event().await {
                        DriverEvent::TurnComplete { .. } => break,
                        DriverEvent::Exited { .. } => panic!("the adapter exited"),
                        _ => {}
                    }
                }
            })
            .await
            .expect("the turn must complete");

            let frame = one_json_line(&std::fs::read(&seen).unwrap());
            assert_eq!(frame["method"], "session/prompt");
            assert_eq!(frame["params"]["prompt"][0]["text"], envelope.as_str());
            session.interrupt().await;
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}
