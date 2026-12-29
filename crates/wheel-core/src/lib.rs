// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! # wheel-core
//!
//! Wheel's primitives, and nothing above them. This is the lowest crate in the
//! workspace: it depends on no other Wheel crate, and everything else depends
//! on it. Two things live here and only here — the four primitive traits, and
//! the two canonical scalars every layer agrees on byte-for-byte
//! ([`Timestamp`] and [`digest::sha256_hex`]).
//!
//! Wheel is built around four primitives:
//!
//! | primitive | what it is                                    | trait            |
//! |-----------|-----------------------------------------------|------------------|
//! | **Agent** | an agnostic handle on any OpenAI-compatible source | [`Agent`]   |
//! | **Socket**| any line of communication — a pipe, a tunnel  | [`Socket`]       |
//! | **Packet**| any finite, addressable piece of data         | [`Packet`]       |
//! | **Program**| any deterministic / authored compute object  | [`Program`]      |
//!
//! Everything Wheel does is derived from those four. The derived elements —
//! [`Script`](derived::Script), [`Endpoint`](derived::Endpoint),
//! [`Database`](derived::Database), [`SecretStore`](derived::SecretStore),
//! [`Context`](derived::Context) and [`Store`](derived::Store) — are gated
//! behind the `full` feature (and its `derived` sub-feature), because a crate
//! that only wants to move a [`Packet`] must not drag in an HTTP client, a
//! process spawner or a network stack.
//!
//! ## Extensions
//!
//! The engine runs on extensions. Every function that needs an agent takes an
//! [`Agent`]; every function that needs a socket takes a [`Socket`]; every
//! function that needs a packet takes a [`Packet`]; every function that takes a
//! [`Program`] executes it immediately. Concretely, anything that can take a
//! trait object does, and the implementations are collected in one
//! [`Extensions`] registry handed to the engine at boot rather than hardcoded
//! at the call site.
//!
//! ## What is NOT here
//!
//! The bundled *implementations* — an OpenAI-compatible agent, a command
//! program, sockets for memory, TCP, UDP and unix — live in
//! `wheel-std-extensions`, one feature each. They are implementations, and
//! implementations pull dependencies; a crate that wants only the traits must
//! not compile an HTTP client, and Cargo unifies features workspace-wide, so
//! an implementation behind a feature of THIS crate still reaches every
//! dependent of this crate.

pub mod agent;
pub mod digest;
pub mod flags;
pub mod packet;
pub mod program;
pub mod registry;
pub mod socket;
pub mod timestamp;

#[cfg(feature = "derived")]
pub mod derived;

pub use agent::{
    Agent, AgentError, AgentEvent, AgentMessage, AgentReply, AgentSession, AgentSource, AgentTurn,
    Usage,
};
pub use digest::{sha256, sha256_hex};
pub use flags::{Flag, FlagDef, FlagSet, FlagState};
pub use packet::{Address, AddressKind, CodecError, EncodedPacket, Packet, PacketCodec};
pub use program::{Program, ProgramError, ProgramInput, ProgramOutcome, ProgramSource};
pub use registry::Extensions;
pub use socket::{Socket, SocketDialer, SocketError, SocketKind, SocketListener};
pub use timestamp::Timestamp;

#[cfg(feature = "derived")]
pub use derived::{
    Context, Database, Endpoint, EndpointRequest, EndpointResponse, QueryError, QueryResult,
    Script, SecretContext, SecretError, SecretStore, SecretValue, Store, StoreEntry, StoreError,
};

/// A boxed future, hand-written rather than pulled from `async-trait`: these
/// traits must stay object-safe so a registry can hold `Arc<dyn Agent>` and
/// friends, and the workspace's dependency budget has no room for a proc macro
/// to do the same job.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;
