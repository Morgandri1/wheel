// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `wheel-host` — the sandbox supervisor (ARCHITECTURE §4b).
//!
//! Runs on the single engine machine, one instance only. Owns every project's sandbox and is the
//! only process that holds engine secrets at runtime. It has no public domain: the API reaches it
//! over private networking with a bearer secret, and nothing else may.
//!
//! The implementation lives in `wheel_engine::host`, the same library the engine binary uses, so
//! the boot sequence has one implementation and tests can reach it. This binary is a thin wrapper
//! around `wheel_engine::host::serve`.

use anyhow::{Context, Result};
use wheel_engine::host::config::Config;

fn main() -> Result<std::process::ExitCode> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        use wheel_engine::host::{engine_entry, migrate_check, migrate_reset, uid_probe};
        let args: Vec<String> = std::env::args().skip(1).collect();
        match args.first().map(String::as_str) {
            Some(uid_probe::SUBCOMMAND) => return Ok(uid_probe::main(&args[1..])),
            Some(engine_entry::SUBCOMMAND) => return Ok(engine_entry::main(&args[1..])),
            Some(migrate_check::SUBCOMMAND) => return Ok(migrate_check::main(&args[1..])),
            Some(migrate_reset::SUBCOMMAND) => return Ok(migrate_reset::main(&args[1..])),
            _ => {}
        }
    }
    // First, before the runtime's threads exist and before anything can be created.
    wheel_engine::host::close_new_files();
    run().map(|()| std::process::ExitCode::SUCCESS)
}

#[tokio::main]
async fn run() -> Result<()> {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,wheel_engine=debug".into()),
        )
        .init();

    let cfg = Config::from_env().context("configuration")?;
    tracing::info!(backend = ?cfg.backend, "wheel-host starting");
    wheel_engine::host::serve(cfg).await
}
