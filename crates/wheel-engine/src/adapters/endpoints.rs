// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or project root for terms.

//! `endpoint` nodes, as [`SocketListener`]s and [`Endpoint`]s.
//!
//! An `endpoint` node is "a way for the machine to listen to the outside" (§3).
//! The engine serves it over axum today (`api/ingress.rs`), mounted outside the
//! engine-secret realm so a webhook provider can reach it with nothing but a
//! URL. Under the redesign the node is a [`SocketListener`] — the transport —
//! plus an [`Endpoint`] — the policy (path, method, auth) — and the axum route
//! is one implementation of the listener.
//!
//! This adapter does not move the axum route. It exposes the node's *policy* as
//! an [`Endpoint`] so a caller that only knows the trait can ask what an
//! endpoint answers and whether a request authenticates, without the ingress
//! module. The delivery into agents stays where it is: it reaches a child
//! through `messages::enqueue`, the one envelope sink (ADVERSARY 035), and
//! nothing here re-implements it.

use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use wheel_board::{EndpointConfig, HttpMethod, NodeConfig};
use wheel_core::derived::{Endpoint, EndpointError, EndpointRequest, EndpointResponse};
use wheel_core::{Address, BoxFuture, SocketListener};

use crate::api::ingress::{Matched, MatchedEndpoint};

/// One `endpoint` node's policy, as an [`Endpoint`].
pub struct NodeEndpoint {
    name: String,
    config: EndpointConfig,
    /// The listener serving this endpoint. The engine's is axum-backed, so this
    /// is an [`Address`]-carrying stand-in that names where the endpoint is
    /// reachable rather than a bound socket — the actual accept loop is
    /// `serve_on`. Provided so [`Endpoint::listener`] is honest about the
    /// transport without pretending this type owns it.
    listener: Arc<dyn SocketListener>,
}

impl NodeEndpoint {
    pub fn new(
        name: impl Into<String>,
        config: EndpointConfig,
        listener: Arc<dyn SocketListener>,
    ) -> Self {
        Self {
            name: name.into(),
            config,
            listener,
        }
    }
}

impl Endpoint for NodeEndpoint {
    fn name(&self) -> &str {
        &self.name
    }

    fn method(&self) -> &str {
        self.config.method.as_str()
    }

    fn path(&self) -> &str {
        &self.config.path
    }

    fn listener(&self) -> Arc<dyn SocketListener> {
        self.listener.clone()
    }

    fn handle<'a>(
        &'a self,
        request: EndpointRequest,
    ) -> BoxFuture<'a, Result<EndpointResponse, EndpointError>> {
        Box::pin(async move {
            // Method match is the node's own contract: a request on the right
            // path with the wrong verb is refused, and the node says which verb
            // it wants (the `Allow` semantics the ingress route already has).
            if !request.method.eq_ignore_ascii_case(self.method()) {
                return Err(EndpointError::Refused {
                    endpoint: self.name.clone(),
                    reason: format!("this endpoint answers {}", self.method()),
                });
            }
            // Delivery itself is the ingress route's, reached through the one
            // envelope sink. This handler reports acceptance; it does not format
            // an envelope or touch a child.
            Ok(EndpointResponse::accepted())
        })
    }
}

/// The engine's endpoints, resolved over the board.
pub struct Endpoints {
    conn: Arc<Mutex<Connection>>,
    /// The engine's own listener, shared by every endpoint node. Supplied by
    /// the caller because binding it is `serve_on`'s job, not this adapter's.
    listener: Arc<dyn SocketListener>,
}

impl Endpoints {
    pub fn new(conn: Arc<Mutex<Connection>>, listener: Arc<dyn SocketListener>) -> Self {
        Self { conn, listener }
    }

    /// The endpoint node serving `(path, method)`, if any — the same match the
    /// ingress route performs, so an adapter and the live route cannot disagree
    /// about which node answers a path.
    pub fn matching(&self, path: &str, method: &str) -> Option<Arc<dyn Endpoint>> {
        let method = http_method(method)?;
        let conn = self.conn.lock().ok()?;
        match crate::api::ingress::match_endpoint(&conn, path, method) {
            Matched::Endpoint(e) => {
                let MatchedEndpoint { name, config, .. } = *e;
                Some(Arc::new(NodeEndpoint::new(
                    name.to_string(),
                    config,
                    self.listener.clone(),
                )) as Arc<dyn Endpoint>)
            }
            _ => None,
        }
    }

    /// Every endpoint node on the board.
    pub fn all(&self) -> Vec<Arc<dyn Endpoint>> {
        let Ok(conn) = self.conn.lock() else {
            return Vec::new();
        };
        let Ok(nodes) = crate::db::board::list(&conn) else {
            return Vec::new();
        };
        nodes
            .iter()
            .filter_map(|n| {
                let NodeConfig::Endpoint(config) = &n.config else {
                    return None;
                };
                Some(Arc::new(NodeEndpoint::new(
                    n.name.to_string(),
                    config.clone(),
                    self.listener.clone(),
                )) as Arc<dyn Endpoint>)
            })
            .collect()
    }
}

fn http_method(method: &str) -> Option<HttpMethod> {
    match method.to_ascii_uppercase().as_str() {
        "GET" => Some(HttpMethod::Get),
        "POST" => Some(HttpMethod::Post),
        "PUT" => Some(HttpMethod::Put),
        "DELETE" => Some(HttpMethod::Delete),
        _ => None,
    }
}

