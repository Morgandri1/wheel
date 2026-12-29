// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Sockets: any line of communication.
//!
//! A shell pipe, a TCP tunnel, a UDP datagram, a unix socket, an in-process
//! channel — all of them are a [`Socket`], and every function that needs one
//! takes `&mut dyn Socket` (or `&dyn SocketListener` to accept one). The engine
//! today has three separate transports (agent stdio, the control plane, the
//! ingress proxy) that do not share a trait; this is that trait.
//!
//! ## `send`/`recv` are [`EncodedPacket`]s, never `String`s
//!
//! The reason a socket takes an [`EncodedPacket`] rather than a line of text is
//! the same reason [`crate::Packet`] exists: the socket's job is to move finite
//! addressed data, and a `String` would force every socket to agree on an
//! encoding it has no business knowing. A stdio pipe that speaks newline-JSON
//! is a socket *plus* a codec, not a socket that knows JSON.
//!
//! ## Object safety
//!
//! `send`/`recv`/`close` return [`BoxFuture`]s rather than being `async fn`, so
//! `Arc<dyn Socket>` and `Box<dyn Socket>` are legal. The bundled adapters
//! follow the cancellation rule the harness driver already established
//! (`harness/driver.rs`'s `DriverSession`): a dropped `recv` future must not
//! lose bytes already read, so any buffering lives in the adapter's own struct,
//! not in the future's stack.

use crate::{Address, BoxFuture, EncodedPacket};

/// A live line of communication. Send a packet, receive one, close.
pub trait Socket: Send + Sync {
    /// A short name for this socket kind — `stdio`, `tcp`, `udp`, `unix`,
    /// `memory`. For logs and [`crate::Extensions`] lookup.
    fn kind(&self) -> &str;

    /// This socket's own address, if it has one.
    fn local_addr(&self) -> Option<Address>;

    /// The address on the far end, if it is known and stable. A socket whose
    /// peer is not yet known (a pipe whose child has not dialed) returns
    /// `None` rather than guessing.
    fn peer_addr(&self) -> Option<Address> {
        None
    }

    /// Write one packet and flush it. The bytes written are
    /// [`EncodedPacket::bytes`] verbatim; the address is carried by the socket
    /// according to its own framing, not by this call.
    fn send<'a>(&'a self, packet: EncodedPacket) -> BoxFuture<'a, Result<(), SocketError>>;

    /// The next packet. `None` once the far end has closed and every buffered
    /// packet has been returned.
    fn recv(&mut self) -> BoxFuture<'_, Result<Option<EncodedPacket>, SocketError>>;

    /// Close the line. Idempotent: a second call is a no-op, and every bundled
    /// adapter makes it so rather than leaving it to the caller to remember.
    fn close(&mut self) -> BoxFuture<'_, Result<(), SocketError>>;
}

/// A socket that listens: something the outside can dial.
///
/// Kept separate from [`Socket`] because listening and connecting are different
/// capabilities — an engine binds an ingress listener but a child dials out —
/// and a single trait that required both would force every outbound socket to
/// implement an `accept` it can never satisfy.
pub trait SocketListener: Send + Sync {
    fn kind(&self) -> &str;

    /// Where this listener is reachable.
    fn local_addr(&self) -> Address;

    /// The next inbound connection. `None` once the listener has been closed.
    fn accept(&mut self) -> BoxFuture<'_, Result<Option<Box<dyn Socket>>, SocketError>>;

    fn close(&mut self) -> BoxFuture<'_, Result<(), SocketError>>;
}

/// A socket that dials out: something that can open a connection to an address.
pub trait SocketDialer: Send + Sync {
    fn kind(&self) -> &str;

    fn dial<'a>(&'a self, to: &'a Address) -> BoxFuture<'a, Result<Box<dyn Socket>, SocketError>>;
}

/// The transport kinds the primitives know by name. A deployment may add
/// others; this exists so the bundled ones are spelled consistently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketKind {
    /// A child process's stdio: what an agent's stdin/stdout already is.
    Stdio,
    /// In-process: two halves of a channel, for tests and for wiring two
    /// primitives together without a real transport.
    Memory,
    /// An ordinary OS pipe.
    Pipe,
    Tcp,
    Udp,
    Unix,
}

