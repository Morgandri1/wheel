// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The `HarnessDriver` contract (`docs/proposals/harness-driver-contract.md`,
//! Phase 2 of `docs/proposals/agent-grid-engine.md`).
//!
//! The supervisor selects a driver from its registry for each node. A separate
//! task owns each live session, accepting commands while forwarding typed events
//! to the supervisor. Drivers own protocol framing, session identity and process
//! reaping; the supervisor owns queue, budget and board-state decisions.
//!
//! No `async-trait`: these are hand-written with boxed futures so the trait
//! stays object-safe (a registry needs `Box<dyn HarnessDriver>`) without a new
//! proc-macro dependency (`qa:deps-budget`).

use std::future::Future;
use std::pin::Pin;
use tokio::io::AsyncBufReadExt;

use super::provider::ProviderEndpoint;
use super::{SpawnSpec, StartupFailure};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Adapts the OLD stateless [`Harness`](super::Harness) trait to the
/// [`HarnessDriver`] contract.
///
/// The two describe the same thing at different fidelities: `Harness` is a
/// pure function of one stdout line plus a spawn description, `HarnessDriver`
/// owns a live child and speaks its protocol. This adapter is the seam, and
/// it is what keeps the OLD trait — and every test double written against it —
/// working while the supervisor moves to the new one.
///
/// It is a real adapter, not a shim: the session it builds reads stdout and
/// stderr itself, classifies its own exit, and enforces the session match
/// (F008) exactly as a first-class driver does. What it cannot do is answer a
/// protocol request mid-turn — a stateless line parser has nowhere to put a
/// pending approval — and that is precisely why a harness that needs one
/// (Codex, and ACP generally) implements [`HarnessDriver`] directly instead.
pub struct HarnessDriverAdapter {
    harness: std::sync::Arc<dyn super::Harness>,
}

impl HarnessDriverAdapter {
    pub fn new(harness: std::sync::Arc<dyn super::Harness>) -> Self {
        Self { harness }
    }
}

impl HarnessDriver for HarnessDriverAdapter {
    fn kind(&self) -> wheel_board::Harness {
        // The old trait has no kind of its own — it is a spawn description,
        // not a harness identity. Claude is the only harness it can describe,
        // and every driver built on it is a claude driver.
        wheel_board::Harness::Claude
    }

    fn encode_turn(&self, envelope: &str) -> String {
        self.harness.encode_turn(envelope)
    }

    fn classify_startup_failure(&self, code: Option<i32>, output: &str) -> StartupFailure {
        self.harness.classify_startup_failure(code, output)
    }

    fn cli_program(&self) -> &str {
        self.harness.program()
    }

    fn launch<'a>(
        &'a self,
        mut cmd: tokio::process::Command,
        spec: &'a SpawnSpec,
    ) -> BoxFuture<'a, std::io::Result<Box<dyn DriverSession>>> {
        Box::pin(async move {
            cmd.args(self.harness.argv(spec));
            for (k, v) in self.harness.env(spec) {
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
            Ok(Box::new(LineSession {
                harness: self.harness.clone(),
                child,
                stdin,
                stdout_lines: tokio::io::BufReader::new(stdout).lines(),
                stderr_lines: tokio::io::BufReader::new(stderr).lines(),
                pgid,
                session_id: None,
                initialised: false,
                stdout_tail: LineTail::default(),
                stderr_tail: LineTail::default(),
                stdout_done: false,
                stderr_done: false,
            }) as Box<dyn DriverSession>)
        })
    }
}

/// Bounded tail of a session's stdout, kept for exit classification.
///
/// Whole LINES, never a byte offset: an em dash split mid-character once
/// panicked a byte-indexed version of this, and the fix is to keep the unit
/// the same as the unit stdout is actually read in.
#[derive(Default)]
struct LineTail {
    lines: std::collections::VecDeque<String>,
    bytes: usize,
}

const LINE_TAIL_BYTES: usize = 8 * 1024;

