// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `wheel-host engine-entry`: the docker backend's root step inside a project's container
//! (finding 070 H7, plan "Docker").
//!
//! The container starts as root holding only [`crate::host::sandbox::docker::CAP_ADD`], under
//! Docker's default seccomp profile and `no-new-privileges`. This step does what the process
//! backend's host does before it spawns an engine (migration, layout, slot recycle), then becomes
//! the block's engine exactly as that host's child does ([`crate::host::engine_drop`], which also
//! trims the bounding set to SETUID/SETGID), stacks the block filter under Docker's, and execs
//! the engine under tini. Nothing of root survives the exec.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{bail, Context, Result};

use crate::host::config::SCRATCH_ROOT;
use crate::host::prepare::Block;

pub const SUBCOMMAND: &str = "engine-entry";
/// Tells the engine it was started by this entry, after the root step, so it may listen on the
/// container's `tcp://0.0.0.0:7000` under a block (plan L1 scope). Set here on every exec, never
/// taken from the container's env; the docker proxy refuses it in a container create.
pub const ENV_ENGINE_ENTRY: &str = "WHEEL_ENGINE_ENTRY";

const TINI: &str = "/usr/bin/tini";
const ENGINE: &str = "/usr/local/bin/wheel-engine";
/// What the engine, and so every agent under it, creates files with; as in the process backend.
const TENANT_UMASK: libc::mode_t = 0o022;

/// Entry point. Only returns on failure: success is an exec.
pub fn main(args: &[String]) -> ExitCode {
    let err = match run(args) {
        Ok(never) => match never {},
        Err(e) => e,
    };
    eprintln!("wheel-host engine-entry: {err:#}");
    ExitCode::from(2)
}

/// The block the container was created for. The host sets both; anything else refuses.
pub fn block_from(base: Option<&str>, stride: Option<&str>) -> Result<(u32, u32)> {
    use wheel_kernel::config::{ENV_UID_BASE, ENV_UID_STRIDE};
    let base: u32 = base
        .with_context(|| format!("{ENV_UID_BASE} is not set"))?
        .parse()
        .with_context(|| format!("{ENV_UID_BASE} is not a uid"))?;
    let stride: u32 = stride
        .with_context(|| format!("{ENV_UID_STRIDE} is not set"))?
        .parse()
        .with_context(|| format!("{ENV_UID_STRIDE} is not a number"))?;
    if stride != crate::host::config::UID_BLOCK {
        bail!(
            "{ENV_UID_STRIDE}={stride}, want {}",
            crate::host::config::UID_BLOCK
        );
    }
    if base == 0
        || base
            .checked_add(stride)
            .is_none_or(|end| end > i32::MAX as u32)
    {
        bail!("{ENV_UID_BASE}={base} is not a usable uid block");
    }
    Ok((base, stride))
}

fn run(args: &[String]) -> Result<std::convert::Infallible> {
    // SAFETY: geteuid takes no arguments and cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        bail!("must start as root to lay out the volume and drop to the uid block");
    }
    let (base, stride) = block_from(
        std::env::var(wheel_kernel::config::ENV_UID_BASE)
            .ok()
            .as_deref(),
        std::env::var(wheel_kernel::config::ENV_UID_STRIDE)
            .ok()
            .as_deref(),
    )?;
    if std::env::var_os("WHEEL_ISOLATION").is_some() {
        bail!("WHEEL_ISOLATION is wheeld's alone");
    }
    let proc_root = Path::new("/proc");
    if let Some(reason) =
        crate::host::kernel::start_refusal(&proc_root.join("sys/fs/protected_hardlinks"))
    {
        bail!("refusing to start: {reason}");
    }
    let data = PathBuf::from(std::env::var_os("WHEEL_DATA_DIR").unwrap_or_else(|| "/data".into()));
    let scratch = Path::new(SCRATCH_ROOT).join(base.to_string());
    let label = std::env::var("WHEEL_PROJECT_ID").unwrap_or_default();
    let block = Block {
        data: &data,
        scratch: &scratch,
        proc_root,
        base,
        stride,
        label: &label,
    };
    let filter = crate::host::seccomp::block_filter(base).map_err(anyhow::Error::msg)?;

    prepare(&block, &filter)?;

    let mut cmd = engine_command(args, &block);
    become_engine_on_exec(&mut cmd, base, filter);
    Err(cmd.exec()).context("exec tini")
}

/// The engine under tini, with what the root step decided. Everything else is the container's env.
fn engine_command(args: &[String], block: &Block<'_>) -> std::process::Command {
    let mut cmd = std::process::Command::new(TINI);
    cmd.arg("--")
        .arg(ENGINE)
        .args(args)
        .env(crate::supervisor::ENV_HOST_SCRATCH, block.scratch)
        .env("TMPDIR", block.engine_tmp())
        .env("HOME", block.data)
        .env(ENV_ENGINE_ENTRY, "docker");
    cmd
}

