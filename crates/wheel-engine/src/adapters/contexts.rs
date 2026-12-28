// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or project root for terms.

//! `ctx` nodes as [`Context`]s.
//!
//! A `ctx` node is static markdown injected into an agent's prompt
//! (`wheel_board::preamble`). Under the redesign it is a [`Context`]: a packet
//! whose destination is a model's prompt, which is why [`Context::packet`]
//! exists — it makes the derivation literal, and it is what lets a `ctx` be
//! carried over a [`Socket`](wheel_core::Socket) like any other packet.
//!
//! The injection itself is unchanged: this adapter produces the block, and
//! `preamble::compose_system_prompt` still assembles the whole thing. Nothing
//! here decides ordering or framing — that is the preamble's job and it stays
//! there.

use std::sync::Arc;

use wheel_board::CtxConfig;
use wheel_core::derived::Context;
use wheel_core::Address;

/// One `ctx` node, as a [`Context`].
pub struct ContextDoc {
    name: String,
    markdown: String,
}

impl ContextDoc {
    pub fn new(name: impl Into<String>, config: &CtxConfig) -> Self {
        Self {
            name: name.into(),
            markdown: config.markdown.clone(),
        }
    }

    /// The context as a packet bound for an agent node — the derivation made
    /// literal.
    pub fn packet_for(&self, agent: uuid::Uuid) -> wheel_core::EncodedPacket {
        self.packet(Address::node(agent))
    }
}

impl Context for ContextDoc {
    fn name(&self) -> &str {
        &self.name
    }

    fn markdown(&self) -> &str {
        &self.markdown
    }
}

/// Every `ctx` node on a board, as [`Context`]s. The collection the preamble
/// composer draws from.
pub struct ContextDocs {
    conn: Arc<std::sync::Mutex<rusqlite::Connection>>,
}

impl ContextDocs {
    pub fn new(conn: Arc<std::sync::Mutex<rusqlite::Connection>>) -> Self {
        Self { conn }
    }

    /// The context for one `ctx` node, if `id` names one.
    pub fn get(&self, id: uuid::Uuid) -> Option<Arc<dyn Context>> {
        let conn = self.conn.lock().ok()?;
        let node = crate::db::board::get(&conn, id).ok()??;
        let wheel_board::NodeConfig::Ctx(config) = &node.config else {
            return None;
        };
        Some(Arc::new(ContextDoc::new(node.name.to_string(), config)) as Arc<dyn Context>)
    }

    /// Every context on the board, by name.
    pub fn all(&self) -> Vec<Arc<dyn Context>> {
        let Ok(conn) = self.conn.lock() else {
            return Vec::new();
        };
        let Ok(nodes) = crate::db::board::list(&conn) else {
            return Vec::new();
        };
        nodes
            .iter()
            .filter(|n| n.node_type() == wheel_board::NodeType::Ctx)
            .map(|n| {
                let config = match &n.config {
                    wheel_board::NodeConfig::Ctx(c) => c.clone(),
                    _ => return None,
                };
                Some(Arc::new(ContextDoc::new(n.name.to_string(), &config)) as Arc<dyn Context>)
            })
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default()
    }

    /// The markdown of every `ctx` wired `send` into `agent`, in wire order —
    /// the same set the preamble injects today, offered here so a caller can
    /// reach it without a node type.
    pub fn wired_into(&self, agent: uuid::Uuid) -> Vec<Arc<dyn Context>> {
        let Ok(conn) = self.conn.lock() else {
            return Vec::new();
        };
        let Ok(nodes) = crate::db::board::list(&conn) else {
            return Vec::new();
        };
        nodes
            .iter()
            .filter(|n| n.node_type() == wheel_board::NodeType::Ctx)
            .filter(|ctx| {
                ctx.wires
                    .iter()
                    .any(|w| w.to == agent && w.wire_type == wheel_board::WireType::Send)
            })
            .map(|n| {
                let config = match &n.config {
                    wheel_board::NodeConfig::Ctx(c) => c.clone(),
                    _ => return None,
                };
                Some(Arc::new(ContextDoc::new(n.name.to_string(), &config)) as Arc<dyn Context>)
            })
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wheel_board::{AgentConfig, Node, NodeConfig, Position};

    fn ctx_node(conn: &rusqlite::Connection, name: &str, md: &str) -> Node {
        let node = Node::new(
            uuid::Uuid::new_v4(),
            name.parse().unwrap(),
            Position::default(),
            NodeConfig::Ctx(CtxConfig {
                markdown: md.into(),
            }),
        );
        crate::db::board::create(conn, &node).unwrap();
        node
    }

    #[test]
    fn a_ctx_node_is_a_context_whose_packet_carries_its_markdown() {
        let s = crate::api::test_state();
        let node = {
            let conn = s.db.lock().unwrap();
            ctx_node(&conn, "notes", "# hello")
        };
        let docs = ContextDocs::new(s.db.clone());
        let ctx = docs.get(node.id).unwrap();
        assert_eq!(ctx.name(), "notes");
        assert_eq!(ctx.markdown(), "# hello");

        let agent = uuid::Uuid::new_v4();
        let packet = ContextDoc::new(
            "notes",
            &CtxConfig {
                markdown: "# hello".into(),
            },
        )
        .packet_for(agent);
        assert_eq!(packet.to, Address::node(agent));
        assert_eq!(packet.bytes, b"# hello");
    }

    #[test]
    fn only_ctx_nodes_are_contexts_and_wired_into_selects_by_wire() {
        let s = crate::api::test_state();
        let agent = Node::new(
            uuid::Uuid::new_v4(),
            "worker".parse().unwrap(),
            Position::default(),
            NodeConfig::Agent(AgentConfig::default()),
        );
        let (ctx, other) = {
            let conn = s.db.lock().unwrap();
            crate::db::board::create(&conn, &agent).unwrap();
            let ctx = ctx_node(&conn, "notes", "injected");
            let other = ctx_node(&conn, "aside", "not injected");
            // Wire only `notes` into the agent.
            crate::db::board::add_wire(&conn, ctx.id, agent.id, wheel_board::WireType::Send, None)
                .unwrap();
            (ctx, other)
        };
        let docs = ContextDocs::new(s.db.clone());
        assert_eq!(docs.all().len(), 2);
        let wired = docs.wired_into(agent.id);
        assert_eq!(wired.len(), 1);
        assert_eq!(wired[0].name(), "notes");
        assert_eq!(wired[0].markdown(), "injected");
        // The unrelated ctx is not selected.
        assert!(wired.iter().all(|c| c.name() != other.name.to_string()));
        let _ = ctx;
    }
}