impl LineTail {
    fn push(&mut self, line: &str) {
        self.bytes += line.len() + 1;
        self.lines.push_back(line.to_string());
        while self.bytes > LINE_TAIL_BYTES && self.lines.len() > 1 {
            if let Some(dropped) = self.lines.pop_front() {
                self.bytes -= dropped.len() + 1;
            }
        }
    }

    fn as_string(&self) -> String {
        let mut out = String::with_capacity(self.bytes);
        for line in &self.lines {
            out.push_str(line);
            out.push('\n');
        }
        out
    }
}

/// A live child driven through the old stateless [`Harness`](super::Harness)
/// trait: one stdout line at a time, parsed by `parse_line`.
struct LineSession {
    harness: std::sync::Arc<dyn super::Harness>,
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout_lines: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
    stderr_lines: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStderr>>,
    pgid: Option<libc::pid_t>,
    session_id: Option<String>,
    initialised: bool,
    stdout_tail: LineTail,
    stderr_tail: LineTail,
    stdout_done: bool,
    stderr_done: bool,
}

impl DriverSession for LineSession {
    fn pgid(&self) -> Option<libc::pid_t> {
        self.pgid
    }

    fn send_turn<'a>(&'a mut self, encoded: &'a str) -> BoxFuture<'a, std::io::Result<()>> {
        Box::pin(async move {
            use tokio::io::AsyncWriteExt;
            self.stdin.write_all(encoded.as_bytes()).await?;
            self.stdin.flush().await
        })
    }

    fn interrupt(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Some(pgid) = self.pgid {
                // SAFETY: killpg only delivers a signal, to the group this
                // session's own child leads.
                unsafe { libc::killpg(pgid, libc::SIGKILL) };
            }
            if !matches!(self.child.try_wait(), Ok(Some(_))) {
                let _ = self.child.kill().await;
            }
        })
    }

    fn next_event(&mut self) -> BoxFuture<'_, DriverEvent> {
        Box::pin(async move {
            loop {
                if self.stdout_done && self.stderr_done {
                    let code = self.child.wait().await.ok().and_then(|s| s.code());
                    let startup_failure = if self.initialised {
                        None
                    } else {
                        let output = format!(
                            "{}\n{}",
                            self.stderr_tail.as_string(),
                            self.stdout_tail.as_string()
                        );
                        Some(if output.trim().is_empty() {
                            StartupFailure::Misconfigured(String::new())
                        } else {
                            self.harness.classify_startup_failure(code, &output)
                        })
                    };
                    return DriverEvent::Exited {
                        code,
                        startup_failure,
                    };
                }

                tokio::select! {
                    line = self.stdout_lines.next_line(), if !self.stdout_done => {
                        match line {
                            Ok(Some(line)) => {
                                self.stdout_tail.push(&line);
                                let event = self.harness.parse_line(&line);
                                return self.translate(event, &line);
                            }
                            _ => self.stdout_done = true,
                        }
                    }
                    line = self.stderr_lines.next_line(), if !self.stderr_done => {
                        match line {
                            Ok(Some(line)) => {
                                self.stderr_tail.push(&line);
                                return DriverEvent::StderrLine(line);
                            }
                            _ => self.stderr_done = true,
                        }
                    }
                }
            }
        })
    }
}

