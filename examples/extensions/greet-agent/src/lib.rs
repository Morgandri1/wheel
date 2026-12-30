// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! An agent that answers in-process: every turn is greeted back. It calls no
//! model, so it shows the shape of the two traits and nothing else.

use std::collections::VecDeque;
use std::sync::Arc;

use wheel_core::agent::{
    Agent, AgentError, AgentEvent, AgentSession, AgentSource, AgentTurn, Usage,
};
use wheel_core::{BoxFuture, Extensions, RegistryError};

const SESSION_ID: &str = "greet";

/// The extension's one entry point.
pub fn register(ext: &mut Extensions) -> Result<(), RegistryError> {
    ext.register_agent("greet", Arc::new(GreetAgent::new()))?;
    Ok(())
}

struct GreetAgent {
    source: AgentSource,
}

impl GreetAgent {
    fn new() -> Self {
        Self {
            source: AgentSource {
                kind: "greet".into(),
                endpoint: String::new(),
                model: None,
                options: Default::default(),
            },
        }
    }
}

impl Agent for GreetAgent {
    fn source(&self) -> &AgentSource {
        &self.source
    }

    fn open<'a>(
        &'a self,
        _resume: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Box<dyn AgentSession>, AgentError>> {
        Box::pin(async {
            let started = AgentEvent::Started {
                session_id: SESSION_ID.into(),
            };
            Ok(Box::new(GreetSession {
                events: VecDeque::from([started]),
            }) as Box<dyn AgentSession>)
        })
    }
}

struct GreetSession {
    events: VecDeque<AgentEvent>,
}

impl AgentSession for GreetSession {
    fn session_id(&self) -> Option<&str> {
        Some(SESSION_ID)
    }

    fn send<'a>(&'a mut self, turn: AgentTurn) -> BoxFuture<'a, Result<(), AgentError>> {
        self.events.push_back(AgentEvent::Complete {
            text: Some(format!("hello, {}", turn.content)),
            is_error: false,
            usage: Usage::default(),
        });
        Box::pin(async { Ok(()) })
    }

    fn next(&mut self) -> BoxFuture<'_, Result<AgentEvent, AgentError>> {
        // A real agent waits here for its source. This one has every answer as
        // soon as the turn is sent, so an empty queue means the session is over.
        let event = self
            .events
            .pop_front()
            .unwrap_or(AgentEvent::Closed { reason: None });
        Box::pin(async { Ok(event) })
    }

    fn interrupt(&mut self) -> BoxFuture<'_, Result<(), AgentError>> {
        self.events.clear();
        Box::pin(async { Ok(()) })
    }

    fn close(&mut self) -> BoxFuture<'_, Result<(), AgentError>> {
        self.events.clear();
        Box::pin(async { Ok(()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn answers_the_turn() {
        let reply = GreetAgent::new().ask(AgentTurn::user("ada")).await.unwrap();
        assert_eq!(reply.text, "hello, ada");
    }

    #[test]
    fn registers_once() {
        let mut ext = Extensions::new();
        ext.install("greet-agent", register).unwrap();
        assert!(ext.agent("greet").is_some());
        assert!(ext.install("again", register).is_err());
    }
}
