// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Paste-code OAuth: signing an agent node in to a real Anthropic account.
//!
//! The CLI's login is interactive, but not in a way that needs a terminal. Run
//! headless it prints an authorize URL, then blocks reading a code on stdin:
//!
//! ```text
//! Opening browser to sign in…
//! If the browser didn't open, visit: https://claude.com/cai/oauth/authorize?...&state=...
//! Paste code here if prompted >
//! ```
//!
//! The redirect target is Anthropic-hosted, so the container never needs a
//! reachable localhost — the browser shows the user a code and they paste it
//! back. That makes the flow two calls with a LIVE CHILD between them, which
//! is the only real complexity here: `auth/begin` must keep a process alive
//! until `auth/complete` feeds it, and must not leak one if that never comes.

use crate::{as_node::KillGuard, spawn::NodeUid};
use std::{collections::HashMap, path::Path, process::Stdio, time::Duration};

use anyhow::Result;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin},
    sync::Mutex,
    time::Instant,
};
use uuid::Uuid;

/// A login child's `TMPDIR`: inside its own directory, apart from the
/// credential files beside it.
const CLI_TMP: &str = ".tmp";

/// How long a login may sit unfinished. The user has to visit a URL, sign in
/// and copy a code. It is also a hard limit: while a login runs, what is under
/// its node's uid is spared, so it cannot be held open.
pub const SESSION_TTL: Duration = Duration::from_secs(10 * 60);

/// How long to wait for the CLI to print its authorize URL.
#[cfg(not(test))]
const URL_TIMEOUT: Duration = Duration::from_secs(30);

/// What tests use instead. Deliberately far beyond anything a stub needs: the
/// property under test is "the URL was found", and `begin` returning `Ok` is
/// already proof it was found before the deadline. Inheriting the production
/// budget only makes the test fail when the machine is busy, which teaches
/// everyone to ignore it.
#[cfg(test)]
const GENEROUS_TEST_URL_TIMEOUT: Duration = Duration::from_secs(120);

/// How long to wait for a verdict on a submitted code.
///
/// The CLI does not necessarily EXIT when it rejects one -- it prints the
/// reason and prompts again -- so waiting for exit waits forever. This bounds
/// the wait to well inside what the API and the browser will tolerate: a
/// request that never answers is reported to the operator as a gateway
/// timeout, which tells them nothing about their code being wrong.
const CODE_TIMEOUT: Duration = Duration::from_secs(20);

/// How often to look for a verdict while waiting.
const VERDICT_POLL: Duration = Duration::from_millis(100);

/// What the CLI says when it did not accept a code. Matched only against
/// output produced AFTER the code was submitted, so the greeting cannot look
/// like a rejection.
const REJECTION_MARKERS: &[&str] = &[
    "login failed",
    "invalid",
    "error",
    "failed",
    "expired",
    "denied",
    "unauthorized",
];

/// How long to wait for the child's own output after it has exited.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

struct Pending {
    session: Uuid,
    started: Instant,
    child: Child,
    /// Who the child runs as, so it can be signalled.
    run_as: NodeUid,
    stdin: ChildStdin,
    /// Everything the child has said, for diagnosing a rejected code.
    output: std::sync::Arc<std::sync::Mutex<String>>,
    /// The tasks draining the child's pipes. They finish when the pipes close,
    /// which is what makes `output` complete rather than merely current.
    pumps: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        // Nothing to signal once the child has been reaped: it has no id then.
        drop(KillGuard::new(&self.child, self.run_as));
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LoginError {
    #[error("no login is in progress for this agent; call auth/begin first")]
    NoSession,
    #[error("sign_in_expired: this login expired; call auth/begin again")]
    Expired,
    #[error("that code was not accepted: {0}")]
    Rejected(String),
    #[error("the login did not finish in time")]
    Timeout,
    #[error(
        "the login process did not respond to that code within {}s; \
         start the sign-in again",
        CODE_TIMEOUT.as_secs()
    )]
    NoResponse,
    #[error("{0}")]
    Spawn(String),
}

type Sessions = std::sync::Arc<Mutex<HashMap<Uuid, Pending>>>;

pub struct LoginSessions {
    inner: Sessions,
    /// Sign-ins that have a child but no entry in `inner`: one still waiting
    /// for its URL, or one taken out to be fed its code.
    busy: std::sync::Arc<std::sync::Mutex<Busy>>,
    /// Held for writing across a sweep of a node's uid, so that no sign-in can
    /// start between the check for one and the kill.
    sweeping: tokio::sync::RwLock<()>,
    /// A field for the same reason `ttl` is: these tests spawn real shells on
    /// a host running six agents, where a process can take twenty seconds to
    /// start. A production constant is not a budget a test should inherit.
    url_timeout: Duration,
    /// A field rather than a constant so the expiry path can be tested at
    /// speed. Production always uses `SESSION_TTL`.
    ttl: Duration,
}

#[derive(Debug, Default)]
struct Busy {
    marks: Vec<(Uuid, NodeUid)>,
    cancels: HashMap<Uuid, u64>,
    all_cancels: u64,
    /// Nodes whose login ran out of time, so that its code is told so.
    expired: std::collections::HashSet<Uuid>,
}

impl Busy {
    /// Changes whenever a cancel reaches `node`'s sign-in.
    fn stamp(&self, node: Uuid) -> (u64, u64) {
        let own = self.cancels.get(&node).copied().unwrap_or(0);
        (self.all_cancels, own)
    }
}

/// A sign-in under way. While this lives, [`LoginSessions::sweep_unless_signing_in`]
/// spares its uid, so hold it until whatever the login left has been read.
#[derive(Debug)]
pub struct SignInGuard {
    busy: std::sync::Arc<std::sync::Mutex<Busy>>,
    entry: (Uuid, NodeUid),
    stamp: (u64, u64),
}

impl SignInGuard {
    /// A cancel has arrived since this was made: save nothing from the login.
    pub fn cancelled(&self) -> bool {
        self.busy.lock().unwrap().stamp(self.entry.0) != self.stamp
    }
}

impl Drop for SignInGuard {
    fn drop(&mut self) {
        let mut busy = self.busy.lock().unwrap();
        if let Some(at) = busy.marks.iter().position(|m| *m == self.entry) {
            busy.marks.swap_remove(at);
        }
    }
}

impl Default for LoginSessions {
    fn default() -> Self {
        Self {
            inner: Sessions::default(),
            busy: Default::default(),
            sweeping: Default::default(),
            ttl: SESSION_TTL,
            // Under test, a budget the machine cannot blow through. These
            // tests spawn real shells on a host running six agents, and a
            // production constant is not a budget a test should inherit.
            #[cfg(test)]
            url_timeout: GENEROUS_TEST_URL_TIMEOUT,
            #[cfg(not(test))]
            url_timeout: URL_TIMEOUT,
        }
    }
}