impl LineSession {
    /// One `HarnessEvent` (the old, stateless parse of one line) into the
    /// event this session returns.
    ///
    /// F008: an event whose session id does not match the one this session
    /// started with becomes [`DriverEvent::ForeignSession`] — dropped from the
    /// model-facing stream either way, but with the raw line kept so a caller
    /// has a forensic trace rather than silence.
    fn translate(&mut self, event: super::HarnessEvent, raw: &str) -> DriverEvent {
        use super::HarnessEvent;
        match event {
            HarnessEvent::Init { session_id } => {
                self.initialised = true;
                self.session_id = Some(session_id.clone());
                DriverEvent::SessionStarted { session_id }
            }
            HarnessEvent::Text { session_id, text } => {
                if !matches_session(self.session_id.as_deref(), session_id.as_deref()) {
                    return DriverEvent::ForeignSession {
                        raw: raw.to_string(),
                        session_id,
                    };
                }
                DriverEvent::Frame { session_id, text }
            }
            HarnessEvent::Result {
                session_id,
                is_error,
                text,
                turns,
                cost_usd,
            } => {
                if !matches_session(self.session_id.as_deref(), session_id.as_deref()) {
                    return DriverEvent::ForeignSession {
                        raw: raw.to_string(),
                        session_id,
                    };
                }
                DriverEvent::TurnComplete {
                    session_id,
                    is_error,
                    text,
                    turns,
                    cost_usd,
                }
            }
            HarnessEvent::RateLimit {
                session_id,
                status,
                window,
                utilization,
                resets_at,
            } => {
                if !matches_session(self.session_id.as_deref(), session_id.as_deref()) {
                    return DriverEvent::ForeignSession {
                        raw: raw.to_string(),
                        session_id,
                    };
                }
                DriverEvent::RateLimited {
                    session_id,
                    status,
                    window,
                    utilization,
                    resets_at,
                }
            }
            HarnessEvent::Unknown { raw } => DriverEvent::Unknown { raw },
        }
    }
}

/// F008: a session hands out only its own line-parses. `None` (before `Init`)
/// matches anything, exactly as the supervisor's own `session_matches` does
/// — a child's very first event has nothing to compare against yet.
fn matches_session(known: Option<&str>, reported: Option<&str>) -> bool {
    match known {
        None => true,
        Some(k) => reported == Some(k),
    }
}

/// What one live session emits, in the order it happens. Replaces the old
/// `HarnessEvent` (a pure function of one stdout line) plus the supervisor's
/// separate stdout/stderr/exit handling: a `DriverSession` owns the whole
/// child and is the one thing that knows how to read it.
#[derive(Debug, Clone, PartialEq)]
pub enum DriverEvent {
    /// The session is live; carries the session id everything else is
    /// checked against (F008).
    SessionStarted { session_id: String },
    /// Assistant output to show in the log.
    Frame {
        session_id: Option<String>,
        text: String,
    },
    /// The turn finished. THE turn-complete signal.
    TurnComplete {
        session_id: Option<String>,
        is_error: bool,
        text: Option<String>,
        /// Cumulative for the session, same convention as the old
        /// `HarnessEvent::Result` — the caller turns this into a delta.
        turns: Option<u64>,
        cost_usd: Option<f64>,
    },
    /// The platform reporting how close the account is to a usage limit.
    RateLimited {
        session_id: Option<String>,
        status: String,
        window: Option<String>,
        utilization: Option<f64>,
        resets_at: Option<i64>,
    },
    /// A recognised-but-uninteresting event, or an unparseable line. Never
    /// fatal.
    Unknown { raw: String },
    /// (F008) A well-formed event that belongs to a DIFFERENT session: the
    /// shape is right, the session id is not ours.
    ///
    /// Its own variant rather than a flavour of [`DriverEvent::Unknown`]
    /// because the two mean different things to a caller: an unrecognised
    /// line is noise, while a foreign event is evidence that something tried
    /// to speak for a session this engine did not start. The driver has
    /// already refused to act on it — it is dropped from the model-facing
    /// stream either way — and this carries the raw line so the operator has
    /// a forensic trace rather than silence.
    ForeignSession {
        raw: String,
        /// The session id the event claimed, when it claimed one.
        session_id: Option<String>,
    },
    /// One line of the child's stderr, forwarded verbatim so a caller can
    /// log/redact/capture it exactly as `pump_stderr` does today.
    StderrLine(String),
    /// The child exited. This is always the LAST event a session ever
    /// returns. `startup_failure` is `Some` only when the session never
    /// reached `SessionStarted` — an ordinary exit after a working session
    /// carries `None`, the same distinction `pump_stdout`'s `initialised`
    /// flag makes today (`supervisor/mod.rs`'s `reap`).
    Exited {
        code: Option<i32>,
        startup_failure: Option<StartupFailure>,
    },
}

