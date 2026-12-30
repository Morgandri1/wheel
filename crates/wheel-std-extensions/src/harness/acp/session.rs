// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The live ACP session: the protocol mechanics behind [`AcpDriver`](super::AcpDriver).
//!
//! ## The shape, and why it is this shape
//!
//! The ACP SDK's `connect_with` gives the closure a connection and expects it
//! back when the closure returns. A session cannot outlive that: the transport
//! is owned by the connection, so returning drops it and the next prompt fails
//! with "send failed because receiver is gone" — a real error, measured, not
//! a guess.
//!
//! So the session task OWNS the connection for the session's whole life, and
//! everything else talks to it through channels: commands in, events out. This
//! is the same conclusion docs/proposals/harness-driver-contract.md §9.2 reached
//! for the supervisor, arrived at from the protocol side: one task owns the
//! session, and the rest of the engine only ever ASKS.
//!
//! ## Reading updates
//!
//! `session/update` notifications arrive on the SESSION's own update stream,
//! not on the connection's notification handler. Registering a connection-level
//! handler for them STEALS them: the agent's text never reaches the session,
//! and the turn completes with nothing in it. Measured, and the reason this
//! module registers no notification handler for session updates at all.

use agent_client_protocol::v1::schema::{
    ContentBlock, InitializeRequest, LoadSessionRequest, NewSessionRequest, PermissionOptionKind,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SelectedPermissionOutcome, SessionNotification, SessionUpdate, TextContent,
};
use agent_client_protocol::v1::{ConnectionTo, SessionMessage};
use agent_client_protocol::{Agent, Client};
use futures_util::future::Either;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use wheel_kernel::as_node::{self, KillGuard};
use wheel_kernel::spawn::NodeUid;

use super::super::driver::{kill_session, BoxFuture, DriverEvent, DriverSession};
use super::super::{SpawnSpec, StartupFailure};
use super::AcpAdapter;

#[path = "cost.rs"]
mod cost;

/// Put a warning where the operator will see it: the engine log and the agent's.
fn warn(events: &tokio::sync::mpsc::UnboundedSender<Ev>, why: String) {
    tracing::warn!("{why}");
    let _ = events.send(Ev::Stderr(format!("wheel: warning: {why}")));
}

/// What the caller asks the session to do.
enum Cmd {
    /// Write one turn.
    SendTurn(String),
}

/// What the session reports back.
enum Ev {
    /// The session is up, with the id the agent assigned.
    Started {
        session_id: String,
    },
    /// A chunk of the agent's output.
    Text(String),
    Stderr(String),
    /// The session's running cost in US dollars, as the adapter reports it.
    Cost(f64),
    /// The turn about to end was refused by a usage limit.
    Limited(Limit),
    /// The turn ended.
    Done {
        error: Option<String>,
    },
    /// The session failed, and will not recover.
    Failed(String),
}

/// What a refused turn said about the limit that refused it.
struct Limit {
    window: Option<String>,
    /// Unix seconds.
    resets_at: Option<i64>,
}

/// One live ACP conversation with an adapter process.
pub struct AcpSession {
    /// The adapter process. Held so a `stop` can reap it, and so an exit can
    /// be reported with its code.
    child: Child,
    /// The process group the adapter leads, so an `interrupt` can reach
    /// everything it started.
    pgid: Option<libc::pid_t>,
    run_as: NodeUid,
    /// Kills the group if the session is dropped.
    guard: KillGuard,
    /// Commands into the session task.
    commands: tokio::sync::mpsc::UnboundedSender<Cmd>,
    /// Events out of the session task.
    events: tokio::sync::mpsc::UnboundedReceiver<Ev>,
    /// The session id, once it is known.
    session_id: Option<String>,
    /// The text this turn has produced, so a `TurnComplete` carries it even
    /// when the agent streamed it in pieces.
    turn_text: String,
    /// Whether the session ever came up. A child that started and later exited
    /// did not FAIL to start, whatever it printed on the way.
    initialised: bool,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    turns: u64,
    /// Cumulative, like `turns`; kept across turns that report nothing.
    cost_usd: Option<f64>,
    failure: Option<StartupFailure>,
}

