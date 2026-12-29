// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `wheel-engine` — one process per project, inside its sandbox.
//!
//! Deliberately thin: everything it does lives in the library, so `wheeld`, this binary and a
//! binary with extensions cannot diverge in what an engine actually is.

use std::process::ExitCode;

fn main() -> ExitCode {
    wheel_engine::EngineBuilder::default().run()
}
