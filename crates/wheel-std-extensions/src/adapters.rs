// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Bundled adapter implementations.
//!
//! Each submodule is gated on the feature that pulls in what it needs, so a
//! build that only names the traits carries none of these.
//!
//! | adapter | primitive | feature |
//! |---------|-----------|---------|
//! | [`program::CommandProgram`] | [`Program`](wheel_core::Program) | `process` |
//!
//! # Why these live here and not in `wheel-core`
//!
//! `wheel-core` is the traits and nothing else. The adapters are
//! implementations, so they live in the extensions crate behind a feature, and
//! a deployment that wants only the traits never enables them.

#[cfg(feature = "adapters-process")]
pub mod program;