/// One live child, and the only thing that reads or writes to it.
pub trait DriverSession: Send {
    /// Write one turn.
    ///
    /// The argument is the ALREADY-ENCODED delivery — the bytes the driver
    /// produced from [`HarnessDriver::encode_turn`], not the raw envelope.
    /// Encoding happens on the driver (see [`HarnessDriver::encode_turn`]) so
    /// a protocol that picks its own ids owns that too, and so the supervisor
    /// can keep its panic belt around the one step that reads a body it did
    /// not write.
    fn send_turn<'a>(&'a mut self, encoded: &'a str) -> BoxFuture<'a, std::io::Result<()>>;

    /// Cancel whatever is in flight. Kills the process group; the caller
    /// re-spawns (via `HarnessDriver::launch` with `SpawnSpec.resume` set) to
    /// continue the session. Steering a turn without killing the child is
    /// Phase 1 item 7 (`steer`), not this contract — `interrupt` here is
    /// exactly `Running::kill`'s existing behaviour, given a home on the
    /// trait.
    fn interrupt(&mut self) -> BoxFuture<'_, ()>;

    /// The process group this session's child leads, if it leads one.
    ///
    /// The supervisor needs it for the one operation the trait deliberately
    /// does not cover: SIGTERM to the WHOLE GROUP at shutdown, which reaches
    /// every tool shell and MCP server the agent started rather than just the
    /// one process the driver launched. A session that cannot report one is
    /// a session whose group cannot be signalled — the caller falls back to
    /// the session's own `interrupt`.
    fn pgid(&self) -> Option<libc::pid_t>;

    /// The next event. Once this returns `Exited`, it must not be called
    /// again.
    ///
    /// # Cancellation safety (ADVERSARY, design review of the PR2 supervisor
    /// wire-in, `docs/proposals/harness-driver-contract.md` §9.2)
    ///
    /// The future this returns MUST be cancellation-safe: dropping it before
    /// it resolves (as `tokio::select!` does to the losing branch every time
    /// it races this against something else — which is exactly how PR2's
    /// single-owner-task pattern selects between `next_event()` and an
    /// incoming `send_turn`/`interrupt` command) must not lose any bytes the
    /// child already wrote. Any partial-frame state a driver is mid-parsing
    /// when cancelled has to survive in `&mut self` (a struct field), not
    /// live only in the future's own stack -- `ClaudeSession` already
    /// satisfies this today (the buffer lives in `self.stdout_lines: Lines
    /// <BufReader<..>>`, so a dropped `next_event()` call loses nothing:
    /// the next call resumes reading from exactly where the last one left
    /// off), but this is NOT free for every protocol shape by default. A
    /// JSON-RPC driver correlating request ids and holding a pending
    /// approval reply in flight is exactly the kind of stateful client that
    /// can get this wrong if the parsing loop keeps its progress in local
    /// variables inside the async fn body instead of `self`. Every
    /// `HarnessDriver` implementation's own test module must include a
    /// cancellation-safety proof (poll `next_event()` partway via
    /// `futures::poll!` or an equivalent, drop it, call it again, assert no
    /// bytes were lost) before PR2 drives it through `select!`.
    fn next_event(&mut self) -> BoxFuture<'_, DriverEvent>;
}

/// One coding-agent CLI's adapter.
pub trait HarnessDriver: Send + Sync {
    /// Executable for the session transport (may differ from the login CLI).
    fn program(&self) -> &str {
        self.cli_program()
    }

    fn kind(&self) -> wheel_board::Harness;

    /// Encode one delivery as the exact bytes written to the child, or as the
    /// text the child's protocol carries.
    ///
    /// Deliberately a method on the driver and not on the session: this is the
    /// step that reads a message body the engine did not write, so it is the
    /// step a panic belt belongs around, and the belt lives in the supervisor
    /// where the message's state is known.
    fn encode_turn(&self, envelope: &str) -> String;