impl SocketKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SocketKind::Stdio => "stdio",
            SocketKind::Memory => "memory",
            SocketKind::Pipe => "pipe",
            SocketKind::Tcp => "tcp",
            SocketKind::Udp => "udp",
            SocketKind::Unix => "unix",
        }
    }

    /// The [`Address`] kind a socket of this transport is addressed by.
    pub fn address_kind(self) -> &'static str {
        match self {
            SocketKind::Stdio => crate::packet::address_kind::STDIO,
            SocketKind::Memory => crate::packet::address_kind::MEMORY,
            SocketKind::Pipe => crate::packet::address_kind::SOCKET,
            SocketKind::Tcp => crate::packet::address_kind::TCP,
            SocketKind::Udp => crate::packet::address_kind::UDP,
            SocketKind::Unix => crate::packet::address_kind::UNIX,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SocketError {
    #[error("the {kind} socket was closed")]
    Closed { kind: String },
    #[error("the {kind} socket's peer went away: {source}")]
    Io {
        kind: String,
        #[source]
        source: std::io::Error,
    },
    #[error("the packet could not be framed for a {kind} socket: {reason}")]
    Framing { kind: String, reason: String },
    #[error("address {address} is not something a {kind} socket can reach: {reason}")]
    Unreachable {
        kind: String,
        address: Address,
        reason: String,
    },
}

impl SocketError {
    pub fn io(kind: impl Into<String>, source: std::io::Error) -> Self {
        SocketError::Io {
            kind: kind.into(),
            source,
        }
    }

    pub fn closed(kind: impl Into<String>) -> Self {
        SocketError::Closed { kind: kind.into() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_socket_kind_names_itself_and_an_address_kind() {
        for (kind, name, addr) in [
            (SocketKind::Stdio, "stdio", "stdio"),
            (SocketKind::Memory, "memory", "memory"),
            (SocketKind::Pipe, "pipe", "socket"),
            (SocketKind::Tcp, "tcp", "tcp"),
            (SocketKind::Udp, "udp", "udp"),
            (SocketKind::Unix, "unix", "unix"),
        ] {
            assert_eq!(kind.as_str(), name, "{kind:?}");
            assert_eq!(kind.address_kind(), addr, "{kind:?}");
        }
    }

    #[test]
    fn a_closed_error_names_the_kind() {
        let e = SocketError::closed("tcp");
        assert!(e.to_string().contains("tcp"), "{e}");
    }

    #[test]
    fn an_io_error_wraps_its_source() {
        let e = SocketError::io(
            "unix",
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "gone"),
        );
        let msg = e.to_string();
        assert!(msg.contains("unix") && msg.contains("gone"), "{msg}");
    }

    /// The dialer's error path is what a caller sees when the address cannot
    /// be reached, so the shape of that error is part of the contract.
    #[tokio::test]
    async fn a_dial_that_cannot_reach_its_target_says_which_address() {
        struct MockDialer;

        impl SocketDialer for MockDialer {
            fn kind(&self) -> &str {
                "tcp"
            }

            fn dial<'a>(
                &'a self,
                to: &'a crate::Address,
            ) -> crate::BoxFuture<'a, Result<Box<dyn Socket>, SocketError>> {
                Box::pin(async move {
                    Err(SocketError::Unreachable {
                        kind: "tcp".into(),
                        address: to.clone(),
                        reason: "nothing is listening".into(),
                    })
                })
            }
        }

        let target = crate::Address::new("tcp", "127.0.0.1:1");
        let Err(err) = MockDialer.dial(&target).await else {
            panic!("the mock dialer reaches nothing, so it must fail");
        };
        let msg = err.to_string();
        assert!(
            msg.contains("127.0.0.1:1"),
            "the address must be named: {msg}"
        );
        assert!(
            msg.contains("nothing is listening"),
            "the reason too: {msg}"
        );
    }
}