impl LoginSessions {
    /// Start a login and return the URL the user must visit.
    ///
    /// Any login already in flight for this node is killed first: a second
    /// `begin` means the user gave up on the first, and leaving that child
    /// alive would leak a process per retry.
    pub async fn begin(
        &self,
        node: Uuid,
        program: &str,
        config_dir: &Path,
        run_as: NodeUid,
    ) -> Result<(Uuid, String), LoginError> {
        // Read before anything is awaited: a `cancel_all` cannot name a
        // sign-in that is not marked yet.
        let all_cancels = self.busy.lock().unwrap().all_cancels;
        self.cancel(node).await;
        let mark = {
            let _no_sweep = self.sweeping.read().await;
            self.mark(node, run_as)
        };
        if mark.stamp.0 != all_cancels {
            return Err(LoginError::Expired);
        }

        let unmade = |e| LoginError::Spawn(format!("could not make the login directory: {e}"));
        crate::as_node::mkdir(run_as, config_dir, 0o700)
            .await
            .map_err(unmade)?;
        let tmp = config_dir.join(CLI_TMP);
        crate::as_node::mkdir(run_as, &tmp, 0o700)
            .await
            .map_err(unmade)?;
        let mut cmd = crate::spawn::child_command(program, run_as, config_dir);
        cmd.args(["auth", "login", "--claudeai"])
            // The node's own config dir, so this login belongs to this agent
            // and not to every agent in the sandbox.
            .env("CLAUDE_CONFIG_DIR", config_dir)
            .env("HOME", config_dir)
            .env("TMPDIR", &tmp)
            .env("IS_SANDBOX", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|e| LoginError::Spawn(format!("could not start {program}: {e}")))?;
        // Covers this future being dropped before `Pending` takes over.
        let mut guard = KillGuard::new(&child, run_as);
        let stdin = child.stdin.take().expect("stdin piped");
        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");

        // Pump BOTH streams from the start, and look for the URL in whatever
        // arrives. The URL was read from stdout only, which assumed something
        // about a CLI this engine does not own: an interactive prompt
        // routinely goes to stderr, and if it does, `begin` waits the full
        // timeout and answers 504 -- an operator staring at a gateway error
        // for a sign-in that was working fine on the other side of the pipe.
        let output = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let mut pumps = spawn_pumps(
            vec![
                Box::new(stdout) as Box<dyn tokio::io::AsyncRead + Unpin + Send>,
                Box::new(stderr) as Box<dyn tokio::io::AsyncRead + Unpin + Send>,
            ],
            &output,
        );

        let url = match wait_for_url(&output, &mut child, &mut pumps, self.url_timeout).await {
            Ok(url) => url,
            Err(e) => {
                let _ = crate::as_node::kill(&mut child, run_as).await;
                guard.disarm();
                return Err(e);
            }
        };

        guard.disarm();
        let session = Uuid::new_v4();
        let mut pending = Pending {
            session,
            started: Instant::now(),
            child,
            run_as,
            stdin,
            output,
            pumps,
        };
        {
            let mut sessions = self.inner.lock().await;
            if mark.cancelled() {
                drop(sessions);
                let _ = crate::as_node::kill(&mut pending.child, run_as).await;
                return Err(LoginError::Expired);
            }
            sessions.insert(node, pending);
        }
        self.arm_expiry(node, session);
        Ok((session, url))
    }

    /// Feed the pasted code to the waiting child and report what it made of it.
    ///
    /// A cancel that arrives while the child is deciding wins: the answer is
    /// [`LoginError::Expired`], whatever the child said.
    pub async fn complete(
        &self,
        node: Uuid,
        session: Option<Uuid>,
        code: &str,
    ) -> Result<SignInGuard, LoginError> {
        let (mut pending, mark) = {
            let mut guard = self.inner.lock().await;
            let Some(pending) = guard.remove(&node) else {
                return Err(match self.busy.lock().unwrap().expired.contains(&node) {
                    true => LoginError::Expired,
                    false => LoginError::NoSession,
                });
            };
            let mark = self.mark(node, pending.run_as);
            (pending, mark)
        };

        if pending.started.elapsed() > self.ttl {
            let _ = crate::as_node::kill(&mut pending.child, pending.run_as).await;
            return Err(LoginError::Expired);
        }
        // A stale tab finishing an old login would otherwise complete a session
        // the user has already restarted.
        if let Some(s) = session {
            if s != pending.session {
                let _ = crate::as_node::kill(&mut pending.child, pending.run_as).await;
                return Err(LoginError::Expired);
            }
        }

        // Everything after this point is the CLI's response to THIS code, so
        // a rejection can be recognised without the greeting matching first.
        let before = pending.output.lock().map(|o| o.len()).unwrap_or(0);

        let line = format!("{}\n", code.trim());
        if pending.stdin.write_all(line.as_bytes()).await.is_err() {
            // The child is already gone, which means it has already said why.
            // Reporting "the login process had already exited" would replace
            // the CLI's own reason with a description of our plumbing.
            let _ = crate::as_node::kill(&mut pending.child, pending.run_as).await;
            drain(std::mem::take(&mut pending.pumps)).await;
            return Err(LoginError::Rejected(tail(&pending.output)));
        }
        let _ = pending.stdin.flush().await;

        let outcome = verdict(&mut pending, before).await;
        if mark.cancelled() {
            let _ = crate::as_node::kill(&mut pending.child, pending.run_as).await;
            return Err(LoginError::Expired);
        }
        outcome.map(|()| mark)
    }

    /// Collect this login once its TTL is up, so `SESSION_TTL` is a fact
    /// rather than a comment.
    ///
    /// A timer per login rather than one sweep loop over all of them: the
    /// engine is required to idle at ~0 CPU, and a sandbox where nobody is
    /// signing in should not be waking up to discover that. `begin` also
    /// evicts, but a user who starts one login and walks away never calls
    /// `begin` again — so without this, nothing would ever reap that child.
    fn arm_expiry(&self, node: Uuid, session: Uuid) {
        let sessions = self.inner.clone();
        let busy = self.busy.clone();
        let ttl = self.ttl;
        tokio::spawn(async move {
            tokio::time::sleep(ttl).await;
            let mut guard = sessions.lock().await;
            // Only if it is still THIS login: a retry replaces the entry, and
            // the new child must outlive the old one's timer.
            if guard.get(&node).is_some_and(|p| p.session == session) {
                // Dropping the Pending kills the child.
                guard.remove(&node);
                busy.lock().unwrap().expired.insert(node);
            }
        });
    }

    /// Kill any login in flight for a node. Safe to call when there is none.
    pub async fn cancel(&self, node: Uuid) {
        // Counted under `inner`, so that `complete` either finds no entry or
        // sees the count move.
        let mut sessions = self.inner.lock().await;
        {
            let mut busy = self.busy.lock().unwrap();
            *busy.cancels.entry(node).or_insert(0) += 1;
            busy.expired.remove(&node);
        }
        if let Some(mut p) = sessions.remove(&node) {
            let _ = crate::as_node::kill(&mut p.child, p.run_as).await;
        }
    }