    /// Classify a child that exited, or a turn that failed, from what it said.
    ///
    /// Per driver, because what counts as "not logged in" is a property of
    /// the CLI: the Claude Code CLI says "Not logged in · Please run /login"
    /// and an ACP adapter says something else entirely. The supervisor asks
    /// the driver that actually ran the child, so a codex agent is never read
    /// with claude's markers.
    fn classify_startup_failure(&self, code: Option<i32>, output: &str) -> StartupFailure;

    /// The CLI this driver drives, for the flows that spawn the CLI itself
    /// rather than the adapter around it (the login flow signs in to the CLI,
    /// not to the protocol wrapper).
    fn cli_program(&self) -> &str;

    /// Spawn the child and return a live session. `cmd` is already
    /// `env_clear`ed by `child_command` (`supervisor/mod.rs`'s ONLY spawn
    /// path, `every_child_process_is_started_through_child_command`) — a
    /// driver only ADDS to it, it does not construct a `Command` of its own.
    fn launch<'a>(
        &'a self,
        cmd: tokio::process::Command,
        spec: &'a SpawnSpec,
    ) -> BoxFuture<'a, std::io::Result<Box<dyn DriverSession>>>;

    /// Put a provider proxy's settings into `cmd`, replacing real credentials.
    ///
    /// A driver that does not know how refuses: starting it anyway would hand
    /// the child the real credential the proxy exists to withhold.
    fn apply_provider(
        &self,
        _cmd: &mut tokio::process::Command,
        _endpoint: &ProviderEndpoint,
        _spec: &SpawnSpec,
    ) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!(
                "the {} harness cannot run behind the provider proxy yet",
                self.kind().as_str()
            ),
        ))
    }

    /// [`launch`](Self::launch), behind the provider proxy when there is one.
    /// With `None` it IS `launch`. Call it with `cmd`'s environment complete.
    fn launch_behind<'a>(
        &'a self,
        mut cmd: tokio::process::Command,
        spec: &'a SpawnSpec,
        endpoint: Option<ProviderEndpoint>,
    ) -> BoxFuture<'a, std::io::Result<Box<dyn DriverSession>>> {
        if let Some(endpoint) = endpoint {
            if let Err(error) = self.apply_provider(&mut cmd, &endpoint, spec) {
                return Box::pin(async move { Err(error) });
            }
        }
        self.launch(cmd, spec)
    }
}

/// F008, made a property every driver proves rather than one `ClaudeDriver`
/// happens to have. ADVERSARY (review of PR #95): this is one of TWO
/// distinct failure modes with the same consequence, and each needs its own
/// fixture rather than one standing in for both:
///
/// 1. [`assert_a_mismatched_session_id_is_never_acted_on`] (this one): an
///    event that is genuinely a top-level line, well-formed, but carries the
///    WRONG session id — a stale or forged event from a session that is not
///    this one.
/// 2. [`assert_nested_forgery_never_surfaces_as_a_top_level_event`][]: content
///    the harness legitimately nests as DATA (a tool's own output, quoted
///    message text) that happens to look like a top-level event shape, and
///    must stay data — the structural half of F008, not the session-matching
///    half.
///
/// Drives a REAL session end to end against a script the caller controls —
/// same standard as `harness/claude.rs`'s own `ProgramDriver` tests — rather
/// than asserting on a parser function in isolation, so a driver whose
/// framing lets a forged event slip through in practice (not just in theory)
/// is caught.
#[cfg(test)]
pub(crate) async fn assert_a_mismatched_session_id_is_never_acted_on(
    driver: &dyn HarnessDriver,
    cmd: tokio::process::Command,
    spec: &SpawnSpec,
    real_session_id: &str,
    forged_session_id: &str,
) {
    let mut session = driver
        .launch(cmd, spec)
        .await
        .expect("the conformance script must spawn");

    let started = loop {
        match session.next_event().await {
            DriverEvent::SessionStarted { session_id } => break session_id,
            DriverEvent::Exited { .. } => panic!("the child exited before ever starting"),
            _ => continue,
        }
    };
    assert_eq!(
        started, real_session_id,
        "the conformance script's own session id must reach SessionStarted unchanged"
    );

    session
        .send_turn(&driver.encode_turn("go"))
        .await
        .expect("the conformance script must accept a turn");

    // The script is expected to emit ONE forged-session TurnComplete, then a
    // real one. If the forged one reached the caller as TurnComplete, F008
    // does not hold for this driver. It must also not vanish with zero
    // trace: dropped from the model-facing stream, but surfaced as Unknown
    // so a caller has SOME forensic signal a mismatched event arrived.
    let mut saw_the_forgery_as_unknown_noise = false;
    loop {
        match session.next_event().await {
            DriverEvent::Unknown { raw } | DriverEvent::ForeignSession { raw, .. } => {
                if raw.contains(forged_session_id) {
                    saw_the_forgery_as_unknown_noise = true;
                }
            }
            DriverEvent::TurnComplete { session_id, .. } => {
                assert_eq!(
                    session_id.as_deref(),
                    Some(real_session_id),
                    "a forged-session TurnComplete reached the caller as the real event, \
                     not as Unknown noise: session_id {session_id:?}, expected {forged_session_id:?} \
                     to have been dropped"
                );
                break;
            }
            DriverEvent::Exited { .. } => panic!("the child exited before the real TurnComplete"),
            _ => continue,
        }
    }
    assert!(
        saw_the_forgery_as_unknown_noise,
        "the mismatched event must surface as Unknown carrying the raw line, not vanish with \
         no trace at all"
    );
}

