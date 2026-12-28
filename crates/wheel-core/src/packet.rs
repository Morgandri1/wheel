// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Packets: any finite, addressable piece of data.
//!
//! A packet is the unit Wheel moves between everything else. It is deliberately
//! *not* a board message: a message is one packet shape the board speaks (a
//! body, a sender, a delivery state), whereas a packet is the shape the
//! primitives speak — finite (`len`), addressable (`from`/`to`) and provable
//! (`digest`). The board's own message adapts to this trait in `wheel-board`,
//! so this module never has to know what a "state machine" or an "envelope" is.
//!
//! ## Why `digest` is on the trait, not computed by callers
//!
//! The board proved out (§3c#3) that a sender must be able to prove what
//! arrived is what was sent. That guarantee is a property of *every* packet,
//! not of one message type, so it lives here: [`Packet::digest`] is lowercase
//! hex and every adapter agrees byte-for-byte because they all call
//! [`crate::digest::sha256_hex`].
//!
//! ## Encoding
//!
//! A [`Packet`] is the decoded form. A [`PacketCodec`] turns it into an
//! [`EncodedPacket`] — the bytes plus the [`Address`] they are bound for. This
//! is the seam a [`crate::Socket`] sends over: the socket never sees a
//! `Message`, only an `EncodedPacket`, which is what lets one socket carry any
//! packet shape.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::digest::sha256_hex;

/// Where a packet came from, and where it is going.
///
/// An address is opaque to the primitives: a socket that carries packets
/// compares two addresses only with [`Address::eq`], so a unix path, a node
/// uuid and a TCP `host:port` are all the same kind of thing here.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Address {
    /// The address family's own name for this kind — `node`, `socket`, `udp`,
    /// `unix`, `tcp`, `stdio`. Kept as a string rather than an enum so a
    /// deployment can invent an address kind without a change here.
    pub kind: String,
    /// The address within that kind. Opaque; only meaningful to the socket
    /// (or the caller) that produced it.
    pub value: String,
}

impl Address {
    pub fn new(kind: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            value: value.into(),
        }
    }

    /// The address of a board node, by id. The shape every agent-bound packet
    /// already uses.
    pub fn node(id: Uuid) -> Self {
        Self::new("node", id.to_string())
    }

    pub fn kind(&self) -> &str {
        &self.kind
    }

    pub fn value(&self) -> &str {
        &self.value
    }

    /// A board node id, if this address names one.
    pub fn as_node(&self) -> Option<Uuid> {
        (self.kind == "node")
            .then(|| Uuid::parse_str(&self.value).ok())
            .flatten()
    }
}

impl std::fmt::Display for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.kind, self.value)
    }
}

/// The address kinds the bundled adapters speak. Not an enum, because
/// [`Address`] is deliberately open — this is just the set Wheel itself uses,
/// named so call sites and tests agree.
pub mod address_kind {
    pub const NODE: &str = "node";
    pub const SOCKET: &str = "socket";
    pub const TCP: &str = "tcp";
    pub const UDP: &str = "udp";
    pub const UNIX: &str = "unix";
    pub const STDIO: &str = "stdio";
    pub const MEMORY: &str = "memory";
}

/// The kinds of address the primitives know by name. A new kind is legal (the
/// field is a `String`); this exists so the common ones are spelled the same
/// everywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressKind {
    Node,
    Socket,
    Tcp,
    Udp,
    Unix,
    Stdio,
    Memory,
}

impl AddressKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AddressKind::Node => address_kind::NODE,
            AddressKind::Socket => address_kind::SOCKET,
            AddressKind::Tcp => address_kind::TCP,
            AddressKind::Udp => address_kind::UDP,
            AddressKind::Unix => address_kind::UNIX,
            AddressKind::Stdio => address_kind::STDIO,
            AddressKind::Memory => address_kind::MEMORY,
        }
    }
}

/// Any finite, addressable piece of data.
///
/// Object-safe on purpose: a function that needs a packet takes `&dyn Packet`
/// and works over a `Message`, a raw blob, an HTTP request body, or anything a
/// deployment adds, without knowing which.
pub trait Packet: Send + Sync {
    /// Who sent it. `None` for an anonymous packet — public ingress is the
    /// case that matters: a webhook arrives with no Wheel principal.
    fn from(&self) -> Option<Address>;

    /// Where it is going.
    fn to(&self) -> Address;

    /// The packet's bytes, exactly as they would be transmitted. This is the
    /// canonical form: [`digest`](Packet::digest) and [`len`](Packet::len) are
    /// both defined over it.
    fn body(&self) -> &[u8];

    /// Byte length of [`body`](Packet::body).
    fn len(&self) -> usize {
        self.body().len()
    }

    fn is_empty(&self) -> bool {
        self.body().is_empty()
    }

    /// Lowercase-hex SHA-256 of [`body`](Packet::body), so a sender can prove
    /// what arrived is what was sent.
    fn digest(&self) -> String {
        sha256_hex(self.body())
    }
}