    /// [`Self::cancel`] for every node, including a `begin` already called
    /// that has not marked itself yet.
    pub async fn cancel_all(&self) {
        let mut sessions = self.inner.lock().await;
        {
            let mut busy = self.busy.lock().unwrap();
            busy.all_cancels += 1;
            busy.expired.clear();
        }
        for (_, mut p) in sessions.drain() {
            let _ = crate::as_node::kill(&mut p.child, p.run_as).await;
        }
    }

    /// Run `sweep`, which kills everything under `run_as`, unless a sign-in of
    /// `node`'s is running under that uid.
    pub async fn sweep_unless_signing_in<T>(
        &self,
        node: Uuid,
        run_as: NodeUid,
        sweep: impl std::future::Future<Output = T>,
    ) -> Option<T> {
        let _no_new_sign_in = self.sweeping.write().await;
        let signing_in = {
            let sessions = self.inner.lock().await;
            sessions.get(&node).is_some_and(|p| p.run_as == run_as)
                || self.busy.lock().unwrap().marks.contains(&(node, run_as))
        };
        match signing_in {
            true => None,
            false => Some(sweep.await),
        }
    }

    fn mark(&self, node: Uuid, run_as: NodeUid) -> SignInGuard {
        let entry = (node, run_as);
        let mut busy = self.busy.lock().unwrap();
        busy.marks.push(entry);
        SignInGuard {
            busy: self.busy.clone(),
            entry,
            stamp: busy.stamp(node),
        }
    }

    /// Drop logins that have outlived their TTL, killing their children.
    ///
    /// Called on `begin`, so an abandoned login cannot hold a process forever
    /// just because nobody came back to it.
    pub async fn evict_expired(&self) {
        let mut guard = self.inner.lock().await;
        let stale: Vec<Uuid> = guard
            .iter()
            .filter(|(_, p)| p.started.elapsed() > self.ttl)
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            if let Some(mut p) = guard.remove(&id) {
                self.busy.lock().unwrap().expired.insert(id);
                let _ = crate::as_node::kill(&mut p.child, p.run_as).await;
            }
        }
    }

    #[cfg(test)]
    fn with_ttl(ttl: Duration) -> Self {
        Self {
            busy: Default::default(),
            sweeping: Default::default(),
            inner: Sessions::default(),
            ttl,
            url_timeout: GENEROUS_TEST_URL_TIMEOUT,
        }
    }

    #[cfg(test)]
    async fn len(&self) -> usize {
        self.inner.lock().await.len()
    }
}

/// How long the CLI may take to renew a login before it is called failed.
pub const REFRESH_TIMEOUT: Duration = Duration::from_secs(60);

/// OAuth error codes that mean the grant itself is dead. Matched only as
/// whole words, and deliberately NOT including a bare "revoked": a TLS fault
/// reports `CERT_REVOKED`, and calling a network problem a dead credential
/// parks a board that only needed a retry.
///
/// The real CLI does not print these for a failed headless refresh — see
/// [`classify_refresh_failure`] — so they are a belt for a future version that
/// does, never the signal this relies on.
const DEAD_GRANT_CODES: &[&str] = &[
    "invalid_grant",
    "invalid_refresh_token",
    "expired_refresh_token",
];

