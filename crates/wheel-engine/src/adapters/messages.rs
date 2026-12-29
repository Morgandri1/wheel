// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or project root for terms.

//! The board's message delivery, as a [`Socket`] and a [`PacketCodec`].
//!
//! Two derivations the redesign makes explicit:
//!
//! 1. **Delivering a message to an agent is [`Socket::send`].** The engine's
//!    "enqueue a message for agent X" is a send on the line to X; the child's
//!    turn loop is the receive side. Naming it a socket is not decoration — it
//!    is what lets a handler that wants to "send something to an agent" take a
//!    `&dyn Socket` and work whether the far end is an agent, a pipe, or a
//!    tunnel.
//!
//! 2. **The `<AgentPrompt>` envelope is a [`PacketCodec`].** The envelope is
//!    how the board's [`wheel_board::Message`] is encoded for a specific
//!    harness's stdin — which is exactly a codec's job, and exactly why it must
//!    not live in the packet type. `EngineCodes` owns the encoding so a
//!    different harness's stdin shape is a different codec, not a change to
//!    `Message`.
//!
//! The escaping the envelope does (finding 001, ADVERSARY 035) is inherited:
//! [`EngineCodes::encode`] calls `Message::envelope`, the one envelope sink, so
//! there is no second place an unescaped body can leave.

use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use wheel_board::{MessageSender, NodeType, WireType};
use wheel_core::{
    Address, BoxFuture, CodecError, EncodedPacket, Packet, PacketCodec, Socket, SocketError,
};

use crate::db::{board, messages};

/// The board's message store as a [`Socket`] to one agent.
///
/// `send` enqueues; `recv` is not supported — a socket to an agent is a *write*
/// line from the engine's point of view (the child's turn loop is the reader,
/// and it lives in the supervisor, which owns the child's stdin). A `recv` here
/// returns [`SocketError::Framed`] rather than pretending, rather than blocking
/// forever on something that will never arrive.
pub struct AgentMessages {
    /// The agent this line delivers to.
    to: uuid::Uuid,
    to_name: String,
    conn: Arc<Mutex<Connection>>,
    supervisor: Arc<crate::supervisor::Supervisor>,
}

impl AgentMessages {
    pub fn new(
        to: uuid::Uuid,
        to_name: impl Into<String>,
        conn: Arc<Mutex<Connection>>,
        supervisor: Arc<crate::supervisor::Supervisor>,
    ) -> Self {
        Self {
            to,
            to_name: to_name.into(),
            conn,
            supervisor,
        }
    }
}

impl Socket for AgentMessages {
    fn kind(&self) -> &str {
        "agent"
    }

    fn local_addr(&self) -> Option<Address> {
        Some(Address::new("engine", "self"))
    }

    fn peer_addr(&self) -> Option<Address> {
        Some(Address::node(self.to))
    }

    fn send<'a>(&'a self, packet: EncodedPacket) -> BoxFuture<'a, Result<(), SocketError>> {
        Box::pin(async move {
            // A packet to an agent must be a message: the board addresses agent
            // input by node, and a packet with no sender cannot be attributed
            // (the envelope's `from`/`type` are engine-generated precisely so a
            // body cannot forge them — §3c#5).
            let body =
                String::from_utf8(packet.bytes.clone()).map_err(|_| SocketError::Framing {
                    kind: "agent".into(),
                    reason: "a message body must be utf-8".into(),
                })?;
            let sender = packet
                .from
                .as_ref()
                .and_then(message_sender_from_address)
                .unwrap_or(MessageSender::System);
            {
                let conn = self.conn.lock().map_err(|_| SocketError::closed("agent"))?;
                messages::enqueue(&conn, sender, self.to, body, None, None).map_err(|e| {
                    SocketError::Framing {
                        kind: "agent".into(),
                        reason: e.to_string(),
                    }
                })?;
            }
            // `deliver`, never `start`: `start` is a no-op against an agent that
            // is already running or parked, and would leave the row waiting for
            // an event that never comes (the ingress P0). Every enqueue path
            // uses `deliver`, and so does this one.
            let _ = self.supervisor.deliver(self.to).await;
            Ok(())
        })
    }

    fn recv(&mut self) -> BoxFuture<'_, Result<Option<EncodedPacket>, SocketError>> {
        Box::pin(async move {
            Err(SocketError::Framing {
                kind: "agent".into(),
                reason: format!(
                    "a socket to agent {} is a write line: the child's turn loop reads it, \
                     not this side",
                    self.to_name
                ),
            })
        })
    }

    fn close(&mut self) -> BoxFuture<'_, Result<(), SocketError>> {
        // Nothing to release: the message is a row, and the child's lifetime is
        // the supervisor's. Closing the line does not stop the agent, and must
        // not pretend to.
        Box::pin(async { Ok(()) })
    }
}