/// The bytes of a packet, bound for an address. What a [`crate::Socket`]
/// actually transmits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncodedPacket {
    pub from: Option<Address>,
    pub to: Address,
    pub bytes: Vec<u8>,
    /// Lowercase-hex SHA-256 of `bytes`. Carried rather than recomputed at the
    /// far end so a socket that only forwards can prove it forwarded intact.
    pub digest: String,
}

impl EncodedPacket {
    pub fn new(from: Option<Address>, to: Address, bytes: Vec<u8>) -> Self {
        let digest = sha256_hex(&bytes);
        Self {
            from,
            to,
            bytes,
            digest,
        }
    }

    /// Encode a packet with `codec`. The one-line bridge from the decoded
    /// world to the wire.
    pub fn encode(packet: &dyn Packet, codec: &dyn PacketCodec) -> Result<Self, CodecError> {
        codec.encode(packet)
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Does the carried digest match the carried bytes? A socket calls this
    /// before acting on what it received, so a corrupted packet is refused
    /// rather than delivered.
    pub fn is_intact(&self) -> bool {
        sha256_hex(&self.bytes) == self.digest
    }
}

impl Packet for EncodedPacket {
    fn from(&self) -> Option<Address> {
        self.from.clone()
    }
    fn to(&self) -> Address {
        self.to.clone()
    }
    fn body(&self) -> &[u8] {
        &self.bytes
    }
    fn digest(&self) -> String {
        self.digest.clone()
    }
}

/// What an encoded packet's bytes actually contain.
///
/// The codec is the packet's own business, not the socket's: a socket carries
/// bytes and an address, and the codec is what a caller reaches for when it
/// needs the packet back. Two codecs ship — [`JsonCodec`] and [`VecCodec`] —
/// and both are `dyn`, so a socket-taking function never names either.
pub trait PacketCodec: Send + Sync {
    /// A short name for this encoding, for logs and [`crate::Extensions`]
    /// lookup.
    fn name(&self) -> &str;

    fn encode(&self, packet: &dyn Packet) -> Result<EncodedPacket, CodecError>;

    /// Recover a packet from its bytes. The address is taken as given rather
    /// than parsed out of the body — an address is transport metadata, and a
    /// codec that inferred one from its own payload could be lied to by that
    /// payload.
    fn decode(
        &self,
        from: Option<Address>,
        to: Address,
        bytes: Vec<u8>,
    ) -> Result<Box<dyn Packet>, CodecError>;
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CodecError {
    #[error("this codec ({codec}) cannot encode a packet of kind {kind}")]
    Unsupported { codec: String, kind: String },
    #[error("could not decode a packet: {0}")]
    Malformed(String),
}

/// The bytes of a packet, verbatim. The neutral encoding: no framing, no
/// metadata — [`EncodedPacket::to`] carries the address and `bytes` is the
/// packet's body untouched. This is what carries any packet onto a socket
/// without the socket knowing what the packet is.
#[derive(Debug, Default, Clone, Copy)]
pub struct JsonCodec;

impl PacketCodec for JsonCodec {
    fn name(&self) -> &str {
        "json"
    }

