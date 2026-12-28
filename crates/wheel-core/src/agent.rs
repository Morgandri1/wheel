// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Agents: an agnostic handle on any OpenAI-compatible source.
//!
//! Today "an agent" in Wheel is a Claude/Codex *child process*. That is one
//! [`AgentSource`] among many. This module makes the concept agnostic: an
//! [`Agent`] opens sessions against an [`AgentSource`] (a base URL and
//! credentials, an OpenAI-compatible endpoint, a CLI, anything), and every
//! function that needs an agent takes `Arc<dyn Agent>`.
//!
//! The contract is deliberately session-oriented rather than
//! request/response-per-call, because the board needs both shapes:
//! [`AgentSession`] drives a streaming conversation (what a coding agent does),
//! while [`Agent::ask`] is the one-shot convenience a builder or a summariser
//! wants and is a default method so an implementation only has to provide the
//! session one.
//!
//! ## Why messages are [`AgentMessage`], not `wheel_core::Message`
//!
//! A board message carries delivery state, an envelope, attribution rules — it
//! is the *packet* the board speaks. An agent turn is an OpenAI-shaped
//! role/content pair or tool exchange, which is what a model source actually
//! consumes. Keeping them apart is what lets an [`Agent`] be pointed at a
//! source that has never heard of Wheel, and lets a [`crate::Packet`] be
//! carried by something that has never heard of a `role`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Address, BoxFuture};

/// Where an [`Agent`] gets its intelligence: some OpenAI-compatible source.
///
/// Agnostic by construction — a base URL, a model name and a credential. A
/// source that is not HTTP (a CLI child, an in-process mock) is described by
/// its own [`AgentSource::kind`] and carries whatever it needs in `options`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSource {
    /// The source family: `openai`, `anthropic`, `claude-cli`, `codex-cli`,
    /// `mock`. Open, so a deployment can add one.
    pub kind: String,
    /// Base URL for an HTTP source, or the program name for a CLI source.
    pub endpoint: String,
    /// Model id. `None` = the source's own default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Opaque, source-specific configuration (timeouts, flags, a session dir).
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub options: serde_json::Map<String, Value>,
}

impl AgentSource {
    /// An OpenAI-compatible chat-completions source.
    pub fn openai(base_url: impl Into<String>) -> Self {
        Self {
            kind: "openai".into(),
            endpoint: base_url.into(),
            model: None,
            options: serde_json::Map::new(),
        }
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// An Anthropic Messages-API source. OpenAI-compatible in the sense this
    /// trait means — a base URL, a key, a model — even though its wire shape
    /// differs; the adapter owns that difference, not the trait.
    pub fn anthropic(base_url: impl Into<String>) -> Self {
        Self {
            kind: "anthropic".into(),
            endpoint: base_url.into(),
            model: None,
            options: serde_json::Map::new(),
        }
    }

    pub fn kind(&self) -> &str {
        &self.kind
    }
}

/// One turn's input: what to say to an agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentTurn {
    /// The role this turn's content carries. Kept as a string because a source
    /// may define roles beyond the four that ship (`system`, `user`,
    /// `assistant`, `tool`).
    pub role: String,
    pub content: String,
    /// Tool-call id, for a `tool`-role turn answering a prior
    /// [`AgentEvent::ToolCall`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Structured content, when the source wants more than a string (an image,
    /// a multi-part message). `None` means "use `content`".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parts: Option<Vec<Value>>,
}

impl AgentTurn {
    pub fn user(content: impl Into<String>) -> Self {
        Self::role("user", content)
    }

    pub fn system(content: impl Into<String>) -> Self {
        Self::role("system", content)
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::role("assistant", content)
    }

    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".into(),
            content: content.into(),
            tool_call_id: Some(tool_call_id.into()),
            parts: None,
        }
    }

    pub fn role(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
            tool_call_id: None,
            parts: None,
        }
    }
}

/// A message as an agent source sees it: role + content. The neutral form the
/// conversation is held in.
pub type AgentMessage = AgentTurn;