/// The HTTP status the CLI's own error message carries, if it carries one.
///
/// `claude auth login` renews through axios, whose default `validateStatus`
/// rejects anything >= 400, so the error that surfaces is axios's own and its
/// message is literally `Request failed with status code 400` (verified by
/// disassembling claude 2.1.269). That number is the only account of WHY the
/// refresh failed that reaches us, so it is what the decision keys on.
fn http_status_in(said: &str) -> Option<u16> {
    const MARKER: &str = "status code ";
    let at = said.find(MARKER)? + MARKER.len();
    let digits: String = said[at..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// Is this failure worth trying again, or is the login dead until a person
/// signs in?
///
/// Keyed on the exchange's HTTP status, because that is what the CLI actually
/// reports. A refused grant is 4xx and no amount of retrying changes it; a
/// server or transport fault is 5xx or has no status at all, and usually
/// passes. **When the signal is ambiguous — no status anywhere in the output —
/// this answers "try again", and the CALLER bounds how often** (see
/// `supervisor::refresh`'s attempt cap): an unrecognised message must not
/// become an infinite loop, and it must not park a board that would have
/// recovered on its own either.
pub(crate) fn classify_refresh_failure(said: &str) -> (bool, Option<u16>) {
    let status = http_status_in(said);
    let permanent = match status {
        // The grant was refused: a dead or rotated-away refresh token, a
        // revoked one, or one this client may not use.
        Some(400..=403) => true,
        // Rate limited, gone, or the server failed: all worth another try.
        Some(_) => false,
        None => said
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|word| DEAD_GRANT_CODES.contains(&word)),
    };
    (permanent, status)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshFailure {
    /// The CLI's own words, with the refresh token redacted out of them.
    pub reason: String,
    /// The refresh token is dead; retrying cannot help, a person must sign in.
    pub permanent: bool,
    /// Nothing in the output said what went wrong: no HTTP status, no known
    /// OAuth code. Retried like any other transient failure, but this is the
    /// case an attempt cap exists to bound — a classified 5xx is already
    /// bounded by the token's own remaining life.
    pub ambiguous: bool,
}

/// Renew a login by having the CLI do it: `claude auth login` with
/// `CLAUDE_CODE_OAUTH_REFRESH_TOKEN`, run in `dir`, which the CLI writes the
/// renewed store into.
///
/// Claude Code performs the token exchange with its own client, exactly as it
/// does in-process; Wheel only decides when. The refresh token travels in the
/// environment, never argv, which any uid can read.
pub async fn refresh_via_cli(
    program: &str,
    dir: &Path,
    refresh_token: &str,
    scopes: &[String],
    timeout: Duration,
    run_as: NodeUid,
) -> Result<(), RefreshFailure> {
    let transient = |reason: String| RefreshFailure {
        reason,
        permanent: false,
        ambiguous: true,
    };
    let unmade = |e| transient(format!("could not make a directory to renew in: {e}"));
    crate::as_node::mkdir(run_as, dir, 0o700)
        .await
        .map_err(unmade)?;
    let tmp = dir.join(CLI_TMP);
    crate::as_node::mkdir(run_as, &tmp, 0o700)
        .await
        .map_err(unmade)?;
    let mut cmd = crate::spawn::child_command(program, run_as, dir);
    cmd.args(["auth", "login"])
        .env("CLAUDE_CONFIG_DIR", dir)
        .env("HOME", dir)
        .env("TMPDIR", &tmp)
        .env("CLAUDE_CODE_OAUTH_REFRESH_TOKEN", refresh_token)
        .env("CLAUDE_CODE_OAUTH_SCOPES", scopes.join(" "))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = cmd
        .spawn()
        .map_err(|e| transient(format!("could not start {program}: {e}")))?;
    let mut guard = KillGuard::new(&child, run_as);
    let out = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Err(_) => {
            return Err(transient(format!(
                "the CLI did not finish renewing the login within {}s",
                timeout.as_secs()
            )))
        }
        Ok(Err(e)) => return Err(transient(format!("waiting for the CLI failed: {e}"))),
        Ok(Ok(out)) => out,
    };
    // Reaped: its pid may already be someone else's.
    guard.disarm();
    if out.status.success() {
        return Ok(());
    }
    let said = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    let said = crate::vault::redact(&said, &[refresh_token.to_string()]);
    let (permanent, status) = classify_refresh_failure(&said);
    let reason = match status {
        Some(code) => format!("{} (HTTP {code})", clean(&said)),
        None => clean(&said),
    };
    Err(RefreshFailure {
        permanent,
        ambiguous: status.is_none() && !permanent,
        reason,
    })
}

/// Decide what happened to a submitted code, without waiting for an exit that
/// may never come.
///
/// Three outcomes race: the child exits (its status is the answer), the child
/// prints a rejection and prompts again (the common failure, and the one that
/// used to hang until the caller gave up), or nothing happens at all. A login
/// that answers nothing is reported as such rather than as a gateway timeout
/// somewhere further up, where nobody can tell it was the code that was wrong.
async fn verdict(pending: &mut Pending, before: usize) -> Result<(), LoginError> {
    let deadline = Instant::now() + CODE_TIMEOUT;
    loop {
        match pending.child.try_wait() {
            Ok(Some(status)) => {
                let pumps = std::mem::take(&mut pending.pumps);
                drain(pumps).await;
                return if status.success() {
                    Ok(())
                } else {
                    Err(LoginError::Rejected(tail_since(&pending.output, before)))
                };
            }
            Err(e) => return Err(LoginError::Rejected(e.to_string())),
            Ok(None) => {}
        }

        if let Some(reason) = rejection_since(&pending.output, before) {
            // It is still running and waiting for another code. We are not
            // going to give it one, so it must not outlive this answer.
            let _ = crate::as_node::kill(&mut pending.child, pending.run_as).await;
            return Err(LoginError::Rejected(reason));
        }

        if Instant::now() >= deadline {
            let _ = crate::as_node::kill(&mut pending.child, pending.run_as).await;
            return Err(LoginError::NoResponse);
        }
        tokio::time::sleep(VERDICT_POLL).await;
    }
}

/// Everything the child said since `from`, if it looks like a refusal.
fn rejection_since(
    output: &std::sync::Arc<std::sync::Mutex<String>>,
    from: usize,
) -> Option<String> {
    let text = output.lock().ok()?.clone();
    let fresh = text.get(from..)?.trim();
    if fresh.is_empty() {
        return None;
    }
    let lower = fresh.to_ascii_lowercase();
    REJECTION_MARKERS
        .iter()
        .any(|m| lower.contains(m))
        .then(|| clean(fresh))
}

fn tail_since(output: &std::sync::Arc<std::sync::Mutex<String>>, from: usize) -> String {
    let text = output.lock().map(|o| o.clone()).unwrap_or_default();
    let fresh = text.get(from..).unwrap_or("").trim();
    if fresh.is_empty() {
        // Nothing new: the whole transcript is better than nothing at all.
        return tail(output);
    }
    clean(fresh)
}

/// Start a reader per stream, appending everything into one buffer.
///
/// Extracted so a test can create the exact situation the drain exists for:
/// readers that have not yet been polled while the child is already gone.
fn spawn_pumps(
    streams: Vec<Box<dyn tokio::io::AsyncRead + Unpin + Send>>,
    output: &std::sync::Arc<std::sync::Mutex<String>>,
) -> Vec<tokio::task::JoinHandle<()>> {
    streams
        .into_iter()
        .map(|stream| {
            let output = output.clone();
            tokio::spawn(async move {
                // read_until rather than lines(): the prompt the CLI writes
                // before waiting for input carries no newline, so a
                // line-oriented reader never yields it -- and it is the thing
                // that says the CLI is ready for a code.
                let mut reader = BufReader::new(stream);
                let mut buf = Vec::new();
                loop {
                    buf.clear();
                    match reader.read_until(b'\n', &mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if let Ok(mut o) = output.lock() {
                                o.push_str(&String::from_utf8_lossy(&buf));
                            }
                        }
                    }
                }
            })
        })
        .collect()
}

/// Wait for the pipe readers to finish before reporting what the child said.
///
/// `wait()` returns when the process exits, which is NOT when its output has
/// been read: the pumps are separate tasks, and the last line can still be in
/// flight. Without this the rejection reason is whatever happened to have
/// arrived -- often nothing, so the operator is told "the CLI rejected it
/// without saying why" while the CLI's actual reason is a few microseconds
/// behind. It won the race on macOS and lost it on Linux CI, which is the
/// clearest possible sign it was a race and not a platform difference.
///
/// The pipes are already closed by the exit, so these finish immediately; the
/// timeout is only so a wedged reader cannot hold the login open.
async fn drain(pumps: Vec<tokio::task::JoinHandle<()>>) {
    let _ = tokio::time::timeout(DRAIN_TIMEOUT, async {
        for p in pumps {
            let _ = p.await;
        }
    })
    .await;
}

/// The CLI's stdin prompt, which carries no newline and therefore ends up
/// glued to the front of whatever it says next.
const PASTE_PROMPT: &str = "Paste code here if prompted >";

fn tail(output: &std::sync::Arc<std::sync::Mutex<String>>) -> String {
    let text = output.lock().map(|o| o.clone()).unwrap_or_default();
    clean(&text)
}

/// The last few lines, with the CLI's stdin prompt stripped out.
///
/// Without this the operator is told "that code was not accepted: Paste code
/// here if prompted > Login failed: ..." — the prompt is furniture, and the
/// reason is the part they need.
fn clean(text: &str) -> String {
    let text = text.replace(PASTE_PROMPT, " ");
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "the CLI rejected it without saying why".to_string()
    } else {
        trimmed.rsplit('\n').take(3).collect::<Vec<_>>().join(" ")
    }
}

/// Pull the authorize URL out of the CLI's greeting.
///
/// Matches on `https://` rather than the sentence around it: the wording
/// ("If the browser didn't open, visit: ") is cosmetic and has no contract
/// behind it, while a URL on its own line does.
/// Pull the authorize URL out of whatever the CLI has said so far.
///
/// Matches on `https://` rather than the sentence around it: the wording
/// ("If the browser didn't open, visit: ") is cosmetic and has no contract
/// behind it, while a URL does.
fn extract_url(text: &str) -> Option<String> {
    let start = text.find("https://")?;
    let rest = &text[start..];
    // Stop at the first whitespace: the URL may be followed by more output
    // on the same read, and a trailing prompt must not become part of it.
    let end = rest.find(|c: char| c.is_whitespace()).unwrap_or(rest.len());
    let url = rest[..end].trim_end_matches(['.', ',']);
    (!url.is_empty()).then(|| url.to_string())
}

