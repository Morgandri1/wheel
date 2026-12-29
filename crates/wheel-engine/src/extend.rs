// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The entry point for an engine binary that carries extensions.
//!
//! An extension is a crate compiled into the binary, with the engine's own trust. A deployment
//! that has one ships its own `main` under the name `wheel-engine`:
//!
//! ```no_run
//! use wheel_core::{Extensions, RegistryError};
//!
//! fn register(_: &mut Extensions) -> Result<(), RegistryError> {
//!     Ok(())
//! }
//!
//! fn main() -> std::process::ExitCode {
//!     wheel_engine::EngineBuilder::default()
//!         .extension("acme", register)
//!         .run()
//! }
//! ```

use std::process::ExitCode;
use std::sync::Arc;

use wheel_core::{Extensions, FrozenExtensions, Registration, RegistryError};

use crate::{adapters, config::Config, update};

/// The standard extensions, and whatever a binary adds to them.
#[derive(Clone)]
pub struct EngineBuilder {
    extensions: Vec<(String, Registration)>,
}

impl Default for EngineBuilder {
    /// What the stock `wheel-engine` runs: the built-ins register like anyone else.
    fn default() -> Self {
        Self {
            extensions: Vec::new(),
        }
        .extension("wheel-engine", adapters::standard_extensions)
    }
}

impl EngineBuilder {
    /// Add an extension under the name a clash will report it by.
    pub fn extension(mut self, name: impl Into<String>, register: Registration) -> Self {
        self.extensions.push((name.into(), register));
        self
    }

    /// Run every registration and close the registry.
    pub fn registry(&self) -> Result<FrozenExtensions, RegistryError> {
        let mut open = Extensions::new();
        for (name, register) in &self.extensions {
            // The registry keeps the first failure, and `freeze` returns it.
            let _ = open.install(name.clone(), *register);
        }
        open.freeze()
    }

    /// As [`crate::serve_until_with`], with these extensions.
    pub async fn serve_until(
        &self,
        cfg: Config,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
        update: Option<Arc<dyn update::UpdateHook>>,
    ) -> anyhow::Result<()> {
        crate::serve_registered(cfg, self.registry()?, shutdown, update).await
    }

    /// The whole of an engine binary's `main`: harden the process, read the environment, and
    /// serve until SIGTERM or SIGINT.
    pub fn run(self) -> ExitCode {
        // First, so that no thread or child ever exists in an unhardened engine.
        if let Err(e) = crate::harden_process() {
            eprintln!("wheel-engine: {e}");
            return ExitCode::FAILURE;
        }

        // Misconfiguration must fail loudly and immediately with a one-line reason: the host
        // reads a non-zero exit as "this sandbox is broken", which is far better than an engine
        // that boots half-configured and accepts traffic.
        let cfg = match Config::from_env() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("wheel-engine: {e}");
                return ExitCode::from(2);
            }
        };
        let extensions = match self.registry() {
            Ok(x) => x,
            Err(e) => {
                eprintln!("wheel-engine: {e}");
                return ExitCode::from(2);
            }
        };

        let json_logs = cfg.json_logs;
        let runtime = match tokio::runtime::Runtime::new() {
            Ok(r) => r,
            Err(e) => {
                eprintln!("wheel-engine: cannot start tokio runtime: {e}");
                return ExitCode::FAILURE;
            }
        };

        // The binary owns the process, so the binary owns the logging.
        crate::init_tracing(json_logs);

        let serving = crate::serve_registered(cfg, extensions, crate::shutdown_signal(), None);
        match runtime.block_on(serving) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("wheel-engine: {e:#}");
                ExitCode::FAILURE
            }
        }
    }
}