    fn encode(&self, packet: &dyn Packet) -> Result<EncodedPacket, CodecError> {
        Ok(EncodedPacket::new(
            packet.from(),
            packet.to(),
            packet.body().to_vec(),
        ))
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

/// The identity codec, named separately so a call site that wants "just the
/// bytes" reads as such. Identical behaviour to [`JsonCodec`] — the two names
/// document intent, not two encodings.
#[derive(Debug, Default, Clone, Copy)]
pub struct VecCodec;

impl PacketCodec for VecCodec {
    fn name(&self) -> &str {
        "vec"
    }

    fn encode(&self, packet: &dyn Packet) -> Result<EncodedPacket, CodecError> {
        Ok(EncodedPacket::new(
            packet.from(),
            packet.to(),
            packet.body().to_vec(),
        ))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A trivial packet for exercising the trait's default methods.
    struct Blob {
        from: Option<Address>,
        to: Address,
        body: Vec<u8>,
    }

    impl Packet for Blob {
        fn from(&self) -> Option<Address> {
            self.from.clone()
        }
        fn to(&self) -> Address {
            self.to.clone()
        }
        fn body(&self) -> &[u8] {
            &self.body
        }
    }

    fn blob(body: &str) -> Blob {
        Blob {
            from: Some(Address::new("test", "a")),
            to: Address::new("test", "b"),
            body: body.as_bytes().to_vec(),
        }
    }

    #[test]
    fn a_packets_len_digest_and_intactness_all_agree_on_its_body() {
        let p = blob("hello");
        assert_eq!(p.len(), 5);
        assert!(!p.is_empty());
        // The known SHA-256 of "hello".
        assert_eq!(
            p.digest(),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );

        let e = JsonCodec.encode(&p).unwrap();
        assert_eq!(e.len(), 5);
        assert!(e.is_intact());
        assert_eq!(e.digest, p.digest());
    }

    /// A corrupted packet must fail `is_intact` rather than be delivered — this
    /// is the check a socket runs before acting on what it received.
    #[test]
    fn a_tampered_packet_is_not_intact() {
        let mut e = EncodedPacket::new(None, Address::new("test", "b"), b"hello".to_vec());
        assert!(e.is_intact());
        e.bytes[0] = b'j';
        assert!(
            !e.is_intact(),
            "a changed body must not still read as intact"
        );
    }

    #[test]
    fn an_encoded_packet_is_its_own_packet() {
        let e = EncodedPacket::new(
            Some(Address::new("a", "1")),
            Address::new("b", "2"),
            b"xyz".to_vec(),
        );
        assert_eq!(Packet::from(&e).unwrap(), Address::new("a", "1"));
        assert_eq!(Packet::to(&e), Address::new("b", "2"));
        assert_eq!(Packet::body(&e), b"xyz");
        assert_eq!(Packet::digest(&e), e.digest);
    }

    #[test]
    fn an_address_kind_names_itself() {
        assert_eq!(AddressKind::Node.as_str(), "node");
        assert_eq!(AddressKind::Unix.as_str(), "unix");
        assert_eq!(AddressKind::Memory.as_str(), "memory");
        assert_eq!(address_kind::STDIO, "stdio");
    }

    #[test]
    fn the_vec_codec_decodes_into_an_encoded_packet() {
        let e = VecCodec
            .decode(None, Address::new("t", "x"), b"raw".to_vec())
            .unwrap();
        assert_eq!(e.body(), b"raw");
        assert_eq!(VecCodec.name(), "vec");
    }

    /// An address renders as `kind:value` — the form a log line and a wire
    /// header both use, so the rendering is part of the contract rather than
    /// a Display impl nobody may rely on.
    #[test]
    fn an_address_renders_as_kind_colon_value() {
        assert_eq!(Address::new("node", "abc").to_string(), "node:abc");
        assert_eq!(
            Address::new("tcp", "127.0.0.1:7000").to_string(),
            "tcp:127.0.0.1:7000"
        );
    }

    /// Every address kind names itself, and the names are the ones the
    /// adapters speak. A typo here would make an address unmatchable.
    #[test]
    fn every_address_kind_names_itself() {
        for (kind, want) in [
            (AddressKind::Node, "node"),
            (AddressKind::Socket, "socket"),
            (AddressKind::Tcp, "tcp"),
            (AddressKind::Udp, "udp"),
            (AddressKind::Unix, "unix"),
            (AddressKind::Stdio, "stdio"),
            (AddressKind::Memory, "memory"),
        ] {
            assert_eq!(kind.as_str(), want);
        }
    }

    /// An encoded packet's LENGTH is the length of its body, and an empty
    /// body is empty — a socket's framing decision reads these.
    #[test]
    fn an_encoded_packets_length_is_its_bodys_length() {
        let e = EncodedPacket::new(
            Some(Address::new("a", "1")),
            Address::new("b", "2"),
            b"xyz".to_vec(),
        );
        assert_eq!(e.len(), 3);
        assert!(!e.is_empty());
        let empty = EncodedPacket::new(None, Address::new("b", "2"), Vec::new());
        assert_eq!(empty.len(), 0);
        assert!(empty.is_empty());
    }

    /// The JSON codec carries the body through untouched — it is a codec for
    /// the WIRE, not a parser of the body.
    #[test]
    fn the_json_codec_carries_the_body_through_untouched() {
        let e = EncodedPacket::new(
            Some(Address::new("a", "1")),
            Address::new("b", "2"),
            b"{\"not\":\"parsed\"}".to_vec(),
        );
        let encoded = JsonCodec.encode(&e).unwrap();
        assert_eq!(encoded.body(), b"{\"not\":\"parsed\"}");
        let decoded = JsonCodec
            .decode(
                Some(Address::new("a", "1")),
                Address::new("b", "2"),
                b"{\"not\":\"parsed\"}".to_vec(),
            )
            .unwrap();
        assert_eq!(decoded.body(), b"{\"not\":\"parsed\"}");
        assert_eq!(JsonCodec.name(), "json");
    }

    /// `EncodedPacket::encode` is the one-line bridge from the decoded world
    /// to the wire, and it must be the same result as the codec's own.
    #[test]
    fn encoding_through_the_bridge_matches_the_codec() {
        let e = EncodedPacket::new(
            Some(Address::new("a", "1")),
            Address::new("b", "2"),
            b"payload".to_vec(),
        );
        let via_bridge = EncodedPacket::encode(&e, &VecCodec).unwrap();
        let via_codec = VecCodec.encode(&e).unwrap();
        assert_eq!(via_bridge.body(), via_codec.body());
        assert_eq!(via_bridge.to, via_codec.to);
    }
}