/// What a live session emits.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    /// The session is live; carries whatever id the source assigned.
    Started { session_id: String },
    /// A chunk of assistant output. May arrive many times per turn.
    Delta { text: String },
    /// The assistant asked for a tool call.
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
    },
    /// The turn finished. THE turn-complete signal, mirroring
    /// `harness::DriverEvent::TurnComplete`.
    Complete {
        text: Option<String>,
        is_error: bool,
        usage: Usage,
    },
    /// A recognised-but-uninteresting event, or an unparseable line. Logged,
    /// never fatal — the same convention the harness parser uses.
    Unknown { raw: String },
    /// The session ended. Always the last event a session returns.
    Closed { reason: Option<String> },
}

/// Tokens and spend for one turn. Cumulative per session, matching how the
/// CLIs report, so a caller tracks deltas rather than a triangular sum
/// (`supervisor/mod.rs`'s `counted_turns` makes the same choice).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    /// The source's own count of turns in this session, cumulative.
    pub turns: Option<u64>,
}

/// One live conversation with an agent source.
pub trait AgentSession: Send {
    /// The id the source assigned, once [`AgentEvent::Started`] has been seen.
    fn session_id(&self) -> Option<&str>;

    /// Write one turn. The whole turn is one call: a source that streams the
    /// answer does so through [`next`](AgentSession::next), not here.
    fn send<'a>(&'a mut self, turn: AgentTurn) -> BoxFuture<'a, Result<(), AgentError>>;

    /// The next event, in order. Once this returns [`AgentEvent::Closed`] it
    /// must not be called again.
    fn next(&mut self) -> BoxFuture<'_, Result<AgentEvent, AgentError>>;

    /// Cancel whatever is in flight. The session stays open; a caller that
    /// wants a fresh one re-opens via [`Agent::open`].
    fn interrupt(&mut self) -> BoxFuture<'_, Result<(), AgentError>>;

    /// Close the session and release the source's resources. Idempotent.
    fn close(&mut self) -> BoxFuture<'_, Result<(), AgentError>>;
}

/// The answer to a one-shot [`Agent::ask`].
#[derive(Debug, Clone, PartialEq)]
pub struct AgentReply {
    pub text: String,
    pub session_id: Option<String>,
    pub usage: Usage,
}

/// An agnostic handle on an OpenAI-compatible source.
///
/// Object-safe: the engine holds `Arc<dyn Agent>` and a deployment swaps the
/// implementation wholesale. Only [`open`](Agent::open) and [`source`](Agent::source)
/// are required; [`ask`](Agent::ask) is provided.
pub trait Agent: Send + Sync {
    /// The source this agent talks to. Used for capability reporting and for
    /// logs, so a mismatch between what a node asked for and what it got is
    /// visible rather than silent.
    fn source(&self) -> &AgentSource;

    /// Open a session, optionally continuing `resume`'s conversation.
    fn open<'a>(
        &'a self,
        resume: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Box<dyn AgentSession>, AgentError>>;

    /// A label for this agent implementation — `openai`, `claude-cli`, `mock`.
    /// Distinct from [`source().kind`](AgentSource::kind) so one implementation
    /// can serve several source kinds.
    fn kind(&self) -> &str {
        "agent"
    }

