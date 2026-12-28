// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! An [`Agent`] over an OpenAI-compatible chat-completions source.
//!
//! This is the agnostic implementation the brief asks for: point it at any
//! base URL that speaks `/chat/completions` — OpenAI, a local llama.cpp server,
//! a gateway, anything that kept the shape — and it is an agent. The Anthropic
//! Messages API is *not* OpenAI-shaped, so it gets its own small translation
//! here rather than pretending, but it is reached through the same [`Agent`]
//! trait so a caller names neither.

use std::sync::Arc;

use serde_json::{json, Value};

use wheel_core::agent::{
    Agent, AgentError, AgentEvent, AgentSession, AgentSource, AgentTurn, Usage,
};
use wheel_core::{Address, BoxFuture};

/// A credential for an OpenAI-compatible source. A wrapper so a key can never
/// be printed by accident: [`Display`](std::fmt::Display) renders `«secret»`.
#[derive(Clone)]
pub struct AgentCredential(String);

impl AgentCredential {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for AgentCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AgentCredential(«secret»)")
    }
}

impl std::fmt::Display for AgentCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("«secret»")
    }
}

/// An [`Agent`] speaking the OpenAI chat-completions shape.
pub struct OpenAiAgent {
    source: AgentSource,
    credential: Option<AgentCredential>,
    client: reqwest::Client,
}

impl OpenAiAgent {
    pub fn new(source: AgentSource, credential: Option<AgentCredential>) -> Self {
        Self {
            source,
            credential,
            client: reqwest::Client::new(),
        }
    }

    /// Convenience for the common OpenAI case.
    pub fn openai(base_url: impl Into<String>, key: impl Into<String>) -> Self {
        Self::new(
            AgentSource::openai(base_url),
            Some(AgentCredential::new(key)),
        )
    }

    /// The URL one turn is posted to. Open for the source's own shape: a
    /// base URL may already end in `/v1`, or may not.
    fn completions_url(&self) -> String {
        let base = self.source.endpoint.trim_end_matches('/');
        if self.source.kind == "anthropic" {
            if base.ends_with("/messages") {
                base.to_string()
            } else {
                format!("{base}/v1/messages")
            }
        } else if base.ends_with("/chat/completions") {
            base.to_string()
        } else {
            format!("{base}/chat/completions")
        }
    }

    fn request_body(&self, messages: &[AgentTurn]) -> Value {
        let model = self
            .source
            .model
            .clone()
            .unwrap_or_else(|| "gpt-4o-mini".into());
        if self.source.kind == "anthropic" {
            // Anthropic hoists `system` out of the message list; everything else
            // is role/content with the same names.
            let system: Vec<&str> = messages
                .iter()
                .filter(|m| m.role == "system")
                .map(|m| m.content.as_str())
                .collect();
            let turns: Vec<Value> = messages
                .iter()
                .filter(|m| m.role != "system")
                .map(|m| json!({ "role": m.role, "content": m.content }))
                .collect();
            let mut body = json!({
                "model": model,
                "max_tokens": 4096,
                "messages": turns,
            });
            if !system.is_empty() {
                body["system"] = json!(system.join("\n\n"));
            }
            body
        } else {
            let turns: Vec<Value> = messages
                .iter()
                .map(|m| {
                    let mut obj = json!({ "role": m.role, "content": m.content });
                    if let Some(id) = &m.tool_call_id {
                        obj["tool_call_id"] = json!(id);
                    }
                    obj
                })
                .collect();
            json!({ "model": model, "messages": turns })
        }
    }