/// Watch everything the child says until an authorize URL appears.
///
/// Polls the shared buffer rather than owning a pipe, so it does not care
/// which stream the CLI chose — and notices if the child gives up first,
/// which is a different failure from "it is taking a while" and deserves the
/// child's own words rather than a timeout.
async fn wait_for_url(
    output: &std::sync::Arc<std::sync::Mutex<String>>,
    child: &mut Child,
    pumps: &mut Vec<tokio::task::JoinHandle<()>>,
    budget: Duration,
) -> Result<String, LoginError> {
    let deadline = Instant::now() + budget;
    loop {
        let text = output.lock().map(|o| o.clone()).unwrap_or_default();
        if let Some(url) = extract_url(&text) {
            return Ok(url);
        }
        if let Ok(Some(_)) = child.try_wait() {
            // Exit is not the same event as "its output has been read": the
            // pumps are separate tasks and the last line can still be in
            // flight. Without this the operator is told the login "ended
            // before printing a URL" with NO reason attached, while the
            // reason is microseconds behind — the same race that was fixed on
            // the `complete` path and left here. QA's gate caught it failing
            // under load.
            //
            // Demonstrated, not merely reasoned: removing this line makes
            // `a_dead_childs_reason_is_read_before_it_is_reported` fail with
            // the exact text QA's gate reported — "the CLI rejected it without
            // saying why".
            drain(std::mem::take(pumps)).await;
            let said = clean(&output.lock().map(|o| o.clone()).unwrap_or_default());
            return Err(LoginError::Spawn(format!(
                "the login process ended before printing a URL: {said}"
            )));
        }
        if Instant::now() >= deadline {
            return Err(LoginError::Timeout);
        }
        tokio::time::sleep(VERDICT_POLL).await;
    }
}

#[cfg(test)]
mod tests {
    fn node_uid() -> NodeUid {
        NodeUid::for_slot(0).expect("no uid block in this test binary")
    }

    use super::*;

