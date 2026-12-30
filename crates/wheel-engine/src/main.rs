// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `wheel-engine` — one process per project, inside its sandbox.
//!
//! Deliberately thin: everything it does lives in the library, so `wheeld`
//! and this binary cannot diverge in what an engine actually is.

use std::path::Path;
use std::process::ExitCode;

use wheel_engine::Config;

fn main() -> ExitCode {
    if let Some(code) = wheel_engine::serve_as_node() {
        return ExitCode::from(code as u8);
    }
    // First, so that no thread or child ever exists in an unhardened engine.
    if let Err(e) = wheel_engine::harden_process() {
        eprintln!("wheel-engine: {e}");
        return ExitCode::FAILURE;
    }

    // Run by the host before the first split start: say who owns what, and exit.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|a| a == "--migrate-uids")
    {
        return match Config::for_migration() {
            Ok((data_dir, json_logs)) => migrate(&data_dir, json_logs),
            Err(e) => {
                eprintln!("wheel-engine: {e}");
                ExitCode::from(2)
            }
        };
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
            // A boot refusal is a misconfigured sandbox, like a bad variable.
            if e.downcast_ref::<wheel_engine::BootRefusal>().is_some() {
                ExitCode::from(2)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

/// Whatever stops the notes being read stops the check or the run too, which says why.
fn print_notes(data_dir: &Path) {
    for line in wheel_engine::migration_notes(data_dir).unwrap_or_default() {
        println!("wheel-engine: {line}");
    }
}

fn migrate(data_dir: &Path, json_logs: bool) -> ExitCode {
    // Read-only, so it runs against a project that has no block yet.
    if std::env::args_os().nth(2).is_some_and(|a| a == "--check") {
        let Some(block) = wheel_kernel::spawn::uid_block()
            .or_else(|| wheel_kernel::spawn::UidBlock::new(20000, 64))
        else {
            return ExitCode::from(2);
        };
        print_notes(data_dir);
        return match wheel_engine::check_uids(data_dir, block) {
            Ok(()) => {
                println!("wheel-engine: the migration would not be refused");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("wheel-engine: migration would be refused: {e:#}");
                ExitCode::FAILURE
            }
        };
    }
    let Some(block) = wheel_kernel::spawn::uid_block() else {
        eprintln!("wheel-engine: --migrate-uids needs a uid block");
        return ExitCode::from(2);
    };
    print_notes(data_dir);
    // What the migration reports about the board it was given is logged, not returned.
    wheel_engine::init_tracing(json_logs);
    match wheel_engine::migrate_uids(data_dir, block) {
        Ok(nodes) => {
            let paths: usize = nodes.iter().map(|node| node.paths.len()).sum();
            println!("wheel-engine: {paths} directories to re-own");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("wheel-engine: migration refused: {e:#}");
            ExitCode::FAILURE
        }
    }
}