impl AcpSession {
    /// Start the adapter and bring the session up.
    ///
    /// The handshake runs in the connection task and emits `SessionStarted` or
    /// a failure through the event stream. Launch never waits for provider I/O,
    /// so the supervisor can stop an adapter that stalls during initialization.
    pub async fn spawn(
        child: Child,
        stdin: ChildStdin,
        stdout: tokio::process::ChildStdout,
        stderr: tokio::process::ChildStderr,
        pgid: Option<libc::pid_t>,
        adapter: AcpAdapter,
        spec: &SpawnSpec,
    ) -> std::io::Result<Box<dyn DriverSession>> {
        // Made first, so a launch that fails below cannot leave the child.
        let guard = KillGuard::group(&child, spec.run_as);
        let (commands, command_rx) = tokio::sync::mpsc::unbounded_channel::<Cmd>();
        let (event_tx, events) = tokio::sync::mpsc::unbounded_channel::<Ev>();

        // The outgoing sink writes one JSON-RPC frame per line; the incoming
        // stream reads one line per frame. Both are over the pipes the
        // SUPERVISOR spawned, so the adapter's environment is exactly what
        // `child_command` gave it and nothing else (F015).
        let outgoing = futures_util::sink::unfold(stdin, |mut w, line: String| async move {
            w.write_all(line.as_bytes()).await?;
            w.write_all(b"\n").await?;
            w.flush().await?;
            Ok::<_, std::io::Error>(w)
        });
        let lines = BufReader::new(stdout).lines();
        let incoming = futures_util::stream::unfold(lines, |mut lines| async move {
            match lines.next_line().await {
                Ok(Some(line)) => Some((Ok(line), lines)),
                Ok(None) => None,
                Err(e) => Some((Err(e), lines)),
            }
        });
        let transport = agent_client_protocol::Lines::new(outgoing, incoming);

        // stderr is drained on its own task, and its lines are forwarded as
        // events: the adapter's own diagnostics belong in the agent's log, and
        // a chatty adapter must not be able to wedge the protocol.
        let stderr_tx = event_tx.clone();
        let stderr_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if stderr_tx.send(Ev::Stderr(line)).is_err() {
                    break;
                }
            }
        });

        let mcp =
            inline_or_file(spec.run_as, &spec.mcp_servers, spec.mcp_config.as_deref()).await?;
        let mcp_servers = parse_mcp_servers(mcp.as_deref())?;
        let cwd = spec.cwd.clone();
        let prompt = inline_or_file(spec.run_as, &spec.prompt, Some(&spec.prompt_file))
            .await?
            .filter(|p| !p.trim().is_empty());
        let model = spec.model.clone();
        let resume = spec.resume.clone();
        let config_dir = spec.config_dir.clone();
        let node_name = spec.node_name.clone();
        let run_as = spec.run_as;
        let mut command_rx = command_rx;

        let failure_tx = event_tx.clone();
        let task = tokio::spawn(async move {
            let result = Client
                .v1()
                .name(format!("wheel-acp-{node_name}"))
                .on_receive_request(
                    async move |req: RequestPermissionRequest, responder, _cx| {
                        // The sandbox, not the agent's restraint, is the
                        // boundary — the same posture the Claude harness takes
                        // with `bypassPermissions`. The NARROWEST allow option
                        // wins: an agent offering `allow_once` and
                        // `allow_always` gets `allow_once`.
                        let chosen = [
                            PermissionOptionKind::AllowOnce,
                            PermissionOptionKind::AllowAlways,
                        ]
                        .into_iter()
                        .find_map(|kind| {
                            req.options
                                .iter()
                                .find(|o| o.kind == kind)
                                .map(|o| o.option_id.clone())
                        });
                        match chosen {
                            Some(option_id) => responder.respond(RequestPermissionResponse::new(
                                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                                    option_id,
                                )),
                            )),
                            None => responder.respond(RequestPermissionResponse::new(
                                RequestPermissionOutcome::Cancelled,
                            )),
                        }
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_with(transport, move |cx: ConnectionTo<Agent>| async move {
                    // 1. `initialize`: the handshake every ACP agent requires
                    //    before anything else. Its response says which
                    //    capabilities this agent has, and the rest of this
                    //    function obeys them.
                    let init = cx
                        .send_request(InitializeRequest::new(super::PROTOCOL_VERSION))
                        .block_task()
                        .await?;
                    let caps = init.agent_capabilities.clone();

                    // Read BEFORE the load, so it is what the adapter is about
                    // to restore. Only Claude reports a cost.
                    let mut cost_baseline = 0.0;
                    if let Some(id) = resume.as_deref().filter(|_| adapter == AcpAdapter::Claude) {
                        let version = init.agent_info.as_ref().map(|i| i.version.as_str());
                        match cost::baseline(run_as, &config_dir, id, version).await {
                            Ok(total) => cost_baseline = total,
                            Err(why) => warn(&event_tx, why),
                        }
                    }

                    // 2. `session/new`, or `session/load` when the supervisor
                    //    is resuming a parked agent. Which one is a driver
                    //    decision; the supervisor only said "here is a session
                    //    id, or none".
                    //
                    // The system prompt goes in the request, never argv: argv
                    // is world-readable across uids (F007). Each of the two
                    // is only sent when the agent advertises the capability.
                    let system_prompt = caps
                        .session_capabilities
                        .system_prompt
                        .is_some()
                        .then_some(prompt)
                        .flatten()
                        .map(system_prompt_of);
                    let config_options: Vec<_> = model
                        .iter()
                        .filter(|_| caps.session_capabilities.options.is_some())
                        .map(|m| model_option(m))
                        .collect();

                    let session = if let Some(id) = resume.as_deref() {
                        // Both go on a load too: codex-acp 2.18.0 drops the
                        // stored system prompt when a load switches the model
                        // without repeating it.
                        let mut request = LoadSessionRequest::new(id.to_string(), cwd.clone())
                            .mcp_servers(mcp_servers.clone())
                            .config_options(config_options);
                        if let Some(prompt) = system_prompt {
                            request = request.system_prompt(prompt);
                        }
                        // `session/load` replays the conversation into a NEW
                        // session, so the id the agent assigns afterwards is
                        // the one to keep.
                        let loaded = cx
                            .load_session_from(request)
                            .block_task()
                            .start_session()
                            .await?;
                        loaded.session
                    } else {
                        let mut request = NewSessionRequest::new(cwd.clone())
                            .mcp_servers(mcp_servers.clone())
                            .config_options(config_options);
                        if let Some(prompt) = system_prompt {
                            request = request.system_prompt(prompt);
                        }
                        cx.build_session_from(request)
                            .block_task()
                            .start_session()
                            .await?
                            .session
                    };

                    let mut session = session;
                    let _ = event_tx.send(Ev::Started {
                        session_id: session.session_id().to_string(),
                    });

                    // The session's whole life. The closure NEVER returns while
                    // the session is usable: returning drops the transport, and
                    // the next prompt would fail with "receiver is gone".
                    loop {
                        let next = {
                            let read = session.read_update();
                            tokio::pin!(read);
                            tokio::select! {
                                cmd = command_rx.recv() => Either::Left(cmd),
                                update = &mut read => Either::Right(update),
                            }
                        };
                        match next {
                            Either::Left(Some(Cmd::SendTurn(text))) => {
                                session
                                    .send_prompt_blocks(vec![ContentBlock::Text(TextContent::new(
                                        text,
                                    ))])
                                    .map_err(|e| {
                                        agent_client_protocol::v1::schema::Error::new(
                                            -32603,
                                            e.to_string(),
                                        )
                                    })?;
                            }
                            Either::Left(None) => break,
                            Either::Right(Err(e)) => {
                                let _ = event_tx.send(Ev::Failed(e.to_string()));
                                break;
                            }
                            Either::Right(Ok(message)) => match message {
                                SessionMessage::PromptResponse(result) => {
                                    let error = result.err();
                                    if let Some(limit) = error.as_ref().and_then(limit_of) {
                                        let _ = event_tx.send(Ev::Limited(limit));
                                    }
                                    let error = error.map(|e| e.to_string());
                                    let _ = event_tx.send(Ev::Done { error });
                                }
                                SessionMessage::Message(dispatch) => {
                                    if let Some(mut event) =
                                        read_update(dispatch, session.session_id().0.as_ref()).await
                                    {
                                        if let Ev::Cost(total) = &mut event {
                                            // Less than what was saved means it
                                            // was not restored after all.
                                            if *total + 1e-9 < cost_baseline {
                                                warn(
                                                    &event_tx,
                                                    "the adapter did not restore the saved cost"
                                                        .into(),
                                                );
                                                cost_baseline = 0.0;
                                            }
                                            *total = (*total - cost_baseline).max(0.0);
                                        }
                                        let _ = event_tx.send(event);
                                    }
                                }
                                _ => {}
                            },
                        }
                    }
                    Ok(())
                })
                .await;
            if let Err(error) = result {
                let _ = failure_tx.send(Ev::Failed(error.to_string()));
            }
        });

        let session = Self {
            child,
            pgid,
            run_as: spec.run_as,
            guard,
            commands,
            events,
            session_id: None,
            turn_text: String::new(),
            initialised: false,
            tasks: vec![task, stderr_task],
            turns: 0,
            cost_usd: None,
            failure: None,
        };

        Ok(Box::new(session) as Box<dyn DriverSession>)
    }
}

