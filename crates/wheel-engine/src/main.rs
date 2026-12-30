// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `wheel-engine` — one process per project, inside its sandbox.
//!
//! Deliberately thin: everything it does lives in the library, so `wheeld`
//! and this binary cannot diverge in what an engine actually is.

use std::process::ExitCode;

use wheel_engine::Config;

fn main() -> ExitCode {
    // A helper running as a node, not an engine: it must reach none of what follows.
    let mut args = std::env::args_os().skip(1);
    if args
        .next()
        .is_some_and(|a| a == wheel_kernel::as_node::SUBCOMMAND)
    {
        return ExitCode::from(wheel_kernel::as_node::serve(args) as u8);
    }
    // First, so that no thread or child ever exists in an unhardened engine.
    if let Err(e) = wheel_engine::harden_process() {
        eprintln!("wheel-engine: {e}");
        return ExitCode::FAILURE;
    }

    // Misconfiguration must fail loudly and immediately with a one-line reason:
    // the host reads a non-zero exit as "this sandbox is broken", which is far
    // better than an engine that boots half-configured and accepts traffic.
    let cfg = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("wheel-engine: {e}");
            return ExitCode::from(2);
        }
    };

    // Run by the host before the first split start: say who owns what, and exit.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|a| a == "--migrate-uids")
    {
        return migrate(&cfg);
    }

    let json_logs = cfg.json_logs;
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("wheel-engine: cannot start tokio runtime: {e}");
            return ExitCode::FAILURE;
        }
    };

    // The binary owns the process, so the binary owns the logging.
    wheel_engine::init_tracing(json_logs);

    match runtime.block_on(wheel_engine::serve(cfg)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("wheel-engine: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn migrate(cfg: &Config) -> ExitCode {
    let Some(block) = wheel_kernel::spawn::uid_block() else {
        eprintln!("wheel-engine: --migrate-uids needs a uid block");
        return ExitCode::from(2);
    };
    match wheel_engine::migrate_uids(&cfg.data_dir, block) {
        Ok(entries) => {
            println!("wheel-engine: {} directories to re-own", entries.len());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("wheel-engine: migration refused: {e:#}");
            ExitCode::FAILURE
        }
    }
}
