// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `wheel-host migrate-reset <project id>`: the operator's remedy after an interrupted uid split
//! migration (runbook). Forgets the pre-migration snapshot root stored in `host.db` and removes
//! `engine-tmp/repos-journal.json` and the in-dir `.uid-split-snapshot`, so the next start takes a
//! fresh snapshot instead of trusting one from before the interruption. Refuses unless the host
//! does not mean the project to run and nothing of its uid block is alive. Run as root on the host,
//! with the host's environment.

use std::os::fd::{AsFd, AsRawFd};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use uuid::Uuid;

use crate::host::config::{Backend, Config};
use crate::host::prepare::{snapshot, Block};
use crate::host::sandbox::process::ProcessSandbox;
use crate::host::store::Store;
use crate::host::{layout, migrate};

pub const SUBCOMMAND: &str = "migrate-reset";
pub const USAGE: &str = "usage: wheel-host migrate-reset <project id>";
const JOURNAL: &str = "repos-journal.json";

pub fn main(args: &[String]) -> ExitCode {
    let id = match args {
        [one] => match Uuid::parse_str(one) {
            Ok(id) => id,
            Err(_) => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        },
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let outcome = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("runtime")
        .and_then(|rt| rt.block_on(reset_from_env(&id)));
    match outcome {
        Ok(cleared) => {
            for line in cleared {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("wheel-host {SUBCOMMAND}: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn reset_from_env(id: &Uuid) -> Result<Vec<String>> {
    let cfg = Config::from_env().context("configuration")?;
    if cfg.backend != Backend::Process {
        bail!("only the process backend keeps the snapshot in host.db");
    }
    let stride = cfg.uid_stride;
    let store = Arc::new(Store::open(&format!("{}/host.db", cfg.data_dir))?);
    let data = ProcessSandbox::new(cfg, store.clone()).project_dir(id);
    reset(&store, id, &data, Path::new("/proc"), stride).await
}

/// Clears one project's stored migration snapshot and journal, after proving it stopped. Returns
/// one line per thing looked at, saying what was done to it.
pub async fn reset(
    store: &Store,
    id: &Uuid,
    data: &Path,
    proc_root: &Path,
    stride: u32,
) -> Result<Vec<String>> {
    let Some(want_running) = store.desired_running(id).await? else {
        bail!("no project {id} in host.db");
    };
    if want_running {
        bail!("project {id} is running or set to run: stop it first");
    }
    if let Some(base) = store.get(id).await?.and_then(|r| r.uid_base) {
        let label = id.to_string();
        Block {
            data,
            scratch: data,
            proc_root,
            base,
            stride,
            label: &label,
        }
        .ensure_quiet()?;
    }
    let dir = migrate::open_dir(data)?;
    let tmp = open_engine_tmp(dir.as_fd())?;
    let mut out = Vec::new();
    let stored = store.migrate_snapshot(id).await?.is_some();
    store.set_migrate_snapshot(id, None).await?;
    out.push(format!(
        "host.db migrate_snapshot: {}",
        if stored { "cleared" } else { "was not set" }
    ));
    out.push(match tmp {
        None => format!("{}/{JOURNAL}: absent", layout::ENGINE_TMP),
        Some(tmp) => described(
            &format!("{}/{JOURNAL}", layout::ENGINE_TMP),
            unlink(tmp.as_fd(), JOURNAL)?,
        ),
    });
    out.push(described(
        snapshot::RECORD,
        unlink(dir.as_fd(), snapshot::RECORD)?,
    ));
    Ok(out)
}

fn described(name: &str, removed: bool) -> String {
    format!("{name}: {}", if removed { "removed" } else { "absent" })
}

/// `engine-tmp` as a dir fd, never through a link; `None` if there is none.
fn open_engine_tmp(data: std::os::fd::BorrowedFd) -> Result<Option<std::os::fd::OwnedFd>> {
    match migrate::open_dir_at(data, &migrate::cstr(layout::ENGINE_TMP)?) {
        Ok(fd) => Ok(Some(fd)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::Error::new(e).context(format!(
            "{} is not a plain directory; left alone",
            layout::ENGINE_TMP
        ))),
    }
}

/// Unlinks the name itself, never what it points to; `false` if there was nothing.
fn unlink(dir: std::os::fd::BorrowedFd, name: &str) -> Result<bool> {
    let n = migrate::cstr(name)?;
    // SAFETY: valid fd and name; unlinkat removes the name and never follows it.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), n.as_ptr(), 0) } == 0 {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    if e.kind() == std::io::ErrorKind::NotFound {
        Ok(false)
    } else {
        Err(anyhow::Error::new(e).context(format!("removing {name}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u32 = 61_568;
    const STRIDE: u32 = 64;

    struct Fixture {
        dir: std::path::PathBuf,
        store: Store,
        id: Uuid,
        data: std::path::PathBuf,
        proc_root: std::path::PathBuf,
    }

    async fn fixture() -> Fixture {
        let dir = std::env::temp_dir().join(format!("wheel-migrate-reset-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("host.db").display().to_string()).unwrap();
        let id = Uuid::new_v4();
        store.upsert(&id, "s", "k").await.unwrap();
        store
            .allocate_uid(&id, BASE, STRIDE)
            .await
            .expect("a block for the project");
        let data = dir.join("data");
        std::fs::create_dir_all(data.join(layout::ENGINE_TMP)).unwrap();
        let proc_root = dir.join("proc");
        std::fs::create_dir_all(&proc_root).unwrap();
        Fixture {
            dir,
            store,
            id,
            data,
            proc_root,
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.dir).ok();
        }
    }

    impl Fixture {
        async fn reset(&self) -> Result<Vec<String>> {
            let base = self.store.get(&self.id).await.unwrap().unwrap().uid_base;
            assert!(base.is_some());
            reset(&self.store, &self.id, &self.data, &self.proc_root, STRIDE).await
        }

        fn journal(&self) -> std::path::PathBuf {
            self.data.join(layout::ENGINE_TMP).join(JOURNAL)
        }

        fn record(&self) -> std::path::PathBuf {
            self.data.join(snapshot::RECORD)
        }

        async fn stage_everything(&self) {
            self.store
                .set_migrate_snapshot(&self.id, Some("{\"repos\":[],\"quarantines\":[]}"))
                .await
                .unwrap();
            std::fs::write(self.journal(), "{}").unwrap();
            std::fs::write(self.record(), "{}").unwrap();
        }
    }

    #[tokio::test]
    async fn it_clears_the_stored_record_and_both_files_and_says_so() {
        let f = fixture().await;
        f.stage_everything().await;
        let out = f.reset().await.unwrap();
        assert_eq!(
            out,
            vec![
                "host.db migrate_snapshot: cleared".to_string(),
                format!("{}/{JOURNAL}: removed", layout::ENGINE_TMP),
                format!("{}: removed", snapshot::RECORD),
            ]
        );
        assert_eq!(f.store.migrate_snapshot(&f.id).await.unwrap(), None);
        assert!(std::fs::symlink_metadata(f.journal()).is_err());
        assert!(std::fs::symlink_metadata(f.record()).is_err());

        let again = f.reset().await.unwrap();
        assert_eq!(
            again,
            vec![
                "host.db migrate_snapshot: was not set".to_string(),
                format!("{}/{JOURNAL}: absent", layout::ENGINE_TMP),
                format!("{}: absent", snapshot::RECORD),
            ],
            "a second run finds nothing and is not an error"
        );
    }

    #[tokio::test]
    async fn it_refuses_a_project_the_host_means_to_run_and_changes_nothing() {
        let f = fixture().await;
        f.stage_everything().await;
        f.store.set_desired_running(&f.id, true).await.unwrap();
        let err = f.reset().await.unwrap_err();
        assert!(format!("{err:#}").contains("stop it first"), "{err:#}");
        assert!(f.store.migrate_snapshot(&f.id).await.unwrap().is_some());
        assert!(f.journal().exists() && f.record().exists());
    }

    #[tokio::test]
    async fn it_refuses_while_a_process_of_the_block_is_alive_and_changes_nothing() {
        let f = fixture().await;
        f.stage_everything().await;
        let pid = f.proc_root.join("4242");
        std::fs::create_dir_all(&pid).unwrap();
        let uid = BASE + 5;
        std::fs::write(
            pid.join("status"),
            format!("Name:\tclaude\nState:\tS (sleeping)\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
        )
        .unwrap();
        let err = f.reset().await.unwrap_err();
        assert!(format!("{err:#}").contains("pid 4242"), "{err:#}");
        assert!(f.store.migrate_snapshot(&f.id).await.unwrap().is_some());
        assert!(f.journal().exists() && f.record().exists());
    }

    #[tokio::test]
    async fn it_does_not_follow_a_symlinked_engine_tmp() {
        let f = fixture().await;
        f.stage_everything().await;
        let elsewhere = f.data.parent().unwrap().join("elsewhere");
        std::fs::rename(f.data.join(layout::ENGINE_TMP), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, f.data.join(layout::ENGINE_TMP)).unwrap();
        let err = f.reset().await.unwrap_err();
        assert!(
            format!("{err:#}").contains("not a plain directory"),
            "{err:#}"
        );
        assert!(
            elsewhere.join(JOURNAL).exists(),
            "the link's target is never touched"
        );
        assert!(
            f.store.migrate_snapshot(&f.id).await.unwrap().is_some() && f.record().exists(),
            "refused before anything was cleared"
        );
    }

    #[tokio::test]
    async fn an_unknown_project_is_refused() {
        let f = fixture().await;
        let other = Uuid::new_v4();
        let err = reset(&f.store, &other, &f.data, &f.proc_root, STRIDE)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("no project"), "{err:#}");
    }
}