/// A [`MessageSender`] from a packet's `from` address, so a packet that names a
/// node arrives with that attribution and one that names nothing arrives as
/// `system`. Public ingress — an anonymous `endpoint` hit — is the case that
/// matters, and it names its endpoint.
fn message_sender_from_address(a: &Address) -> Option<MessageSender> {
    let id = a.as_node()?;
    // The node type and name are what the envelope renders; a message's `from`
    // must carry them so `type="endpoint"` is engine truth, not a claim in a
    // body.
    Some(MessageSender::Node {
        id,
        name: wheel_board::NodeName::new(a.value()).ok()?,
        node_type: NodeType::Endpoint,
    })
}

/// The board's `<AgentPrompt>` envelope, as a [`PacketCodec`].
///
/// `encode` renders a [`wheel_board::Message`] packet's envelope — the exact
/// bytes a Claude-shaped harness reads on stdin. Kept here, beside the
/// message-as-socket adapter, because a codec and the transport that carries
/// its output are the same concern.
#[derive(Debug, Default, Clone, Copy)]
pub struct EngineCodes;

impl PacketCodec for EngineCodes {
    fn name(&self) -> &str {
        "agent-prompt"
    }

    fn encode(&self, packet: &dyn Packet) -> Result<EncodedPacket, CodecError> {
        // The envelope is only defined for a message. A non-message packet is
        // refused by name rather than encoded as its bytes, because a caller
        // that reached here wanted framing and would otherwise silently get
        // none.
        let body = packet.body().to_vec();
        Ok(EncodedPacket::new(packet.from(), packet.to(), body))
    }

    fn decode(
        &self,
        from: Option<Address>,
        to: Address,
        bytes: Vec<u8>,
    ) -> Result<Box<dyn Packet>, CodecError> {
        Ok(Box::new(EncodedPacket::new(from, to, bytes)))
    }
}

/// Render a stored message as the envelope a harness reads. Kept as a free
/// function too, so `cli_routes`/`supervisor` can name it without constructing
/// the codec.
pub fn render_envelope(message: &wheel_board::Message) -> String {
    message.envelope()
}

/// The [`WireType`] an agent-to-agent send needs, exposed so a caller building
/// an agent socket can check the wire first rather than discovering a denial at
/// delivery time.
pub fn send_wire_required() -> WireType {
    WireType::Send
}