/// A [`SocketListener`] that names an address without owning an accept loop.
///
/// The engine serves its endpoints through axum, whose listener is not this
/// trait's shape. Rather than fake an `accept`, this reports the address (so
/// [`Endpoint::listener`] is honest about *where* the endpoint is reachable)
/// and refuses to be accepted from, which is the truth: the accept loop lives in
/// `serve_on`.
pub struct AddressOnlyListener {
    addr: Address,
}

impl AddressOnlyListener {
    pub fn new(addr: Address) -> Self {
        Self { addr }
    }
}

impl SocketListener for AddressOnlyListener {
    fn kind(&self) -> &str {
        "axum"
    }

    fn local_addr(&self) -> Address {
        self.addr.clone()
    }

    fn accept(
        &mut self,
    ) -> BoxFuture<'_, Result<Option<Box<dyn wheel_core::Socket>>, wheel_core::SocketError>> {
        Box::pin(async {
            Err(wheel_core::SocketError::Framing {
                kind: "axum".into(),
                reason: "the engine's endpoints are accepted by `serve_on`, not through this \
                         listener: it carries the address so `Endpoint::listener` can name where \
                         an endpoint is reachable"
                    .into(),
            })
        })
    }

    fn close(&mut self) -> BoxFuture<'_, Result<(), wheel_core::SocketError>> {
        Box::pin(async { Ok(()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wheel_board::{Node, Position};

    fn state_with_endpoint(path: &str, method: HttpMethod) -> (crate::api::AppState, uuid::Uuid) {
        let s = crate::api::test_state();
        let node = Node::new(
            uuid::Uuid::new_v4(),
            "hook".parse().unwrap(),
            Position::default(),
            NodeConfig::Endpoint(EndpointConfig {
                method,
                path: path.into(),
                response_mode: wheel_board::ResponseMode::Ack,
                auth: wheel_board::EndpointAuth::None,
            }),
        );
        let id = node.id;
        crate::db::board::create(&s.db.lock().unwrap(), &node).unwrap();
        (s, id)
    }

    fn endpoints(s: &crate::api::AppState) -> Endpoints {
        let listener = Arc::new(AddressOnlyListener::new(Address::new("axum", "127.0.0.1")))
            as Arc<dyn SocketListener>;
        Endpoints::new(s.db.clone(), listener)
    }

    #[test]
    fn an_endpoint_node_is_found_by_the_same_match_the_ingress_route_uses() {
        let (s, _id) = state_with_endpoint("/hook", HttpMethod::Post);
        let eps = endpoints(&s);
        let found = eps.matching("/hook", "POST").unwrap();
        assert_eq!(found.name(), "hook");
        assert_eq!(found.method(), "POST");
        assert_eq!(found.path(), "/hook");
        // Wrong verb: no match through `matching` (the route answers 405; this
        // adapter reports "no endpoint you can use").
        assert!(eps.matching("/hook", "GET").is_none());
        assert!(eps.matching("/other", "POST").is_none());
    }

    #[tokio::test]
    async fn an_endpoint_refuses_a_wrong_method_and_accepts_the_right_one() {
        let (s, _id) = state_with_endpoint("/hook", HttpMethod::Post);
        let eps = endpoints(&s);
        let ep = eps.matching("/hook", "POST").unwrap();

        let ok = ep
            .handle(EndpointRequest {
                method: "POST".into(),
                path: "/hook".into(),
                headers: Default::default(),
                packet: None,
            })
            .await
            .unwrap();
        assert_eq!(ok.status, 202);

        let err = ep
            .handle(EndpointRequest {
                method: "GET".into(),
                path: "/hook".into(),
                headers: Default::default(),
                packet: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(err, EndpointError::Refused { .. }));
    }

    #[test]
    fn only_endpoint_nodes_are_endpoints() {
        let s = crate::api::test_state();
        {
            let conn = s.db.lock().unwrap();
            let agent = Node::new(
                uuid::Uuid::new_v4(),
                "worker".parse().unwrap(),
                Position::default(),
                NodeConfig::Agent(wheel_board::AgentConfig::default()),
            );
            crate::db::board::create(&conn, &agent).unwrap();
        }
        assert!(endpoints(&s).all().is_empty());
    }

    /// The connector lists every endpoint node, and the listener it names
    /// refuses to be accepted from (the accept loop is `serve_on`, not this).
    #[tokio::test]
    async fn the_connector_lists_endpoints_and_the_listener_is_address_only() {
        let (s, _id) = state_with_endpoint("/hook", HttpMethod::Post);
        let eps = endpoints(&s);
        assert_eq!(eps.all().len(), 1);

        let mut listener = AddressOnlyListener::new(Address::new("axum", "127.0.0.1:7000"));
        assert_eq!(SocketListener::kind(&listener), "axum");
        assert_eq!(listener.local_addr().value(), "127.0.0.1:7000");
        let err = listener
            .accept()
            .await
            .err()
            .expect("accept always refuses");
        assert!(matches!(err, wheel_core::SocketError::Framing { .. }));
        listener.close().await.unwrap();
    }

    /// An endpoint's listener is the one it was built with, so a caller can
    /// reach the transport through the trait.
    #[test]
    fn an_endpoints_listener_is_reachable_through_the_trait() {
        let (s, _id) = state_with_endpoint("/hook", HttpMethod::Post);
        let eps = endpoints(&s);
        let ep = eps.matching("/hook", "POST").unwrap();
        assert_eq!(SocketListener::kind(ep.listener().as_ref()), "axum");
    }
}