/// Everything before the engine: the scratch root is root's, the migration (once), the layout,
/// the retired slots.
fn prepare(block: &Block<'_>, filter: &[libc::sock_filter]) -> Result<()> {
    let scratch_root = Path::new(SCRATCH_ROOT);
    if let Some(old) = crate::host::migrate::reset_scratch_root(
        scratch_root,
        &mut crate::host::migrate::Kernel,
        0,
    )? {
        eprintln!(
            "wheel-host engine-entry: quarantined an old scratch root at {}",
            old.display()
        );
        clear_scratch_quarantine(&old, block.base);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("runtime for the migration")?;
    runtime.block_on(block.migrate_if_needed(false, false, |check| {
        let filter = filter.to_vec();
        async move { migrate_uids(block, filter, check) }
    }))?;
    block.ensure_layout()?;
    block.recycle_retired()
}

/// Deletes, each as its owner, what this container's block owns in the quarantined scratch root;
/// names what stays (plan M2).
fn clear_scratch_quarantine(old: &Path, base: u32) {
    let (Some(parent), Some(aside)) = (old.parent(), old.file_name().and_then(|n| n.to_str()))
    else {
        return;
    };
    let owner_of =
        |uid: u32| crate::host::block_owner(uid, &[base], crate::host::config::UID_BLOCK);
    match crate::host::migrate::clear_quarantine(
        parent,
        aside,
        &owner_of,
        &mut crate::host::migrate::Kernel,
    ) {
        Ok(kept) => {
            for (entry, uid) in kept {
                eprintln!(
                    "wheel-host engine-entry: kept {entry} (uid {uid}) in {}: no block owns it",
                    old.display()
                );
            }
        }
        Err(e) => eprintln!(
            "wheel-host engine-entry: could not clear {}, kept whole: {e:#}",
            old.display()
        ),
    }
}

/// `wheel-engine --migrate-uids`, as the block's engine under the block filter, with this
/// container's environment (the engine secret and vault key are already the engine's).
fn migrate_uids(block: &Block<'_>, filter: Vec<libc::sock_filter>, check: bool) -> Result<()> {
    let mut cmd = std::process::Command::new(ENGINE);
    cmd.arg("--migrate-uids");
    if check {
        cmd.arg("--check");
    }
    cmd.env("TMPDIR", block.engine_tmp())
        .env("HOME", block.data);
    become_engine_on_exec(&mut cmd, block.base, filter);
    let limit = crate::host::config::migrate_timeout()?;
    let out = crate::host::prepare::run_bounded(cmd, limit, check)?;
    crate::host::prepare::migrate_outcome(out.status, &out.stderr, check)
}

fn become_engine_on_exec(
    cmd: &mut std::process::Command,
    base: u32,
    filter: Vec<libc::sock_filter>,
) {
    // SAFETY: the closure runs between fork and exec (or before this process's own exec) and
    // makes only async-signal-safe syscalls on values prepared before the fork.
    unsafe {
        cmd.pre_exec(move || {
            libc::umask(TENANT_UMASK);
            crate::host::engine_drop::become_engine(base)?;
            crate::host::seccomp::install(&filter)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The marker is the entry's own value: a container env that already carries one is
    /// overridden, never passed through (plan L1 scope).
    #[test]
    fn the_engine_is_marked_as_started_by_the_entry_whatever_the_container_env_says() {
        let (data, scratch) = (Path::new("/data"), Path::new("/tmp/wheel-scratch/10001"));
        let block = Block {
            data,
            scratch,
            proc_root: Path::new("/proc"),
            base: 10_001,
            stride: 64,
            label: "p",
        };
        let cmd = engine_command(&["--x".into()], &block);
        let envs: Vec<_> = cmd
            .get_envs()
            .filter(|(k, _)| *k == ENV_ENGINE_ENTRY)
            .map(|(_, v)| v.map(|v| v.to_owned()))
            .collect();
        assert_eq!(envs, [Some("docker".into())]);
        assert_eq!(cmd.get_program(), TINI);
    }

    #[test]
    fn the_block_must_be_given_and_whole() {
        assert_eq!(block_from(Some("10001"), Some("64")).unwrap(), (10001, 64));
        for (base, stride, says) in [
            (None, Some("64"), "WHEEL_UID_BASE is not set"),
            (Some("10001"), None, "WHEEL_UID_STRIDE is not set"),
            (Some("x"), Some("64"), "not a uid"),
            (Some("10001"), Some("1"), "want 64"),
            (Some("0"), Some("64"), "not a usable uid block"),
            (Some("2147483600"), Some("64"), "not a usable uid block"),
        ] {
            let err = format!("{:#}", block_from(base, stride).unwrap_err());
            assert!(err.contains(says), "{base:?}/{stride:?}: {err}");
        }
    }

    /// Unprivileged, it refuses before reading anything: it never execs the engine as whoever
    /// started it.
    #[test]
    fn it_refuses_to_run_unless_root() {
        // SAFETY: geteuid takes no arguments and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let err = format!("{:#}", run(&[]).unwrap_err());
        assert!(err.contains("must start as root"), "{err}");
    }
}