impl DriverSession for AcpSession {
    fn pgid(&self) -> Option<libc::pid_t> {
        self.pgid
    }

    fn send_turn<'a>(&'a mut self, encoded: &'a str) -> BoxFuture<'a, std::io::Result<()>> {
        Box::pin(async move {
            self.turn_text.clear();
            self.commands
                .send(Cmd::SendTurn(encoded.to_string()))
                .map_err(|_| io_error("the ACP session is gone".to_string()))
        })
    }

    fn interrupt(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            // The protocol has a cancellation (`session/cancel`), but the
            // supervisor's `interrupt` means "stop this turn AND the process":
            // it reaps the child and re-spawns it on the next message. Killing
            // the group is what that means here, exactly as the Claude session
            // does it.
            kill_session(&mut self.child, self.pgid, self.run_as, &mut self.guard).await;
            // The SDK connection can remain waiting for session updates after
            // its transport closes. Stop its producers and close our receiver
            // so next_event reports Exited and the supervisor can finish stop.
            for task in &self.tasks {
                task.abort();
            }
            self.events.close();
        })
    }

    fn next_event(&mut self) -> BoxFuture<'_, DriverEvent> {
        Box::pin(async move {
            loop {
                if self.failure.is_some() {
                    self.interrupt().await;
                    let code = self.child.wait().await.ok().and_then(|s| s.code());
                    return DriverEvent::Exited {
                        code,
                        startup_failure: if self.initialised {
                            self.failure.take();
                            None
                        } else {
                            self.failure.take()
                        },
                    };
                }
                let Some(event) = self.events.recv().await else {
                    // The session task is gone: the adapter is too.
                    let code = self.child.wait().await.ok().and_then(|s| s.code());
                    let startup_failure = if self.initialised {
                        None
                    } else {
                        Some(StartupFailure::Misconfigured(
                            "the ACP adapter exited before the session started".into(),
                        ))
                    };
                    return DriverEvent::Exited {
                        code,
                        startup_failure,
                    };
                };
                match event {
                    Ev::Stderr(line) => return DriverEvent::StderrLine(line),
                    Ev::Started { session_id } => {
                        self.initialised = true;
                        self.session_id = Some(session_id.clone());
                        return DriverEvent::SessionStarted { session_id };
                    }
                    Ev::Text(text) => {
                        self.turn_text.push_str(&text);
                        return DriverEvent::Frame {
                            session_id: self.session_id.clone(),
                            text,
                        };
                    }
                    Ev::Cost(usd) => self.cost_usd = Some(usd),
                    Ev::Limited(limit) => {
                        return DriverEvent::RateLimited {
                            session_id: self.session_id.clone(),
                            status: "rejected".into(),
                            window: limit.window,
                            utilization: None,
                            resets_at: limit.resets_at,
                        };
                    }
                    Ev::Done { error } => {
                        self.turns += 1;
                        let text = std::mem::take(&mut self.turn_text);
                        return DriverEvent::TurnComplete {
                            session_id: self.session_id.clone(),
                            is_error: error.is_some(),
                            // The error text is the reason the turn failed, and
                            // the supervisor decides what to do with it —
                            // including recognising "not logged in" as
                            // needs-auth.
                            text: Some(match error {
                                Some(e) => format!("{e}\n{text}"),
                                None => text,
                            }),
                            turns: Some(self.turns),
                            cost_usd: self.cost_usd,
                        };
                    }
                    Ev::Failed(why) => {
                        use super::super::driver::HarnessDriver;
                        self.failure = Some(
                            super::AcpDriver::new(super::AcpAdapter::Codex)
                                .classify_startup_failure(None, &why),
                        );
                    }
                }
            }
        })
    }
}

