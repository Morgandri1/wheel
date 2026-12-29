// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Bundled adapter implementations.
//!
//! Each submodule is gated on the feature that pulls in what it needs, so a
//! build that only names the traits carries none of these. This is the whole
//! point of the feature split: [`wheel_core::Agent`] is a trait with no
//! dependency, and [`agent::OpenAiAgent`] is one implementation that needs an
//! HTTP client.
//!
//! | adapter | primitive | feature |
//! |---------|-----------|---------|
//! | [`agent::OpenAiAgent`] | [`Agent`](wheel_core::Agent) | `http` |
//! | [`program::CommandProgram`] | [`Program`](wheel_core::Program) | `process` |
//! | [`socket::MemorySocket`] | [`Socket`](wheel_core::Socket) | `net` |
//! | [`socket::TcpSocket`]/[`UdpSocket`]/[`UnixSocket`] | [`Socket`](wheel_core::Socket) | `net` |
//!
//! # Why these live here and not in `wheel-core`
//!
//! `wheel-core` is the traits and nothing else: a crate that wants to name a
//! [`Packet`](wheel_core::Packet) must not compile an HTTP client. The
//! adapters are implementations, and implementations pull dependencies — so
//! they live in the extensions crate, behind a feature each, and a deployment
//! that wants only the traits never enables them.
//!
//! They were in `wheel-core` until this split, and the cost was measurable:
//! Cargo unifies features workspace-wide, so `wheel-core`'s `http` feature
//! (which pulls `reqwest`) leaked through `wheel-board` into `wheel-cli` —
//! which must never link an HTTP client, and whose dependency ceiling said so.

#[cfg(feature = "adapters-http")]
pub mod agent;

#[cfg(feature = "adapters-process")]
pub mod program;

#[cfg(feature = "adapters-net")]
pub mod socket;
