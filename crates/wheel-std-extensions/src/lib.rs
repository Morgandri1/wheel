// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! # wheel-std-extensions
//!
//! The extensions Wheel ships with: the behaviours an engine runs on, rather
//! than builds in. Each is behind its own feature flag, so a deployment that
//! drives a different coding-agent CLI does not compile the Claude harness, and
//! a deployment that wants no Workflow Builder does not pay for it.
//!
//! | feature | what it is |
//! |---------|-----------|
//! | `supervisor` | one actor per agent node, owning its child process |
//! | `harness-claude` | how the supervisor drives the Claude Code CLI |
//! | `builder` | the Workflow Builder conversation |
//! | `full` | all of the above — what a normal deployment asks for |
//!
//! ## Why this is its own crate
//!
//! The supervisor is the largest moving part of an engine and the one most
//! likely to be replaced: a deployment that drives agents a different way — an
//! HTTP agent source instead of a CLI child, a different delivery policy —
//! wants to swap it without forking the control plane. Splitting it out makes
//! that a dependency choice rather than a patch. The control plane
//! (`wheel-engine`) depends on this crate through the small traits the kernel
//! defines ([`EngineControl`](wheel_kernel::update::EngineControl)), so a
//! second supervisor is a second implementation, not a second engine.
//!
//! ## Writing an extension
//!
//! This crate is the *standard* extensions, not the SDK for writing your own.
//! The SDK is `wheel-core`: the four primitive traits ([`Agent`],
//! [`Socket`], [`Packet`], [`Program`]) and the [`Extensions`](wheel_core::Extensions)
//! registry a deployment fills in at boot. An extension that is not one of
//! Wheel's built-ins is a crate that implements those traits and registers
//! them — it needs nothing from here.

#[cfg(feature = "builder")]
pub mod builder;
#[cfg(feature = "supervisor")]
pub mod control;
#[cfg(any(feature = "harness-claude", feature = "harness-acp"))]
pub mod harness;
#[cfg(feature = "supervisor")]
pub mod supervisor;

/// The bundled adapter implementations: an OpenAI-compatible agent, a command
/// program, and sockets for memory, TCP, UDP and unix. One feature each, so a
/// deployment that needs none of them compiles none of them.
#[cfg(any(
    feature = "adapters-http",
    feature = "adapters-process",
    feature = "adapters-net"
))]
pub mod adapters;

#[cfg(feature = "supervisor")]
pub use control::SupervisorControl;
#[cfg(any(feature = "harness-claude", feature = "harness-acp"))]
pub use harness::{Harness, HarnessEvent, SpawnSpec, StartupFailure};
#[cfg(feature = "supervisor")]
pub use supervisor::Supervisor;