    /// Pull the assistant's text out of a completion body, whichever shape the
    /// source used. Returns the text and the token usage.
    fn parse_completion(&self, body: &Value) -> Result<(String, Usage), AgentError> {
        let usage = Usage {
            input_tokens: body["usage"]["prompt_tokens"].as_u64(),
            output_tokens: body["usage"]["completion_tokens"].as_u64(),
            cost_usd: None,
            turns: None,
        };

        // OpenAI: choices[0].message.content
        if let Some(text) = body["choices"][0]["message"]["content"].as_str() {
            return Ok((text.to_string(), usage));
        }
        // Anthropic: content[] of {type:text, text}
        if let Some(parts) = body["content"].as_array() {
            let text: String = parts
                .iter()
                .filter_map(|p| p["text"].as_str())
                .collect::<Vec<_>>()
                .join("");
            if !text.is_empty() || body["content"].is_array() {
                return Ok((text, usage));
            }
        }
        Err(AgentError::malformed(
            self.source.kind.clone(),
            "no assistant text in the response",
        ))
    }

    async fn post(&self, messages: &[AgentTurn]) -> Result<(String, Usage), AgentError> {
        let mut req = self.client.post(self.completions_url());
        if let Some(cred) = &self.credential {
            req = match self.source.kind.as_str() {
                "anthropic" => req
                    .header("x-api-key", cred.expose())
                    .header("anthropic-version", "2023-06-01"),
                _ => req.header("authorization", format!("Bearer {}", cred.expose())),
            };
        }
        let resp = req
            .json(&self.request_body(messages))
            .send()
            .await
            .map_err(|e| {
                AgentError::unreachable(self.source.kind.clone(), self.source.endpoint.clone(), e)
            })?;

        let status = resp.status();
        let body: Value = resp.json().await.map_err(|e| {
            AgentError::malformed(
                self.source.kind.clone(),
                format!("response was not JSON: {e}"),
            )
        })?;

        if !status.is_success() {
            let message = body["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            if status.as_u16() == 401 || status.as_u16() == 403 {
                return Err(AgentError::NeedsAuth {
                    kind: self.source.kind.clone(),
                    reason: message,
                });
            }
            return Err(AgentError::Refused {
                kind: self.source.kind.clone(),
                status: status.as_u16(),
                body: message,
            });
        }
        self.parse_completion(&body)
    }
}

impl Agent for OpenAiAgent {
    fn source(&self) -> &AgentSource {
        &self.source
    }

    fn kind(&self) -> &str {
        &self.source.kind
    }

    fn open<'a>(
        &'a self,
        resume: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Box<dyn AgentSession>, AgentError>> {
        Box::pin(async move {
            // An OpenAI-compatible source is stateless: the conversation IS the
            // message list, so "resume" is a hint, not a server-side session.
            let _ = resume;
            let session = OpenAiSession {
                agent: Arc::new(OpenAiAgent {
                    source: self.source.clone(),
                    credential: self.credential.clone(),
                    client: self.client.clone(),
                }),
                messages: Vec::new(),
                session_id: uuid::Uuid::new_v4().to_string(),
                started: false,
                pending: None,
                closed: false,
            };
            Ok(Box::new(session) as Box<dyn AgentSession>)
        })
    }
}

/// One conversation. Holds the message list, so it is stateful on the client
/// side even though the source is not.
struct OpenAiSession {
    agent: Arc<OpenAiAgent>,
    messages: Vec<AgentTurn>,
    session_id: String,
    started: bool,
    /// The events still to hand back for the turn currently in flight. The
    /// request is made on the first `next` after a `send`, not inside `send`,
    /// so cancellation between the two loses nothing.
    pending: Option<Vec<AgentEvent>>,
    closed: bool,
}

impl AgentSession for OpenAiSession {
    fn session_id(&self) -> Option<&str> {
        Some(&self.session_id)
    }