/// The limit behind a failed turn, if one caused it: ACP's quota code
/// (`codex-acp`, `claude-agent-acp`) or the latter's `errorKind`.
fn limit_of(error: &agent_client_protocol::Error) -> Option<Limit> {
    use agent_client_protocol::ErrorCode;
    const QUOTA_EXCEEDED: i32 = -32003;
    let data = error.data.as_ref();
    let kind = data.and_then(|d| d.get("errorKind")?.as_str());
    if error.code != ErrorCode::from(QUOTA_EXCEEDED) && kind != Some("rate_limit") {
        return None;
    }
    let info = data.and_then(|d| d.get("rateLimit"));
    Some(Limit {
        window: info.and_then(|i| Some(i.get("rateLimitType")?.as_str()?.to_string())),
        resets_at: info.and_then(|i| i.get("resetsAt")?.as_i64()),
    })
}

/// A `session/update` the engine acts on: a chunk of the reply, or the cost.
///
/// The dispatch is matched by its METHOD, never by its content: an agent that
/// puts something shaped like a completion event inside a text chunk must not
/// have it read as one (F008). The chunk's text is content, and stays content.
async fn read_update(dispatch: agent_client_protocol::v1::Dispatch, expected: &str) -> Option<Ev> {
    use agent_client_protocol::util::MatchDispatch;
    let mut event = None;
    let _ = MatchDispatch::new(dispatch.into_raw())
        .if_notification(async |n: SessionNotification| {
            if n.session_id.0.as_ref() != expected {
                return Ok(());
            }
            match n.update {
                SessionUpdate::AgentMessageChunk(
                    agent_client_protocol::v1::schema::ContentChunk {
                        content: ContentBlock::Text(t),
                        ..
                    },
                ) if !t.text.is_empty() => event = Some(Ev::Text(t.text)),
                SessionUpdate::UsageUpdate(usage) => {
                    event = usage
                        .cost
                        .filter(|c| c.currency == "USD" && c.amount.is_finite())
                        .map(|c| Ev::Cost(c.amount));
                }
                _ => {}
            }
            Ok(())
        })
        .await;
    event
}

