// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! # wheel-kernel
//!
//! The per-project engine's infrastructure, below both the API and the
//! extensions. It holds everything that is *not* a primitive and *not* a
//! pluggable behaviour, but that both the control plane and the agent
//! supervisor need to agree on:
//!
//! | module | what it owns |
//! |--------|--------------|
//! | [`config`] | the engine's boot configuration |
//! | [`db`] | the sqlite board, messages, tables and tokens |
//! | [`vault`] | secrets at rest (AES-256-GCM, AAD-bound) |
//! | [`auth`] | credential classification and the OAuth session model |
//! | [`oauth`] | the login/refresh flow, driven through [`spawn`] |
//! | [`events`] | the `/v1/events` fan-out |
//! | [`layout`] | the host-made directories and the check before trusting one |
//! | [`caps`] | the wire-capability check every `/v1/cli/*` call runs |
//! | [`tools`] | imported HTTP tool specs and their agent view |
//! | [`mcp`] | the MCP stdio server's request handling |
//! | [`spawn`] | the one way a child process is started (F015) |
//! | [`principal`] | the one validator for a Wheel principal string |
//! | [`peercred`] | the unix-socket peer-credential guard |
//!
//! The layering is deliberate: `wheel-engine`'s control plane and its
//! extensions both depend on this crate, so neither has to depend on the other.
//! A module lands here when both need it; a module that only the control plane
//! needs stays in `wheel-engine`, and one that is a pluggable behaviour goes to
//! `wheel-std-extensions`.

pub mod as_node;
pub mod auth;
pub mod caps;
pub mod config;
pub mod db;
pub mod events;
pub mod layout;
pub mod mcp;
pub mod oauth;
pub mod peercred;
pub mod principal;
pub mod spawn;
pub mod tools;
pub mod update;
pub mod vault;

pub use config::Config;
pub use events::Bus;
pub use spawn::child_command;