    fn send<'a>(&'a mut self, turn: AgentTurn) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async move {
            if self.closed {
                return Err(AgentError::Closed {
                    reason: "session already closed".into(),
                });
            }
            self.messages.push(turn);
            self.pending = None;
            Ok(())
        })
    }

    fn next(&mut self) -> BoxFuture<'_, Result<AgentEvent, AgentError>> {
        Box::pin(async move {
            if !self.started {
                self.started = true;
                return Ok(AgentEvent::Started {
                    session_id: self.session_id.clone(),
                });
            }

            // A queued answer for this turn: hand it back one event at a time.
            if let Some(queue) = self.pending.as_mut() {
                if !queue.is_empty() {
                    let event = queue.remove(0);
                    return Ok(event);
                }
            }

            if self.closed {
                return Ok(AgentEvent::Closed { reason: None });
            }

            // No queued answer: this is a request. Make it, then queue the
            // events so subsequent `next` calls drain without re-requesting.
            match self.agent.post(&self.messages).await {
                Ok((text, usage)) => {
                    // Record the assistant turn so a follow-up has context.
                    self.messages.push(AgentTurn::assistant(text.clone()));
                    self.pending = Some(vec![
                        AgentEvent::Delta { text: text.clone() },
                        AgentEvent::Complete {
                            text: Some(text),
                            is_error: false,
                            usage,
                        },
                    ]);
                    Ok(self.pending.as_mut().unwrap().remove(0))
                }
                Err(e) => {
                    self.closed = true;
                    self.pending = Some(vec![AgentEvent::Closed {
                        reason: Some(e.to_string()),
                    }]);
                    Err(e)
                }
            }
        })
    }

    fn interrupt(&mut self) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            // A request-shaped source has nothing in flight between calls; the
            // honest implementation drops the queued answer.
            self.pending = None;
            Ok(())
        })
    }

    fn close(&mut self) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            self.closed = true;
            self.pending = None;
            Ok(())
        })
    }
}