    /// One-shot: open, send, read until the turn completes, close. Provided so
    /// an implementation that can stream does not also have to hand-write this
    /// loop, and so a caller that only wants an answer names no session.
    fn ask<'a>(&'a self, turn: AgentTurn) -> BoxFuture<'a, Result<AgentReply, AgentError>> {
        Box::pin(async move {
            let mut session = self.open(None).await?;
            // Read the Started event first so the reply carries the id.
            let session_id = loop {
                match session.next().await? {
                    AgentEvent::Started { session_id } => break Some(session_id),
                    AgentEvent::Closed { reason } => {
                        return Err(AgentError::Closed {
                            reason: reason.unwrap_or_else(|| "before the session started".into()),
                        })
                    }
                    _ => continue,
                }
            };
            session.send(turn).await?;
            let mut text = String::new();
            let reply = loop {
                match session.next().await? {
                    AgentEvent::Delta { text: chunk } => text.push_str(&chunk),
                    AgentEvent::Complete {
                        text: final_text,
                        usage,
                        ..
                    } => {
                        // The complete event's text is authoritative when
                        // present; a delta-only source leaves it `None`, in
                        // which case the accumulated deltas are the answer.
                        if let Some(t) = final_text {
                            if text.is_empty() {
                                text = t;
                            }
                        }
                        break AgentReply {
                            text: text.clone(),
                            session_id: session_id.clone(),
                            usage,
                        };
                    }
                    AgentEvent::Closed { reason } => {
                        return Err(AgentError::Closed {
                            reason: reason.unwrap_or_else(|| "mid-turn".into()),
                        })
                    }
                    _ => continue,
                }
            };
            let _ = session.close().await;
            Ok(reply)
        })
    }
}

/// What a caller sends to an agent that is addressed by a [`Address`], so an
/// agent can sit behind the same addressing a socket and a packet use.
pub fn address_for(source: &AgentSource) -> Address {
    Address::new(source.kind.clone(), source.endpoint.clone())
}

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error("the {kind} agent source is unreachable at {endpoint}: {reason}")]
    Unreachable {
        kind: String,
        endpoint: String,
        reason: String,
    },
    #[error("the {kind} agent source refused the request: {status} {body}")]
    Refused {
        kind: String,
        status: u16,
        body: String,
    },
    #[error("the agent session closed: {reason}")]
    Closed { reason: String },
    #[error("the {kind} agent returned something that could not be understood: {reason}")]
    Malformed { kind: String, reason: String },
    #[error("the {kind} agent has no usable credential: {reason}")]
    NeedsAuth { kind: String, reason: String },
    #[error("a {kind} agent source is misconfigured: {reason}")]
    Misconfigured { kind: String, reason: String },
}

impl AgentError {
    pub fn unreachable(
        kind: impl Into<String>,
        endpoint: impl Into<String>,
        reason: impl ToString,
    ) -> Self {
        AgentError::Unreachable {
            kind: kind.into(),
            endpoint: endpoint.into(),
            reason: reason.to_string(),
        }
    }

    pub fn malformed(kind: impl Into<String>, reason: impl Into<String>) -> Self {
        AgentError::Malformed {
            kind: kind.into(),
            reason: reason.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BoxFuture;

    #[test]
    fn source_constructors_name_their_kind_and_carry_a_model() {
        let o = AgentSource::openai("https://api.example/v1");
        assert_eq!(o.kind(), "openai");
        assert_eq!(o.endpoint, "https://api.example/v1");
        assert!(o.model.is_none());

        let a = AgentSource::anthropic("https://api.anthropic.com").with_model("claude-3");
        assert_eq!(a.kind(), "anthropic");
        assert_eq!(a.model.as_deref(), Some("claude-3"));
    }

    #[test]
    fn turn_helpers_set_the_role_for_each_shape() {
        assert_eq!(AgentTurn::user("hi").role, "user");
        assert_eq!(AgentTurn::system("s").role, "system");
        assert_eq!(AgentTurn::assistant("a").role, "assistant");
        let t = AgentTurn::tool("id-1", "result");
        assert_eq!(t.role, "tool");
        assert_eq!(t.tool_call_id.as_deref(), Some("id-1"));
        assert_eq!(AgentTurn::role("custom", "x").role, "custom");
    }

    #[test]
    fn an_error_renders_the_source_it_came_from() {
        let e = AgentError::unreachable("openai", "https://x", "connection refused");
        let msg = e.to_string();
        assert!(msg.contains("openai") && msg.contains("https://x"), "{msg}");
        let m = AgentError::malformed("anthropic", "no text");
        assert!(m.to_string().contains("anthropic"), "{m}");
    }

    /// A minimal agent that answers one turn, to exercise the default `ask`.
    struct OneTurn {
        source: AgentSource,
    }

    impl Agent for OneTurn {
        fn source(&self) -> &AgentSource {
            &self.source
        }
        fn open<'a>(
            &'a self,
            _resume: Option<&'a str>,
        ) -> BoxFuture<'a, Result<Box<dyn AgentSession>, AgentError>> {
            Box::pin(async {
                Ok(Box::new(OneTurnSession {
                    events: vec![
                        AgentEvent::Started {
                            session_id: "s-1".into(),
                        },
                        AgentEvent::Delta { text: "par".into() },
                        AgentEvent::Delta {
                            text: "tial".into(),
                        },
                        AgentEvent::Complete {
                            text: None,
                            is_error: false,
                            usage: Usage {
                                turns: Some(1),
                                ..Usage::default()
                            },
                        },
                    ],
                }) as Box<dyn AgentSession>)
            })
        }
    }

