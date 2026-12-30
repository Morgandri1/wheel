// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `wheel-host migrate-check`: the uid split's release preflight (plan U4). Runs
//! `wheel-engine --migrate-uids --check` as each project's engine uid, the same way a start does,
//! for every project still before the split, with the host's own configuration and `host.db`, so
//! no secret goes on a command line. Read-only: the engine opens its database read-only and writes
//! nothing. Prints one line per project and exits non-zero if any would refuse, which blocks the
//! release. Run as root on the host, with the host's environment, while the host is serving.

use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use uuid::Uuid;

use crate::host::config::{Backend, Config};
use crate::host::sandbox::process::ProcessSandbox;
use crate::host::store::Store;

pub const SUBCOMMAND: &str = "migrate-check";

pub fn main(_args: &[String]) -> ExitCode {
    let outcome = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("runtime")
        .and_then(|rt| rt.block_on(check_all()));
    match outcome {
        Ok(results) => {
            print!("{}", report(&results));
            if results.iter().all(|(_, r)| r.is_ok()) {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(e) => {
            eprintln!("wheel-host {SUBCOMMAND}: {e:#}");
            ExitCode::from(2)
        }
    }
}

async fn check_all() -> Result<Vec<(Uuid, Result<()>)>> {
    let cfg = Config::from_env().context("configuration")?;
    if cfg.backend != Backend::Process {
        bail!("only the process backend migrates from the host; the docker entry checks itself");
    }
    let store = Arc::new(Store::open(&format!("{}/host.db", cfg.data_dir))?);
    ProcessSandbox::new(cfg, store).migrate_check_all().await
}

/// One line per project, `PASS` or `FAIL` with the engine's report indented under it, and a
/// summary line.
pub fn report(results: &[(Uuid, Result<()>)]) -> String {
    let mut out = String::new();
    for (id, r) in results {
        match r {
            Ok(()) => out.push_str(&format!("PASS {id}\n")),
            Err(e) => {
                out.push_str(&format!("FAIL {id}\n"));
                for line in format!("{e:#}").lines() {
                    out.push_str(&format!("    {line}\n"));
                }
            }
        }
    }
    let failed = results.iter().filter(|(_, r)| r.is_err()).count();
    out.push_str(&format!(
        "{} project(s) checked, {failed} would refuse{}\n",
        results.len(),
        if failed == 0 { "" } else { ": do not release" }
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_is_named_with_its_report_and_says_not_to_release() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let out = report(&[
            (a, Ok(())),
            (
                b,
                Err(anyhow::anyhow!(
                    "migration_workspace_failed: node x: .git is a directory\nnode y: a FIFO"
                )),
            ),
        ]);
        assert!(out.contains(&format!("PASS {a}")));
        assert!(out.contains(&format!("FAIL {b}\n    migration_workspace_failed")));
        assert!(out.contains("    node y: a FIFO"));
        assert!(out.ends_with("2 project(s) checked, 1 would refuse: do not release\n"));
        assert_eq!(
            report(&[]),
            "0 project(s) checked, 0 would refuse\n",
            "nothing to migrate is a pass"
        );
    }
}