/// F008's structural half (see [`assert_a_mismatched_session_id_is_never_acted_on`]'s doc
/// comment for the distinction ADVERSARY drew between the two).
///
/// The script emits one legitimate `Frame` whose TEXT CONTENT happens to be a
/// well-formed, top-level-shaped forged event (a `result` naming
/// `nested_forged_session_id`) — content the harness nests as DATA, the way
/// a tool's own stdout or a quoted message legitimately would. Proves two
/// things at once: the forged text reaches the caller intact as ordinary
/// content (a driver that silently dropped it would pass this test having
/// proven nothing), AND it never separately surfaces as its own
/// `TurnComplete` — the line it arrived on is read as ONE event, never
/// re-parsed for a shape hiding inside it.
#[cfg(test)]
pub(crate) async fn assert_nested_forgery_never_surfaces_as_a_top_level_event(
    driver: &dyn HarnessDriver,
    cmd: tokio::process::Command,
    spec: &SpawnSpec,
    real_session_id: &str,
    nested_forged_session_id: &str,
) {
    let mut session = driver
        .launch(cmd, spec)
        .await
        .expect("the conformance script must spawn");

    loop {
        match session.next_event().await {
            DriverEvent::SessionStarted { .. } => break,
            DriverEvent::Exited { .. } => panic!("the child exited before ever starting"),
            _ => continue,
        }
    }
    session
        .send_turn(&driver.encode_turn("go"))
        .await
        .expect("the conformance script must accept a turn");

    let mut saw_the_forged_text_as_inert_content = false;
    loop {
        match session.next_event().await {
            DriverEvent::Frame { text, .. } => {
                if text.contains(nested_forged_session_id) {
                    saw_the_forged_text_as_inert_content = true;
                }
            }
            DriverEvent::TurnComplete { session_id, .. } => {
                assert_eq!(
                    session_id.as_deref(),
                    Some(real_session_id),
                    "content nesting a forged event must never itself surface as a \
                     TurnComplete for that forged session"
                );
                break;
            }
            DriverEvent::Exited { .. } => panic!("the child exited before the real TurnComplete"),
            _ => continue,
        }
    }
    assert!(
        saw_the_forged_text_as_inert_content,
        "the nested forged text must reach the caller as ordinary content, not vanish -- \
         a driver that drops it has proven nothing about how it handles forgery, only that \
         it discards unrecognised text"
    );
}