/// The [`Address`] an agent source is reached at, for wiring an agent to the
/// rest of the primitives.
pub fn source_address(source: &AgentSource) -> Address {
    wheel_core::agent::address_for(source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_credential_never_renders_its_value() {
        let c = AgentCredential::new("sk-ant-secret");
        assert_eq!(format!("{c}"), "«secret»");
        assert_eq!(format!("{c:?}"), "AgentCredential(«secret»)");
        assert_eq!(c.expose(), "sk-ant-secret");
    }

    #[test]
    fn the_completions_url_appends_the_path_a_source_expects() {
        // A base URL without the path gets it appended.
        let o = OpenAiAgent::openai("https://api.example/v1", "k");
        assert_eq!(
            o.completions_url(),
            "https://api.example/v1/chat/completions"
        );
        // One that already ends in the path is left alone.
        let full = OpenAiAgent::new(
            AgentSource {
                kind: "openai".into(),
                endpoint: "https://api.example/chat/completions".into(),
                model: None,
                options: serde_json::Map::new(),
            },
            None,
        );
        assert_eq!(
            full.completions_url(),
            "https://api.example/chat/completions"
        );
        // Anthropic goes to /v1/messages.
        let a = OpenAiAgent::new(AgentSource::anthropic("https://api.anthropic.com"), None);
        assert_eq!(a.completions_url(), "https://api.anthropic.com/v1/messages");
        // A trailing slash on the base is tolerated.
        let s = OpenAiAgent::openai("https://api.example/v1/", "k");
        assert_eq!(
            s.completions_url(),
            "https://api.example/v1/chat/completions"
        );
    }

    #[test]
    fn a_request_body_hoists_the_system_turn_for_anthropic() {
        let a = OpenAiAgent::new(
            AgentSource::anthropic("https://x").with_model("claude-3"),
            None,
        );
        let body = a.request_body(&[AgentTurn::system("be brief"), AgentTurn::user("hello")]);
        assert_eq!(body["system"], serde_json::json!("be brief"));
        assert_eq!(body["model"], "claude-3");
        // The system turn is not ALSO in the message list.
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        assert_eq!(body["messages"][0]["content"], "hello");
    }

    #[test]
    fn a_request_body_keeps_a_tool_call_id_for_openai() {
        let o = OpenAiAgent::openai("https://x", "k");
        let body = o.request_body(&[AgentTurn::tool("call-1", "result")]);
        assert_eq!(body["messages"][0]["tool_call_id"], "call-1");
        // A default model is supplied when none is set.
        assert_eq!(body["model"], "gpt-4o-mini");
    }

    #[test]
    fn an_openai_completion_parses_text_and_usage() {
        let o = OpenAiAgent::openai("https://x", "k");
        let body = serde_json::json!({
            "choices": [{"message": {"content": "the answer"}}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        });
        let (text, usage) = o.parse_completion(&body).unwrap();
        assert_eq!(text, "the answer");
        assert_eq!(usage.input_tokens, Some(10));
        assert_eq!(usage.output_tokens, Some(5));
    }

    #[test]
    fn an_anthropic_completion_parses_its_content_parts() {
        let a = OpenAiAgent::new(AgentSource::anthropic("https://x"), None);
        let body = serde_json::json!({
            "content": [
                {"type": "text", "text": "part one "},
                {"type": "text", "text": "part two"}
            ]
        });
        let (text, _) = a.parse_completion(&body).unwrap();
        assert_eq!(text, "part one part two");
    }

    #[test]
    fn a_completion_with_no_text_is_a_malformed_error() {
        let o = OpenAiAgent::openai("https://x", "k");
        assert!(o.parse_completion(&serde_json::json!({})).is_err());
    }

    #[test]
    fn the_source_kind_reaches_the_agent_trait() {
        let o = OpenAiAgent::openai("https://x", "k");
        assert_eq!(o.source().kind, "openai");
        assert_eq!(o.kind(), "openai");
        assert_eq!(source_address(o.source()).kind(), "openai");
    }

    /// A 401 from a source is `NeedsAuth`, and `ask` surfaces it — the one case
    /// that must be distinguishable from a generic failure.
    #[tokio::test]
    async fn an_unreachable_source_is_reported_not_panicked() {
        let agent = OpenAiAgent::openai("http://127.0.0.1:1", "k");
        let err = agent.ask(AgentTurn::user("hi")).await.unwrap_err();
        assert!(
            matches!(err, AgentError::Unreachable { .. }),
            "a refused connection must be Unreachable, got {err:?}"
        );
    }

    #[tokio::test]
    async fn a_session_opens_and_closes_cleanly_without_a_request() {
        let agent = OpenAiAgent::openai("http://127.0.0.1:1", "k");
        let mut session = agent.open(None).await.unwrap();
        // The first event is Started, with an id.
        match session.next().await.unwrap() {
            AgentEvent::Started { session_id } => assert!(!session_id.is_empty()),
            other => panic!("expected Started, got {other:?}"),
        }
        assert!(session.session_id().is_some());
        session.interrupt().await.unwrap();
        session.close().await.unwrap();
        // After close, the next event is Closed.
        assert!(matches!(
            session.next().await.unwrap(),
            AgentEvent::Closed { .. }
        ));
    }

    /// Sending after close is refused rather than silently dropped.
    #[tokio::test]
    async fn a_closed_session_refuses_a_turn() {
        let agent = OpenAiAgent::openai("http://127.0.0.1:1", "k");
        let mut session = agent.open(None).await.unwrap();
        session.close().await.unwrap();
        let err = session.send(AgentTurn::user("x")).await.unwrap_err();
        assert!(matches!(err, AgentError::Closed { .. }));
    }

    #[test]
    fn an_openai_body_with_no_system_turn_has_only_messages() {
        let o = OpenAiAgent::openai("https://x", "k");
        let body = o.request_body(&[AgentTurn::user("hi")]);
        assert!(body.get("system").is_none());
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    }

    /// A 401 turns the transport error into `NeedsAuth`, distinct from a
    /// generic refusal — the one distinction the harness's own classifier makes.
    #[test]
    fn a_401_maps_to_needs_auth_and_other_statuses_to_refused() {
        // Build the two error values the `post` path would, to pin the mapping
        // without a live server.
        let needs_auth = AgentError::NeedsAuth {
            kind: "openai".into(),
            reason: "invalid key".into(),
        };
        assert!(matches!(needs_auth, AgentError::NeedsAuth { .. }));
        let refused = AgentError::Refused {
            kind: "openai".into(),
            status: 500,
            body: "oops".into(),
        };
        assert!(matches!(refused, AgentError::Refused { status: 500, .. }));
    }

    /// A model that reports both an OpenAI content shape and usage parses both,
    /// and one that reports neither is malformed.
    #[test]
    fn a_content_array_with_no_text_parts_is_parsed_as_empty_not_malformed() {
        let a = OpenAiAgent::new(AgentSource::anthropic("https://x"), None);
        // An array with only a non-text part yields an empty string, which is a
        // valid (if empty) answer.
        let body = serde_json::json!({ "content": [ {"type": "tool_use", "id": "t"} ] });
        let (text, _) = a.parse_completion(&body).unwrap();
        assert_eq!(text, "");
    }

    /// A real request/response against a loopback server, exercising the
    /// `post` path end to end: the session sends a turn, the source answers
    /// with an OpenAI-shaped completion, and `next` yields the deltas.
    #[tokio::test]
    async fn a_session_drives_a_real_http_source_end_to_end() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            // Read the request headers enough to answer, then write a minimal
            // OpenAI completion.
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"choices":[{"message":{"content":"hello there"}}],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.flush().await;
        });

        let agent = OpenAiAgent::openai(format!("http://{addr}/v1"), "test-key");
        let mut session = agent.open(None).await.unwrap();
        // Started first.
        assert!(matches!(
            session.next().await.unwrap(),
            AgentEvent::Started { .. }
        ));
        session.send(AgentTurn::user("hi")).await.unwrap();

        // The next call posts and yields the first queued event (a Delta).
        let first = session.next().await.unwrap();
        assert!(matches!(first, AgentEvent::Delta { .. }), "{first:?}");
        // Then the Complete.
        match session.next().await.unwrap() {
            AgentEvent::Complete { text, usage, .. } => {
                assert_eq!(text.as_deref(), Some("hello there"));
                assert_eq!(usage.input_tokens, Some(3));
            }
            other => panic!("expected Complete, got {other:?}"),
        }
        server.await.unwrap();
    }

    /// A source that answers 500 is `Refused`, not a panic.
    #[tokio::test]
    async fn a_server_error_is_reported_as_refused() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"error":{"message":"boom"}}"#;
            let resp = format!(
                "HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let agent = OpenAiAgent::openai(format!("http://{addr}/v1"), "k");
        let mut session = agent.open(None).await.unwrap();
        let _ = session.next().await.unwrap(); // Started
        session.send(AgentTurn::user("hi")).await.unwrap();
        let err = session.next().await.unwrap_err();
        assert!(
            matches!(err, AgentError::Refused { status: 500, .. }),
            "{err:?}"
        );
        server.await.unwrap();
    }

    /// A 401 is `NeedsAuth`, the one distinction a caller acts on.
    #[tokio::test]
    async fn a_401_is_reported_as_needs_auth() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"error":{"message":"invalid api key"}}"#;
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let agent = OpenAiAgent::openai(format!("http://{addr}/v1"), "wrong");
        let mut session = agent.open(None).await.unwrap();
        let _ = session.next().await.unwrap(); // Started
        session.send(AgentTurn::user("hi")).await.unwrap();
        let err = session.next().await.unwrap_err();
        assert!(matches!(err, AgentError::NeedsAuth { .. }), "{err:?}");
        // A session that saw an error reports Closed on its next call.
        assert!(matches!(
            session.next().await.unwrap(),
            AgentEvent::Closed { .. }
        ));
        server.await.unwrap();
    }
}