    /// Written by a child, not by this process. A writable descriptor held here
    /// is inherited by whatever another test forks meanwhile, and until that
    /// execs, running the stub fails with "Text file busy". Renaming the file
    /// does not help: it is the same inode.
    fn write_stub(path: &Path, body: impl AsRef<[u8]>) {
        use std::io::Write as _;
        let mut writer = std::process::Command::new("sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = writer.stdin.take().unwrap();
        input.write_all(body.as_ref()).unwrap();
        drop(input);
        assert!(writer.wait().unwrap().success());
    }

    /// The exact bytes `claude 2.1.261` prints, captured from a real run.
    const REAL_GREETING: &str = "Opening browser to sign in…\n\
        If the browser didn't open, visit: https://claude.com/cai/oauth/authorize?code=true&client_id=9d1c250a-e61b-44d9-88ed-5944d1962f5e&response_type=code&redirect_uri=https%3A%2F%2Fplatform.claude.com%2Foauth%2Fcode%2Fcallback&scope=org%3Acreate_api_key+user%3Aprofile&code_challenge=pyIagh&code_challenge_method=S256&state=m9gz12oZ\n\
        Paste code here if prompted > ";

    #[test]
    fn the_url_is_pulled_out_of_the_real_cli_greeting() {
        let url = extract_url(REAL_GREETING).unwrap();
        assert!(url.starts_with("https://claude.com/cai/oauth/authorize?"));
        // The whole query string matters: without `state` the callback cannot
        // be tied back to this attempt.
        assert!(url.contains("state=m9gz12oZ"), "state must survive: {url}");
        assert!(url.contains("code_challenge=pyIagh"), "PKCE must survive");
        // The prose around it must not be dragged in, and neither must the
        // prompt that follows it on the next line.
        assert!(!url.contains("visit"), "prose leaked into the url: {url}");
        assert!(
            !url.contains("Paste"),
            "the prompt leaked into the url: {url}"
        );
        assert!(!url.contains('\n'));
    }

    #[test]
    fn nothing_that_is_not_a_url_is_mistaken_for_one() {
        assert!(extract_url("").is_none());
        assert!(extract_url("Opening browser to sign in…").is_none());
        assert!(extract_url("some unrelated failure").is_none());
    }

    /// The bug this was: the URL was read from stdout ONLY. An interactive
    /// CLI routinely prompts on stderr, and if it does, `begin` waits the
    /// full 30s and answers 504 — which the operator sees as a broken
    /// service for a sign-in that was working fine on the other side of the
    /// pipe. Whichever stream it chooses, we must find it.
    #[tokio::test]
    async fn the_url_is_found_even_when_the_cli_prints_it_to_stderr() {
        let dir = std::env::temp_dir().join(format!(
            "wheel-oauth-stderr-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("claude-stub");
        write_stub(
            &program,
            "#!/bin/sh\n\
             echo 'Opening browser to sign in…' >&2\n\
             echo 'visit: https://claude.com/cai/oauth/authorize?state=onstderr' >&2\n\
             printf 'Paste code here if prompted > ' >&2\n\
             read code\n\
             exit 0\n",
        );

        let s = LoginSessions::default();
        let (_, url) = s
            .begin(
                Uuid::new_v4(),
                &program.display().to_string(),
                &dir.join("creds"),
                node_uid(),
            )
            .await
            .unwrap();

        assert!(url.contains("state=onstderr"), "{url}");
        // No timing assertion: `begin` returning Ok IS the proof that the URL
        // was found before the deadline, and anything tighter only fails when
        // the machine is busy.
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A child that dies without offering a URL must report ITS reason, not
    /// a timeout — those send an operator to completely different places.
    #[tokio::test]
    async fn a_login_that_dies_without_a_url_reports_what_it_said() {
        let dir = std::env::temp_dir().join(format!(
            "wheel-oauth-dies-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("claude-stub");
        // One line and an immediate exit: the shape that failed in QA's gate.
        //
        // This test asserts the PROPERTY through the public entry point but
        // cannot force the race — the window is a scheduling accident here.
        // `a_dead_childs_reason_is_read_before_it_is_reported` constructs it
        // deterministically instead.
        write_stub(
            &program,
            "#!/bin/sh\necho 'some unrelated failure' >&2\nexit 1\n",
        );

        let s = LoginSessions::default();
        let err = s
            .begin(
                Uuid::new_v4(),
                &program.display().to_string(),
                &dir.join("creds"),
                node_uid(),
            )
            .await
            .unwrap_err();

        let msg = err.to_string();
        assert!(msg.contains("ended before printing a URL"), "{msg}");
        assert!(
            msg.contains("some unrelated failure"),
            "the reason must be carried to the operator: {msg}"
        );
        // Reporting the child's own words rather than a timeout is the
        // property; the error variant proves which path ran.
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn the_reason_does_not_carry_the_cli_prompt_as_furniture() {
        let out = std::sync::Arc::new(std::sync::Mutex::new(
            "Paste code here if prompted > Login failed: Request failed with status code 400\n"
                .to_string(),
        ));
        let reason = tail(&out);
        assert!(
            reason.starts_with("Login failed"),
            "the reason must lead with the reason: {reason}"
        );
        assert!(!reason.contains("Paste code here"));
    }

    #[tokio::test]
    async fn login_and_renewal_children_keep_temporary_files_in_their_own_dir() {
        let dir = std::env::temp_dir().join(format!("wheel-oauth-tmpdir-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("claude-stub");
        write_stub(
            &program,
            "#!/bin/sh\n\
             [ \"$TMPDIR\" = \"$CLAUDE_CONFIG_DIR/.tmp\" ] && [ -d \"$TMPDIR\" ] || exit 1\n\
             [ -n \"$CLAUDE_CODE_OAUTH_REFRESH_TOKEN\" ] && exit 0\n\
             echo 'visit: https://claude.com/cai/oauth/authorize?state=tmp'\n\
             read code\n",
        );
        let program = program.display().to_string();

        LoginSessions::default()
            .begin(Uuid::new_v4(), &program, &dir.join("creds"), node_uid())
            .await
            .expect("the login child's TMPDIR");
        refresh_via_cli(
            &program,
            &dir.join("renew"),
            "refresh-token",
            &[],
            Duration::from_secs(10),
            node_uid(),
        )
        .await
        .expect("the renewal child's TMPDIR");
        for made in ["creds/.tmp", "renew/.tmp"] {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(made))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700, "{made}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn completing_without_beginning_is_a_clear_error() {
        let s = LoginSessions::default();
        let err = s.complete(Uuid::new_v4(), None, "code").await.unwrap_err();
        assert!(matches!(err, LoginError::NoSession));
    }

    #[tokio::test]
    async fn a_second_begin_replaces_the_first_rather_than_leaking_it() {
        let s = LoginSessions::default();
        let node = Uuid::new_v4();
        let dir = std::env::temp_dir().join(format!("wheel-oauth-{}", std::process::id()));

        // `true` prints no URL, so begin fails — but the important part is
        // that a failed begin leaves nothing behind to leak.
        let _ = s.begin(node, "true", &dir, node_uid()).await;
        assert_eq!(s.len().await, 0, "a failed login must not be retained");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_missing_binary_is_reported_not_panicked() {
        let s = LoginSessions::default();
        let dir = std::env::temp_dir().join("wheel-oauth-missing");
        let err = s
            .begin(
                Uuid::new_v4(),
                "definitely-not-a-real-binary",
                &dir,
                node_uid(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, LoginError::Spawn(_)), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A stub that speaks the CLI's real greeting, then accepts or rejects the
    /// pasted code. Exercises the whole two-call flow with a live child in
    /// between, which is the only part of this that can really go wrong.
    fn stub_cli(name: &str, accept: bool) -> (String, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "wheel-oauth-stub-{name}-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("claude-stub");
        let body = format!(
            "#!/bin/sh\n\
             echo 'Opening browser to sign in…'\n\
             echo 'If the browser didn'\\''t open, visit: https://claude.com/cai/oauth/authorize?code=true&state=abc123'\n\
             printf 'Paste code here if prompted > '\n\
             read code\n\
             if [ \"$code\" = 'good#abc123' ] && [ {accept} -eq 1 ]; then\n\
               mkdir -p \"$CLAUDE_CONFIG_DIR\"\n\
               echo '{{}}' > \"$CLAUDE_CONFIG_DIR/.credentials.json\"\n\
               exit 0\n\
             fi\n\
             echo 'OAuth token exchange failed: 400' >&2\n\
             exit 1\n",
            accept = if accept { 1 } else { 0 }
        );
        write_stub(&path, body);
        (path.display().to_string(), dir)
    }

    #[tokio::test]
    async fn a_good_code_completes_the_login_and_leaves_credentials() {
        let (program, dir) = stub_cli("good", true);
        let creds = dir.join("creds");
        let s = LoginSessions::default();
        let node = Uuid::new_v4();

        let (session, url) = s.begin(node, &program, &creds, node_uid()).await.unwrap();
        assert!(url.starts_with("https://claude.com/cai/oauth/authorize?"));
        assert_eq!(
            s.len().await,
            1,
            "the child must be kept alive between calls"
        );

        s.complete(node, Some(session), "good#abc123")
            .await
            .unwrap();
        assert!(
            creds.join(".credentials.json").exists(),
            "the CLI must have written credentials into the NODE's own dir"
        );
        assert_eq!(s.len().await, 0, "a finished login must not be retained");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_bad_code_is_rejected_with_the_reason_the_cli_gave() {
        let (program, dir) = stub_cli("bad", false);
        let creds = dir.join("creds");
        let s = LoginSessions::default();
        let node = Uuid::new_v4();

        let (session, _) = s.begin(node, &program, &creds, node_uid()).await.unwrap();
        let err = s
            .complete(node, Some(session), "wrong#abc123")
            .await
            .unwrap_err();
        match err {
            LoginError::Rejected(why) => assert!(
                why.contains("400"),
                "the operator needs the CLI's own reason, got: {why}"
            ),
            other => panic!("expected a rejection, got {other}"),
        }
        // A rejected attempt must not leave a child holding the node hostage.
        assert_eq!(s.len().await, 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The regression CI caught. A child that writes its reason and exits
    /// immediately loses a race with the task reading its pipe, so the
    /// operator was told "the CLI rejected it without saying why" while the
    /// real reason sat unread. This stub writes enough that the pump cannot
    /// possibly have finished by the time `wait()` returns.
    #[tokio::test]
    async fn the_reason_survives_a_child_that_exits_the_instant_it_speaks() {
        let dir = std::env::temp_dir().join(format!(
            "wheel-oauth-race-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("claude-stub");
        write_stub(
            &program,
            "#!/bin/sh\n\
             echo 'Opening browser to sign in…'\n\
             echo 'visit: https://claude.com/cai/oauth/authorize?state=abc123'\n\
             printf 'Paste code here if prompted > '\n\
             read code\n\
             i=0\n\
             while [ $i -lt 200 ]; do echo \"noise line $i\" >&2; i=$((i+1)); done\n\
             echo 'OAuth token exchange failed: 400 invalid_grant' >&2\n\
             exit 1\n",
        );

        let s = LoginSessions::default();
        let node = Uuid::new_v4();
        let (session, _) = s
            .begin(
                node,
                &program.display().to_string(),
                &dir.join("creds"),
                node_uid(),
            )
            .await
            .unwrap();

        match s.complete(node, Some(session), "wrong").await.unwrap_err() {
            LoginError::Rejected(why) => {
                assert!(
                    why.contains("400") && why.contains("invalid_grant"),
                    "the CLI's own last words must reach the operator, got: {why}"
                );
            }
            other => panic!("expected a rejection, got {other}"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// S2 from Web: a bad code never answered. The real CLI does not EXIT when
    /// it rejects one -- it prints the reason and prompts again -- so waiting
    /// for an exit waits until the caller gives up, and the operator is shown
    /// a gateway timeout instead of "that code was wrong".
    #[tokio::test]
    async fn a_rejected_code_answers_even_though_the_cli_keeps_running() {
        let dir = std::env::temp_dir().join(format!(
            "wheel-oauth-reprompt-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("claude-stub");
        // Rejects, then waits for another code -- forever, like the real one.
        write_stub(
            &program,
            "#!/bin/sh\n\
             echo 'Opening browser to sign in…'\n\
             echo 'visit: https://claude.com/cai/oauth/authorize?state=abc123'\n\
             while true; do\n\
               printf 'Paste code here if prompted > '\n\
               read code || exit 0\n\
               echo 'Login failed: invalid authorization code' >&2\n\
             done\n",
        );

        let s = LoginSessions::default();
        let node = Uuid::new_v4();
        let (session, _) = s
            .begin(
                node,
                &program.display().to_string(),
                &dir.join("creds"),
                node_uid(),
            )
            .await
            .unwrap();

        let started = Instant::now();
        let err = s
            .complete(node, Some(session), "not-a-real-code")
            .await
            .unwrap_err();

        // Seconds, not the full timeout: the answer is in the output, and
        // waiting for an exit that is not coming is the bug.
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "a rejected code must answer promptly, took {:?}",
            started.elapsed()
        );
        match err {
            LoginError::Rejected(why) => assert!(
                why.contains("invalid authorization code"),
                "the operator needs the CLI's reason: {why}"
            ),
            other => panic!("expected a rejection, got {other}"),
        }
        // The child must not be left running once we have answered.
        assert_eq!(s.len().await, 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The race itself, forced rather than hoped for.
    ///
    /// QA's gate caught `wait_for_url` reporting a dead child's output before
    /// the readers had run, so the operator got "the CLI rejected it without
    /// saying why" instead of the reason. Through `begin` that window is a
    /// scheduling accident I could not reproduce. Here it is constructed: the
    /// child is confirmed DEAD first, the readers are spawned afterwards, and
    /// `wait_for_url` is called with no await in between — so on the
    /// single-threaded test runtime the readers cannot have run, and the
    /// output buffer is empty exactly as it was in the failure.
    #[tokio::test]
    async fn a_dead_childs_reason_is_read_before_it_is_reported() {
        let dir = std::env::temp_dir().join(format!(
            "wheel-oauth-race-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("stub");
        write_stub(&program, "#!/bin/sh\necho 'the real reason' >&2\nexit 1\n");

        let mut child = tokio::process::Command::new(&program)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();

        // Confirm it is gone. Its output is now sitting in the pipe buffer,
        // unread, because nothing is reading yet.
        loop {
            if matches!(child.try_wait(), Ok(Some(_))) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let output = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let mut pumps = spawn_pumps(
            vec![
                Box::new(stdout) as Box<dyn tokio::io::AsyncRead + Unpin + Send>,
                Box::new(stderr) as Box<dyn tokio::io::AsyncRead + Unpin + Send>,
            ],
            &output,
        );
        assert!(
            output.lock().unwrap().is_empty(),
            "the readers must not have run yet, or this proves nothing"
        );

        let err = wait_for_url(&output, &mut child, &mut pumps, Duration::from_secs(5))
            .await
            .unwrap_err()
            .to_string();

        assert!(err.contains("ended before printing a URL"), "{err}");
        assert!(
            err.contains("the real reason"),
            "the child's own words must be read before they are reported: {err}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A stale browser tab must not finish a login the user already restarted.
    #[tokio::test]
    async fn a_code_for_a_superseded_session_is_refused() {
        let (program, dir) = stub_cli("stale", true);
        let creds = dir.join("creds");
        let s = LoginSessions::default();
        let node = Uuid::new_v4();

        let (first, _) = s.begin(node, &program, &creds, node_uid()).await.unwrap();
        let (second, _) = s.begin(node, &program, &creds, node_uid()).await.unwrap();
        assert_ne!(first, second);
        assert_eq!(s.len().await, 1, "the first login must have been killed");

        let err = s
            .complete(node, Some(first), "good#abc123")
            .await
            .unwrap_err();
        assert!(matches!(err, LoginError::Expired), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The leak this exists to prevent: a user who signs in halfway and
    /// closes the tab. Nothing else ever calls `begin` again for that node,
    /// so without an armed timer the `claude auth login` child would sit in
    /// the sandbox forever.
    #[tokio::test]
    async fn an_abandoned_login_is_collected_when_its_ttl_runs_out() {
        let (program, dir) = stub_cli("abandoned", true);
        let creds = dir.join("creds");
        let s = LoginSessions::with_ttl(Duration::from_millis(150));
        let node = Uuid::new_v4();

        let (session, _) = s.begin(node, &program, &creds, node_uid()).await.unwrap();
        assert_eq!(s.len().await, 1);

        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            s.len().await,
            0,
            "an abandoned login must not hold a child process forever"
        );
        // And the handle is genuinely gone, not merely unreachable.
        let why = s
            .complete(node, Some(session), "good#abc123")
            .await
            .unwrap_err();
        assert!(why.to_string().starts_with("sign_in_expired"), "{why}");
        // Until something else happens to it.
        s.cancel(node).await;
        assert!(matches!(
            s.complete(node, Some(session), "good#abc123")
                .await
                .unwrap_err(),
            LoginError::NoSession
        ));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The timer is armed per login, so a retry inherits an older login's
    /// pending timer. That timer must not reap the replacement.
    #[tokio::test]
    async fn an_expiring_timer_does_not_kill_the_login_that_replaced_it() {
        let (program, dir) = stub_cli("replaced", true);
        let creds = dir.join("creds");
        let s = LoginSessions::with_ttl(Duration::from_millis(300));
        let node = Uuid::new_v4();

        s.begin(node, &program, &creds, node_uid()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        // Retry: the first login's timer is still pending and fires at ~300ms.
        let (second, _) = s.begin(node, &program, &creds, node_uid()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert_eq!(
            s.len().await,
            1,
            "the first login's timer reaped the retry that replaced it"
        );
        s.complete(node, Some(second), "good#abc123").await.unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn cancelling_kills_the_child_and_is_idempotent() {
        let (program, dir) = stub_cli("cancel", true);
        let creds = dir.join("creds");
        let s = LoginSessions::default();
        let node = Uuid::new_v4();

        s.begin(node, &program, &creds, node_uid()).await.unwrap();
        s.cancel(node).await;
        assert_eq!(s.len().await, 0);
        s.cancel(node).await;
        assert!(matches!(
            s.complete(node, None, "good#abc123").await.unwrap_err(),
            LoginError::NoSession
        ));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Accepts any code, but only once told to, so a test can act while
    /// `complete` waits.
    fn slow_cli() -> (String, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("wheel-oauth-slow-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("claude-stub");
        write_stub(
            &path,
            "#!/bin/sh\n\
             echo 'visit: https://claude.com/cai/oauth/authorize?code=true&state=abc123'\n\
             read code\n\
             : > \"$CLAUDE_CONFIG_DIR/asked\"\n\
             while [ ! -e \"$CLAUDE_CONFIG_DIR/answer\" ]; do sleep 0.05; done\n",
        );
        (path.display().to_string(), dir)
    }

    async fn completed_under(
        stop: impl for<'a> FnOnce(
            &'a LoginSessions,
            Uuid,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>>,
    ) -> Result<(), LoginError> {
        let (program, dir) = slow_cli();
        let creds = dir.join("creds");
        let s = LoginSessions::default();
        let node = Uuid::new_v4();
        let vault = NodeUid::system(crate::spawn::SystemUid::VaultCredential);
        let (session, _) = s.begin(node, &program, &creds, vault).await.unwrap();

        let (outcome, ()) = tokio::join!(s.complete(node, Some(session), "code"), async {
            while !creds.join("asked").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            stop(&s, node).await;
            std::fs::write(creds.join("answer"), "").unwrap();
        });
        std::fs::remove_dir_all(&dir).ok();
        outcome.map(drop)
    }

    #[tokio::test]
    async fn a_cancel_while_the_child_decides_wins_over_its_yes() {
        assert!(completed_under(|_, _| Box::pin(async {})).await.is_ok());
        let stopped = completed_under(|s, node| Box::pin(s.cancel(node))).await;
        assert!(matches!(stopped, Err(LoginError::Expired)), "{stopped:?}");
        let shut_down = completed_under(|s, _| Box::pin(s.cancel_all())).await;
        assert!(
            matches!(shut_down, Err(LoginError::Expired)),
            "{shut_down:?}"
        );
    }

    #[tokio::test]
    async fn cancel_all_reaches_a_begin_that_is_not_marked_yet() {
        let (program, dir) = stub_cli("unmarked", true);
        let creds = dir.join("creds");
        let s = LoginSessions::default();
        let sweep = s.sweeping.write().await;
        let begin = s.begin(Uuid::new_v4(), &program, &creds, node_uid());
        tokio::pin!(begin);
        let waiting = tokio::time::timeout(Duration::from_millis(100), &mut begin).await;
        assert!(waiting.is_err(), "begin should be held by the sweep");
        s.cancel_all().await;
        drop(sweep);
        assert!(matches!(begin.await, Err(LoginError::Expired)));
        assert!(!creds.exists(), "nothing may be started after cancel_all");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn the_guard_complete_returns_holds_off_a_sparing_sweep() {
        let (program, dir) = stub_cli("guard", true);
        let creds = dir.join("creds");
        let s = LoginSessions::default();
        let node = Uuid::new_v4();
        let (session, _) = s.begin(node, &program, &creds, node_uid()).await.unwrap();
        let guard = s
            .complete(node, Some(session), "good#abc123")
            .await
            .unwrap();

        let swept = std::sync::atomic::AtomicBool::new(false);
        let sweep = || async { swept.store(true, std::sync::atomic::Ordering::SeqCst) };
        s.sweep_unless_signing_in(node, node_uid(), sweep()).await;
        assert!(!swept.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!guard.cancelled());
        s.cancel(node).await;
        assert!(guard.cancelled());
        drop(guard);
        s.sweep_unless_signing_in(node, node_uid(), sweep()).await;
        assert!(swept.load(std::sync::atomic::Ordering::SeqCst));
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod refresh_classifier_tests {
    use super::*;

    /// The exact line the real CLI writes when a refresh token is dead or has
    /// been rotated away, captured by disassembling claude 2.1.269: the token
    /// POST goes through axios, whose default `validateStatus` rejects >= 400,
    /// so what surfaces is axios's own message. The OAuth error code never
    /// appears anywhere in the output.
    const REAL_DEAD_TOKEN: &str = "Login failed: Request failed with status code 400";

    #[test]
    fn a_refused_grant_is_permanent_even_though_the_cli_never_names_the_reason() {
        let (permanent, status) = classify_refresh_failure(REAL_DEAD_TOKEN);
        assert!(permanent, "a 400 on a refresh grant is a dead credential");
        assert_eq!(status, Some(400));

        for code in [400, 401, 403] {
            let said = format!("Login failed: Request failed with status code {code}");
            assert!(
                classify_refresh_failure(&said).0,
                "{code} must be permanent"
            );
        }
    }

    /// The other half: a server or transport fault is not a dead credential,
    /// and parking a board for one would need a person to fix something that
    /// fixed itself.
    #[test]
    fn a_server_or_rate_limit_failure_is_worth_trying_again() {
        for code in [429, 500, 502, 503, 504] {
            let said = format!("Login failed: Request failed with status code {code}");
            let (permanent, status) = classify_refresh_failure(&said);
            assert!(!permanent, "{code} must be retried");
            assert_eq!(status, Some(code));
        }
    }

    /// The trap this classifier replaced: a substring match on "revoked".
    /// A TLS failure says `CERT_REVOKED`, and calling that a dead credential
    /// parks a board that only needed its network back.
    #[test]
    fn a_tls_fault_is_not_mistaken_for_a_dead_credential() {
        for said in [
            "Login failed: unable to verify the first certificate CERT_REVOKED",
            "Login failed: connect ETIMEDOUT 160.79.104.10:443",
            "Login failed: getaddrinfo ENOTFOUND platform.claude.com",
        ] {
            let (permanent, status) = classify_refresh_failure(said);
            assert!(!permanent, "{said:?} is a network fault, not a dead grant");
            assert_eq!(status, None);
        }
    }

    /// A belt for a CLI version that DOES name the OAuth error, matched as a
    /// whole word so it cannot fire on a longer identifier.
    #[test]
    fn an_explicit_oauth_error_code_is_still_read_when_one_appears() {
        assert!(classify_refresh_failure("error: invalid_grant").0);
        assert!(classify_refresh_failure("{\"error\":\"expired_refresh_token\"}").0);
        // ...but not as part of another word.
        assert!(!classify_refresh_failure("not_invalid_grantish").0);
    }

    /// Ambiguity is not permanence: with nothing to key on, the answer is "try
    /// again", and the caller bounds how many times (supervisor::refresh's
    /// attempt cap). Neither an infinite loop nor a board parked on a guess.
    #[test]
    fn an_unreadable_failure_is_retried_rather_than_guessed_either_way() {
        let (permanent, status) = classify_refresh_failure("Login failed: something new");
        assert!(!permanent);
        assert_eq!(status, None);
    }
}