    struct OneTurnSession {
        events: Vec<AgentEvent>,
    }

    impl AgentSession for OneTurnSession {
        fn session_id(&self) -> Option<&str> {
            Some("s-1")
        }
        fn send<'a>(&'a mut self, _turn: AgentTurn) -> BoxFuture<'a, Result<(), AgentError>> {
            Box::pin(async { Ok(()) })
        }
        fn next(&mut self) -> BoxFuture<'_, Result<AgentEvent, AgentError>> {
            Box::pin(async move { Ok(self.events.remove(0)) })
        }
        fn interrupt(&mut self) -> BoxFuture<'_, Result<(), AgentError>> {
            Box::pin(async { Ok(()) })
        }
        fn close(&mut self) -> BoxFuture<'_, Result<(), AgentError>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn the_default_ask_drives_a_session_and_accumulates_deltas() {
        let agent = OneTurn {
            source: AgentSource::openai("x"),
        };
        let reply = agent.ask(AgentTurn::user("hello")).await.unwrap();
        // The deltas accumulate; a `Complete` with no text leaves them as the
        // answer.
        assert_eq!(reply.text, "partial");
        assert_eq!(reply.session_id.as_deref(), Some("s-1"));
        assert_eq!(reply.usage.turns, Some(1));
    }

    /// A session that closes before it starts makes `ask` return the reason,
    /// not a hang.
    struct ClosesImmediately {
        source: AgentSource,
    }

    impl Agent for ClosesImmediately {
        fn source(&self) -> &AgentSource {
            &self.source
        }
        fn open<'a>(
            &'a self,
            _resume: Option<&'a str>,
        ) -> BoxFuture<'a, Result<Box<dyn AgentSession>, AgentError>> {
            Box::pin(async {
                Ok(Box::new(OneTurnSession {
                    events: vec![AgentEvent::Closed {
                        reason: Some("no auth".into()),
                    }],
                }) as Box<dyn AgentSession>)
            })
        }
    }

    #[tokio::test]
    async fn ask_reports_a_session_that_closes_before_starting() {
        let agent = ClosesImmediately {
            source: AgentSource::openai("x"),
        };
        let err = agent.ask(AgentTurn::user("x")).await.unwrap_err();
        assert!(matches!(err, AgentError::Closed { .. }), "{err:?}");
    }

    #[test]
    fn address_for_an_agent_source_names_its_kind_and_endpoint() {
        let a = address_for(&AgentSource::openai("https://api.example/v1"));
        assert_eq!(a.kind(), "openai");
        assert_eq!(a.value(), "https://api.example/v1");
    }

    /// The default `kind()` is the label for an implementation that serves
    /// one source kind. A deployment that serves several overrides it.
    #[test]
    fn the_default_kind_is_the_generic_one() {
        let agent = OneTurn {
            source: AgentSource::openai("https://api.example/v1"),
        };
        assert_eq!(agent.kind(), "agent");
    }

    /// The one-shot `ask` accumulates the deltas into an answer. A source that
    /// sends no final text still answers with what it sent — an empty answer
    /// would be indistinguishable from a source that said nothing.
    #[tokio::test]
    async fn ask_accumulates_the_deltas_into_an_answer() {
        struct Deltas {
            source: AgentSource,
        }
        impl Agent for Deltas {
            fn source(&self) -> &AgentSource {
                &self.source
            }
            fn open<'a>(
                &'a self,
                _resume: Option<&'a str>,
            ) -> BoxFuture<'a, Result<Box<dyn AgentSession>, AgentError>> {
                Box::pin(async {
                    Ok(Box::new(OneTurnSession {
                        events: vec![
                            AgentEvent::Started {
                                session_id: "s-1".into(),
                            },
                            AgentEvent::Delta {
                                text: "hello ".into(),
                            },
                            AgentEvent::Delta {
                                text: "world".into(),
                            },
                            AgentEvent::Complete {
                                text: None,
                                is_error: false,
                                usage: Usage {
                                    input_tokens: None,
                                    output_tokens: None,
                                    cost_usd: None,
                                    turns: None,
                                },
                            },
                        ],
                    }) as Box<dyn AgentSession>)
                })
            }
        }

        let agent = Deltas {
            source: AgentSource::openai("https://api.example/v1"),
        };
        let reply = agent.ask(AgentTurn::user("hi")).await.unwrap();
        assert_eq!(reply.text, "hello world");
        assert_eq!(reply.session_id.as_deref(), Some("s-1"));
    }

    /// A source that closes is reported as closed, with a reason either way.
    ///
    /// The reason differs by WHEN it closed: before the session started, or
    /// mid-turn. A close with no reason of its own still gets one, because a
    /// bare "closed" tells an operator nothing.
    #[tokio::test]
    async fn a_session_that_closes_is_reported_as_closed_with_a_reason() {
        struct ClosesMidTurn {
            source: AgentSource,
        }
        impl Agent for ClosesMidTurn {
            fn source(&self) -> &AgentSource {
                &self.source
            }
            fn open<'a>(
                &'a self,
                _resume: Option<&'a str>,
            ) -> BoxFuture<'a, Result<Box<dyn AgentSession>, AgentError>> {
                Box::pin(async {
                    Ok(Box::new(OneTurnSession {
                        events: vec![
                            AgentEvent::Started {
                                session_id: "s-1".into(),
                            },
                            AgentEvent::Closed { reason: None },
                        ],
                    }) as Box<dyn AgentSession>)
                })
            }
        }

        let agent = ClosesMidTurn {
            source: AgentSource::openai("https://api.example/v1"),
        };
        let err = agent.ask(AgentTurn::user("hi")).await.unwrap_err();
        match err {
            AgentError::Closed { reason } => {
                assert!(
                    reason.contains("mid-turn"),
                    "a close without a reason still gets one: {reason}"
                );
            }
            other => panic!("expected Closed, got {other:?}"),
        }
    }

    /// A session that closes BEFORE it ever started is a different situation
    /// — the source never accepted the turn — and it says so.
    #[tokio::test]
    async fn a_session_that_closes_before_starting_says_so() {
        struct ClosesImmediately {
            source: AgentSource,
        }
        impl Agent for ClosesImmediately {
            fn source(&self) -> &AgentSource {
                &self.source
            }
            fn open<'a>(
                &'a self,
                _resume: Option<&'a str>,
            ) -> BoxFuture<'a, Result<Box<dyn AgentSession>, AgentError>> {
                Box::pin(async {
                    Ok(Box::new(OneTurnSession {
                        events: vec![AgentEvent::Closed { reason: None }],
                    }) as Box<dyn AgentSession>)
                })
            }
        }

        let agent = ClosesImmediately {
            source: AgentSource::openai("https://api.example/v1"),
        };
        let err = agent.ask(AgentTurn::user("hi")).await.unwrap_err();
        match err {
            AgentError::Closed { reason } => {
                assert!(
                    reason.contains("before the session started"),
                    "the reason must say WHEN it closed: {reason}"
                );
            }
            other => panic!("expected Closed, got {other:?}"),
        }
    }
}