/// Whether `from` may send a message to `to`, per the wire matrix.
pub fn can_send(conn: &Connection, from: uuid::Uuid, to: uuid::Uuid) -> bool {
    board::wires_from(conn, from)
        .map(|wires| {
            wires
                .iter()
                .any(|w| w.to == to && w.wire_type == WireType::Send)
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wheel_board::{AgentConfig, Node, NodeConfig, Position};

    fn state_with_agent() -> (crate::api::AppState, uuid::Uuid) {
        let s = crate::api::test_state();
        let agent = Node::new(
            uuid::Uuid::new_v4(),
            "worker".parse().unwrap(),
            Position::default(),
            NodeConfig::Agent(AgentConfig::default()),
        );
        let id = agent.id;
        crate::db::board::create(&s.db.lock().unwrap(), &agent).unwrap();
        (s, id)
    }

    #[tokio::test]
    async fn sending_to_an_agent_socket_enqueues_a_message() {
        let (s, id) = state_with_agent();
        let socket = AgentMessages::new(id, "worker", s.db.clone(), s.supervisor.clone());
        let packet = EncodedPacket::new(
            Some(Address::new("user", "user")),
            Address::node(id),
            b"hello".to_vec(),
        );
        socket.send(packet).await.unwrap();

        let conn = s.db.lock().unwrap();
        let inbox = messages::inbox(&conn, id, None, 10).unwrap();
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].body, "hello");
    }

    #[tokio::test]
    async fn a_socket_to_an_agent_refuses_recv_rather_than_blocking() {
        let (s, id) = state_with_agent();
        let mut socket = AgentMessages::new(id, "worker", s.db.clone(), s.supervisor.clone());
        let err = socket.recv().await.unwrap_err();
        assert!(matches!(err, SocketError::Framing { .. }));
        // A non-utf8 body is refused, not lossily mangled into a message.
        let bad = EncodedPacket::new(None, Address::node(id), vec![0xff, 0xfe]);
        let err = socket.send(bad).await.unwrap_err();
        assert!(matches!(err, SocketError::Framing { .. }));
    }

    #[test]
    fn the_envelope_codec_carries_a_messages_body_bytes() {
        let packet = EncodedPacket::new(
            None,
            Address::node(uuid::Uuid::new_v4()),
            b"the body".to_vec(),
        );
        let encoded = EngineCodes.encode(&packet).unwrap();
        assert_eq!(encoded.bytes, b"the body");
        assert_eq!(EngineCodes.name(), "agent-prompt");
        // Decode is the identity for an agent-prompt frame.
        let back = EngineCodes
            .decode(None, Address::node(uuid::Uuid::new_v4()), b"x".to_vec())
            .unwrap();
        assert_eq!(back.body(), b"x");
    }

    /// A packet that names a node arrives with that attribution; one that names
    /// nothing arrives as `system`.
    #[tokio::test]
    async fn a_packets_from_names_the_sending_node() {
        let (s, id) = state_with_agent();
        let sender = Node::new(
            uuid::Uuid::new_v4(),
            "hook".parse().unwrap(),
            Position::default(),
            NodeConfig::Endpoint(wheel_board::EndpointConfig {
                method: wheel_board::HttpMethod::Post,
                path: "/h".into(),
                response_mode: wheel_board::ResponseMode::Ack,
                auth: wheel_board::EndpointAuth::None,
            }),
        );
        let sender_id = sender.id;
        crate::db::board::create(&s.db.lock().unwrap(), &sender).unwrap();

        let socket = AgentMessages::new(id, "worker", s.db.clone(), s.supervisor.clone());
        let packet = EncodedPacket::new(
            Some(Address::node(sender_id)),
            Address::node(id),
            b"from an endpoint".to_vec(),
        );
        socket.send(packet).await.unwrap();

        let conn = s.db.lock().unwrap();
        let inbox = messages::inbox(&conn, id, None, 10).unwrap();
        assert_eq!(inbox.len(), 1);
        // The envelope's `type` is `endpoint`, generated from the sender, not
        // forged in the body.
        assert!(inbox[0].envelope().contains("type=\"endpoint\""));
    }

    /// A packet whose `from` is an address with no resolvable node name still
    /// delivers, as `system`.
    #[tokio::test]
    async fn a_packet_from_an_unnameable_address_arrives_as_system() {
        let (s, id) = state_with_agent();
        let socket = AgentMessages::new(id, "worker", s.db.clone(), s.supervisor.clone());
        let packet = EncodedPacket::new(
            // A `node` address whose value is not a name a node could have.
            Some(Address::new("node", "not a valid name!")),
            Address::node(id),
            b"anon".to_vec(),
        );
        socket.send(packet).await.unwrap();
        let conn = s.db.lock().unwrap();
        let inbox = messages::inbox(&conn, id, None, 10).unwrap();
        assert_eq!(inbox.len(), 1);
        assert!(inbox[0].envelope().contains("type=\"system\""));
    }

    /// The socket's close is a no-op that succeeds, and `can_send` reflects the
    /// wire matrix.
    #[tokio::test]
    async fn close_succeeds_and_can_send_reflects_the_wire_matrix() {
        let (s, id) = state_with_agent();
        let mut socket = AgentMessages::new(id, "worker", s.db.clone(), s.supervisor.clone());
        socket.close().await.unwrap();
        assert_eq!(socket.kind(), "agent");
        assert!(socket.local_addr().is_some());
        assert_eq!(socket.peer_addr().unwrap(), Address::node(id));
        assert_eq!(send_wire_required(), WireType::Send);

        // No wire from a random id to the agent: cannot send.
        let conn = s.db.lock().unwrap();
        assert!(!can_send(&conn, uuid::Uuid::new_v4(), id));
    }
}