/// What the spec carries, else what its file holds, read as the node that
/// owns it. A missing file is nothing to send; an unreadable one is an error,
/// so no session quietly starts without its prompt or tools.
async fn inline_or_file(
    run_as: NodeUid,
    inline: &Option<String>,
    file: Option<&std::path::Path>,
) -> std::io::Result<Option<String>> {
    let (None, Some(path)) = (inline, file) else {
        return Ok(inline.clone());
    };
    match as_node::read(run_as, path, as_node::MAX_BYTES).await {
        Ok(bytes) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|e| io_error(format!("{} is not UTF-8: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The system prompt, in the shape ACP expects.
fn system_prompt_of(text: String) -> agent_client_protocol::v1::schema::SystemPrompt {
    agent_client_protocol::v1::schema::SystemPrompt::new(vec![ContentBlock::Text(
        TextContent::new(text),
    )])
}

/// The `model` config option, in the shape ACP expects.
fn model_option(model: &str) -> agent_client_protocol::v1::schema::InitialSessionConfigOption {
    use agent_client_protocol::v1::schema::{
        InitialSessionConfigOption, SessionConfigId, SessionConfigOptionValue, SessionConfigValueId,
    };
    InitialSessionConfigOption::new(
        SessionConfigId::new("model"),
        SessionConfigOptionValue::ValueId {
            value: SessionConfigValueId::new(model),
        },
    )
}

/// An error in the shape `launch` reports.
fn io_error(message: String) -> std::io::Error {
    std::io::Error::other(message)
}

impl Drop for AcpSession {
    fn drop(&mut self) {
        // `guard` kills the process group.
        for task in &self.tasks {
            task.abort();
        }
    }
}

fn parse_mcp_servers(
    json: Option<&str>,
) -> std::io::Result<Vec<agent_client_protocol::v1::schema::McpServer>> {
    use agent_client_protocol::v1::schema::{EnvVariable, McpServer, McpServerStdio};
    #[derive(serde::Deserialize)]
    struct Config {
        #[serde(rename = "mcpServers")]
        servers: std::collections::BTreeMap<String, Server>,
    }
    #[derive(serde::Deserialize)]
    struct Server {
        command: std::path::PathBuf,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: std::collections::BTreeMap<String, String>,
    }
    let Some(json) = json else {
        return Ok(Vec::new());
    };
    let config: Config = serde_json::from_str(json)?;
    Ok(config
        .servers
        .into_iter()
        .map(|(name, s)| {
            McpServer::Stdio(
                McpServerStdio::new(name, s.command).args(s.args).env(
                    s.env
                        .into_iter()
                        .map(|(k, v)| EnvVariable::new(k, v))
                        .collect(),
                ),
            )
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::Error;

    #[test]
    fn only_quota_and_rate_limit_errors_are_limits() {
        // codex-acp: the quota code alone, with no reset time.
        let codex = Error::new(-32003, "You've hit your usage limit.");
        let limit = limit_of(&codex).expect("the quota code is a limit");
        assert_eq!(limit.resets_at, None);

        let claude = Error::new(-32603, "Internal error").data(serde_json::json!({
            "errorKind": "rate_limit",
            "rateLimit": {"rateLimitType": "five_hour", "resetsAt": 4_102_444_800_i64},
        }));
        let limit = limit_of(&claude).expect("errorKind rate_limit is a limit");
        assert_eq!(limit.window.as_deref(), Some("five_hour"));
        assert_eq!(limit.resets_at, Some(4_102_444_800));

        assert!(limit_of(&Error::new(-32603, "Internal error")).is_none());
    }
}
