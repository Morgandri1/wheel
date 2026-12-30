// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The `process` sandbox backend: one unix uid per project, no container runtime.
//!
//! Railway gives us no docker daemon, so isolation here is the kernel's own: a dedicated uid per
//! project, a 0700 data directory owned by it, rlimits it cannot raise, and a pathname unix socket
//! for the control plane. Reviewed by ADVERSARY against F003/F007; the notes below record *why*
//! each step is the way it is, because every one of them is load-bearing and none of it is obvious
//! from the code alone.
//!
//! What this backend deliberately never does:
//!   * **No TCP.** On a shared kernel every loopback port is reachable by every other tenant, so a
//!     per-project port would undo the whole exercise. The engine listens on a unix socket only.
//!   * **No abstract sockets.** The abstract namespace ignores filesystem permissions entirely —
//!     any uid can connect. Only pathname sockets, inside a 0700 directory owned by the project.
//!   * **No secrets on argv.** `/proc/<pid>/cmdline` is world-readable, so the engine secret and
//!     vault key travel by environment (same-uid readable only) and never as arguments.

use super::{Sandbox, Secrets, Status};
use crate::host::config::Config;
use crate::host::store::Store;
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use uuid::Uuid;

/// How long a `stop()` gives the engine's own SIGTERM handler before SIGKILL.
///
/// The §4b spawn contract now gives the engine up to ~25s to shut down cleanly on its own (a 2s
/// HTTP drain, up to 20s waiting for turns already running, then a 3s SIGTERM grace for its
/// agents) before it stops on its own initiative — a shorter timeout here would SIGKILL an engine
/// that was already finishing exactly the drain this contract asks for, mid-write to sqlite
/// (review round 2, finding 2).
const ENGINE_STOP_GRACE_SECS: u64 = 30;

pub struct ProcessSandbox {
    cfg: Config,
    store: Arc<Store>,
    /// Where to look for running processes. Always `/proc` in production; a test points it at a
    /// fixture so the reaper can be proven to actually kill without being aimed at the real
    /// process table.
    proc_root: PathBuf,
    /// Live children, so stop/status act on the process we actually started rather than on a pid
    /// we read back from somewhere and hoped was still ours.
    children: Mutex<HashMap<Uuid, tokio::process::Child>>,
    /// How long `stop()` gives the engine's own SIGTERM handler before SIGKILL. Always
    /// `ENGINE_STOP_GRACE_SECS` in production; a test shrinks it so proving the SIGKILL fallback
    /// actually fires doesn't mean waiting out a 30s production budget.
    stop_grace_secs: u64,
}

impl ProcessSandbox {
    pub fn new(cfg: Config, store: Arc<Store>) -> Self {
        Self {
            cfg,
            store,
            proc_root: PathBuf::from("/proc"),
            children: Mutex::new(HashMap::new()),
            stop_grace_secs: ENGINE_STOP_GRACE_SECS,
        }
    }

    /// Aim the leftover sweep at a different process table. Tests only.
    #[cfg(test)]
    fn with_proc_root(mut self, root: PathBuf) -> Self {
        self.proc_root = root;
        self
    }

    /// Shrink the SIGKILL grace `stop()` gives an unresponsive engine. Tests only.
    #[cfg(test)]
    fn with_stop_grace_secs(mut self, secs: u64) -> Self {
        self.stop_grace_secs = secs;
        self
    }

    /// Kill anything still running under this project's uids before its engine starts.
    ///
    /// An engine that is SIGKILLed — or that exits without reaping — leaves its harness children
    /// reparented to init and running. The supervisor that owned them is gone, so nothing stops
    /// them and nothing knows they exist; the next start would give that agent node a second
    /// process, which is exactly what §3c #13 forbids, and the orphan burns a Claude process on a
    /// shared host until someone notices.
    ///
    /// This is narrow on purpose. It runs only here, immediately before spawning the engine, at
    /// which point nothing of ours is supposed to be alive at these uids; it only ever touches the
    /// project's own allocated range, which is unique to it and never recycled; and `sweep_range`
    /// refuses uid 0 outright. The real fix belongs in the engine's shutdown path — this is the
    /// backstop for when that path does not get to run.
    /// On linux the start and destroy paths use [`Self::end_block`] instead, which signals as
    /// each uid of the block and never by pid.
    #[cfg(any(test, not(target_os = "linux")))]
    async fn reap_leftovers(&self, id: &Uuid, uid_base: u32) -> Result<()> {
        let range = uid_base..uid_base.saturating_add(self.cfg.uid_stride);
        let leftovers = leftover_pids(&self.proc_root, &range)?;
        if leftovers.is_empty() {
            return Ok(());
        }

        // SIGTERM first, always. One of these may be a live engine we simply lost the handle to
        // (the host restarted; children are spawned with kill_on_drop(false) precisely so a host
        // crash does not take every tenant down with it). That engine is owed its documented
        // shutdown: flush sqlite, stop its own children. SIGKILL here would skip all of it and
        // strand the very children we are trying not to leave behind.
        for pid in &leftovers {
            tracing::warn!(project = %id, pid, "asking a process left by a previous engine to exit");
            unsafe { libc::kill(*pid, libc::SIGTERM) };
        }

        let deadline = Instant::now() + Duration::from_secs(self.cfg.reap_grace_secs);
        while Instant::now() < deadline {
            if leftover_pids(&self.proc_root, &range)?.is_empty() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // Whatever is still there ignored SIGTERM or was never going to handle it. It cannot be
        // supervised — we hold no handle to it — so leaving it would mean a second process for
        // this project's nodes the moment the new engine starts. Rescanned until nothing is left,
        // because one that forks leaves a child that no earlier scan saw.
        let deadline =
            Instant::now() + Duration::from_secs(self.cfg.reap_grace_secs) + Duration::from_secs(1);
        loop {
            let alive = leftover_pids(&self.proc_root, &range)?;
            if alive.is_empty() {
                return Ok(());
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "{} processes left by a previous engine survived SIGKILL; not starting beside them",
                alive.len()
            );
            for pid in alive {
                tracing::warn!(project = %id, pid, "killing a process that outlived its engine");
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[cfg(target_os = "linux")]
    async fn end_block(&self, base: u32) -> Result<()> {
        let (proc_root, stride) = (self.proc_root.clone(), self.cfg.uid_stride);
        let grace = Duration::from_secs(self.cfg.reap_grace_secs);
        tokio::task::spawn_blocking(move || {
            crate::host::as_uid::end_block(&proc_root, base, stride, grace)
        })
        .await?
    }

    #[cfg(not(target_os = "linux"))]
    async fn end_block(&self, base: u32) -> Result<()> {
        self.reap_leftovers(&Uuid::nil(), base).await
    }

    /// The complete environment of an engine child. `env_clear` plus this list is the whole of it:
    /// the engine inherits nothing from the host process, so a secret the host holds for some other
    /// project can never reach it.
    fn engine_env(
        &self,
        id: &Uuid,
        secrets: &Secrets,
        socket: &Path,
        uid: u32,
    ) -> Vec<(&'static str, String)> {
        let mut env = vec![
            ("WHEEL_ROLE", "engine".to_string()),
            ("WHEEL_PROJECT_ID", id.to_string()),
            ("WHEEL_ENGINE_SECRET", secrets.engine_secret.clone()),
            ("WHEEL_VAULT_KEY", secrets.vault_key.clone()),
            // wow-agent-brief task 4 / docs/proposals/wheeld-first-class-cloud-api-key-policy.md:
            // fail-secure per project, computed by wheel-host itself — never a value a project's
            // own owner can influence.
            (
                "WHEEL_HARNESS_AUTH",
                self.cfg.harness_auth_for(id).to_string(),
            ),
            ("WHEEL_DATA_DIR", self.project_dir(id).display().to_string()),
            ("WHEEL_LISTEN", format!("unix://{}", socket.display())),
            (
                crate::supervisor::ENV_HOST_SCRATCH,
                self.scratch_dir(uid).display().to_string(),
            ),
            ("WHEEL_LOG", "json".to_string()),
            (wheel_kernel::config::ENV_UID_BASE, uid.to_string()),
            (
                wheel_kernel::config::ENV_UID_STRIDE,
                self.cfg.uid_stride.to_string(),
            ),
            ("TMPDIR", self.tmp_dir(id).display().to_string()),
            ("HOME", self.project_dir(id).display().to_string()),
            ("PATH", "/usr/local/bin:/usr/bin:/bin".to_string()),
        ];
        env.extend(self.cfg.engine_disk_env.iter().cloned());
        if let Some(value) = self.cfg.script_exec.env_value() {
            env.push((crate::config::ENV_SCRIPT_EXEC, value.to_string()));
        }
        env
    }

    /// `wheel-engine` with its whole environment, dropped to `uid` (the block base) under the
    /// block's seccomp filter and rlimits as it starts.
    fn engine_command(
        &self,
        id: &Uuid,
        secrets: &Secrets,
        socket: &Path,
        uid: u32,
    ) -> Result<tokio::process::Command> {
        let limits = Rlimits::from(&self.cfg);
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let filter = crate::host::seccomp::block_filter(uid).map_err(anyhow::Error::msg)?;
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        let gid = uid;
        let mut cmd = tokio::process::Command::new("wheel-engine");
        cmd.env_clear().kill_on_drop(false);
        for (k, v) in self.engine_env(id, secrets, socket, uid) {
            cmd.env(k, v);
        }
        restore_tenant_umask(&mut cmd);
        // SAFETY: the closure runs in the child after fork and before exec, and calls only
        // async-signal-safe syscalls.
        unsafe {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            cmd.pre_exec(move || become_engine(uid, &limits, &filter));
            #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
            cmd.pre_exec(move || drop_privileges(uid, gid, &limits));
        }
        Ok(cmd)
    }

    #[cfg(target_os = "linux")]
    fn block<'a>(
        &'a self,
        data: &'a Path,
        scratch: &'a Path,
        label: &'a str,
        uid: u32,
    ) -> crate::host::prepare::Block<'a> {
        crate::host::prepare::Block {
            data,
            scratch,
            proc_root: &self.proc_root,
            base: uid,
            stride: self.cfg.uid_stride,
            label,
        }
    }

    /// The one-time uid split migration ([`crate::host::prepare::Block::migrate_if_needed`]).
    #[cfg(target_os = "linux")]
    async fn migrate_if_needed(
        &self,
        id: &Uuid,
        secrets: &Secrets,
        uid: u32,
        how: super::Start,
    ) -> Result<()> {
        let (data, scratch, label) = (self.project_dir(id), self.scratch_dir(uid), id.to_string());
        let recorded = self.store.uid_split(id).await?;
        let explicit = how == super::Start::Asked;
        // Root's own record in host.db, never the in-dir file: the data dir is the engine's, and
        // it could unlink even a root-owned file there to reset the back-off (sdk on U4).
        let prior = self.migrate_backoff(id).await?;
        let store = &self.store;
        let persist = |r: Option<crate::host::prepare::backoff::Record>| async move {
            let json = r.map(|r| serde_json::to_string(&r)).transpose()?;
            store.set_migrate_backoff(id, json.as_deref()).await
        };
        // In host.db for the reason the back-off is: the engine could delete an in-dir one.
        let snapshot = match store.migrate_snapshot(id).await? {
            None => None,
            Some(text) => Some(
                serde_json::from_str(&text)
                    .context("reading the pre-migration snapshot in host.db")?,
            ),
        };
        let keep = |s: Option<crate::host::prepare::snapshot::Snapshot>| async move {
            let json = s.map(|s| serde_json::to_string(&s)).transpose()?;
            store.set_migrate_snapshot(id, json.as_deref()).await
        };
        let records = crate::host::prepare::Records {
            prior,
            persist,
            snapshot,
            keep,
        };
        self.block(&data, &scratch, &label, uid)
            .migrate_with_backoff(recorded, explicit, records, |check| {
                self.run_migrate_uids(id, secrets, uid, check)
            })
            .await
    }

    #[cfg(target_os = "linux")]
    async fn migrate_backoff(
        &self,
        id: &Uuid,
    ) -> Result<Option<crate::host::prepare::backoff::Record>> {
        match self.store.migrate_backoff(id).await? {
            None => Ok(None),
            Some(text) => Ok(Some(
                serde_json::from_str(&text).context("reading the migration back-off in host.db")?,
            )),
        }
    }

    /// Frees the slots of deleted nodes ([`crate::host::prepare::Block::recycle_retired`]).
    #[cfg(target_os = "linux")]
    fn recycle_retired(&self, id: &Uuid, uid: u32) -> Result<()> {
        let (data, scratch, label) = (self.project_dir(id), self.scratch_dir(uid), id.to_string());
        self.block(&data, &scratch, &label, uid).recycle_retired()
    }

    #[cfg(not(target_os = "linux"))]
    fn recycle_retired(&self, _: &Uuid, _: u32) -> Result<()> {
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    async fn migrate_if_needed(
        &self,
        _: &Uuid,
        _: &Secrets,
        _: u32,
        _: super::Start,
    ) -> Result<()> {
        Ok(())
    }

    /// The release preflight (plan U4): `--migrate-uids --check`, read-only, for every project
    /// whose data dir is still before the split, while everything runs. Projects already split,
    /// never started, or without a database have nothing to check and are not listed.
    #[cfg(target_os = "linux")]
    pub async fn migrate_check_all(&self) -> Result<Vec<(Uuid, Result<()>)>> {
        let mut out = Vec::new();
        for id in self.store.all_ids().await? {
            let Some(rec) = self.store.get(&id).await? else {
                continue;
            };
            let Some(uid) = rec.uid_base else {
                continue;
            };
            let data = self.project_dir(&id);
            if self.store.uid_split(&id).await?
                || crate::host::migrate::is_marked(&data)?
                || std::fs::symlink_metadata(data.join("wheel.db")).is_err()
            {
                continue;
            }
            let secrets = Secrets {
                engine_secret: rec.engine_secret,
                vault_key: crate::host::vault_key::canonical_or_passthrough(&rec.vault_key),
            };
            out.push((id, self.run_migrate_uids(&id, &secrets, uid, true).await));
        }
        Ok(out)
    }

    /// The engine, once, with `--migrate-uids`: it checkpoints its database, writes the manifest
    /// into `engine-tmp/` and exits. With `check`, `--migrate-uids --check`: read-only, it only
    /// says whether the board can be placed, and its report is the error if not.
    #[cfg(target_os = "linux")]
    async fn run_migrate_uids(
        &self,
        id: &Uuid,
        secrets: &Secrets,
        uid: u32,
        check: bool,
    ) -> Result<()> {
        let socket = self.socket_path(id);
        let mut cmd = self.engine_command(id, secrets, &socket, uid)?;
        cmd.arg("--migrate-uids");
        if check {
            cmd.arg("--check");
        }
        let limit = crate::host::config::migrate_timeout()?;
        let out = run_bounded(cmd, limit, check).await?;
        crate::host::prepare::migrate_outcome(out.status, &out.stderr, check)
    }

    pub fn project_dir(&self, id: &Uuid) -> PathBuf {
        PathBuf::from(&self.cfg.data_dir)
            .join("projects")
            .join(id.to_string())
    }

    /// The engine's private TMPDIR, inside the project's own tree and closed to its agents.
    ///
    /// A shared /tmp is a cross-tenant channel: predictable names, and on many systems readable
    /// metadata. `tmp/` holds the nodes' scratch, which the agent group may create in, so the
    /// engine keeps its own.
    pub fn tmp_dir(&self, id: &Uuid) -> PathBuf {
        self.project_dir(id).join(crate::host::layout::ENGINE_TMP)
    }

    /// Named for the project's base uid, which is short and is never given to another project.
    pub fn scratch_dir(&self, uid: u32) -> PathBuf {
        PathBuf::from(&self.cfg.scratch_dir).join(uid.to_string())
    }

    pub fn run_dir(&self, id: &Uuid) -> PathBuf {
        PathBuf::from(&self.cfg.run_dir).join(id.to_string())
    }

    pub fn socket_path(&self, id: &Uuid) -> PathBuf {
        self.run_dir(id).join("engine.sock")
    }

    /// This project's base uid. A new one has been used by nothing yet, so whatever sits under
    /// its scratch and socket names was left by someone else and is cleared. The data directory
    /// is not touched: after a lost `host.db` that is the tenant's work.
    async fn uid_for(&self, id: &Uuid) -> Result<u32> {
        let clear = |uid| {
            // Normally nothing: a block is never handed out twice. After a lost host.db it can
            // be, and what still runs in it is ended by uid before root deletes anything
            // (sdk on 394a7d2f; plan D-1).
            #[cfg(target_os = "linux")]
            crate::host::blocking(|| {
                crate::host::as_uid::end_block(
                    &self.proc_root,
                    uid,
                    self.cfg.uid_stride,
                    Duration::from_secs(self.cfg.reap_grace_secs),
                )
            })
            .with_context(|| format!("ending what still runs in the new uid block {uid}"))?;
            for dir in [self.scratch_dir(uid), self.run_dir(id)] {
                crate::host::migrate::remove_held(
                    &dir,
                    &self.proc_root,
                    &[(uid, self.cfg.uid_stride)],
                )
                .with_context(|| format!("clearing {}", dir.display()))?;
            }
            Ok(())
        };
        let base = self
            .store
            .allocate_uid_after(id, self.cfg.uid_range_start, self.cfg.uid_stride, clear)
            .await?;
        anyhow::ensure!(
            base >= self.cfg.uid_range_start
                && (base - self.cfg.uid_range_start).is_multiple_of(self.cfg.uid_stride),
            "uid {base} is not the start of a block of {} from {}",
            self.cfg.uid_stride,
            self.cfg.uid_range_start
        );
        Ok(base)
    }
}

/// Create a directory owned by `uid` with the given mode.
///
/// The host does this *before* dropping privileges, and the engine never chowns anything: a child
/// that can change ownership can hand its files to another uid.
#[cfg(unix)]
fn make_owned_dir(path: &std::path::Path, uid: u32, gid: u32, mode: u32) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if let Some(parent) = path.parent() {
        crate::host::create_passable(parent)?;
    }
    // Born with its mode, so it is never open in between; set again for a directory that exists.
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(mode)
        .create(path)
        .with_context(|| format!("creating {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("setting mode on {}", path.display()))?;

    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
        .context("path contained an interior nul")?;
    // SAFETY: `c` is a valid nul-terminated path for the duration of the call.
    let rc = unsafe { libc::chown(c.as_ptr(), uid, gid) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        // Say what is actually wrong. Without root there is no way to give a directory to another
        // uid, so this backend cannot isolate anything — and quietly proceeding would leave every
        // project's data owned by the host user while looking like it had worked.
        if err.kind() == std::io::ErrorKind::PermissionDenied {
            bail!(
                "cannot chown {} to {uid}:{gid}: the process backend must run as root \
                 (it drops privileges per child); running unprivileged would leave every \
                 project's data owned by the host user",
                path.display()
            );
        }
        return Err(err).with_context(|| format!("chown {} to {uid}:{gid}", path.display()));
    }
    Ok(())
}

/// What a spawned engine, and so every agent under it, creates files with. The host's own tighter
/// umask stays the host's: one project's agents share a uid, so a tighter one gains them nothing.
const TENANT_UMASK: u32 = 0o022;

fn restore_tenant_umask(cmd: &mut tokio::process::Command) {
    #[cfg(unix)]
    // SAFETY: the closure runs between fork and exec and makes one async-signal-safe call.
    unsafe {
        cmd.pre_exec(|| {
            libc::umask(TENANT_UMASK as libc::mode_t);
            Ok(())
        });
    }
}

/// Make the scratch parent, or take over the one already there if it is `owner`'s.
///
/// It sits in a shared `/tmp`, so anyone may have got there first. Creation is not what proves it
/// ours; the look afterwards is, and `/tmp`'s sticky bit keeps it that way.
#[cfg(unix)]
pub(crate) fn prepare_scratch_parent(path: &std::path::Path, owner: u32) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    // Passable all the way down: under the host's umask a new parent would otherwise shut the
    // engines out.
    crate::host::create_passable(path)?;
    let found = std::fs::symlink_metadata(path)
        .with_context(|| format!("inspecting {}", path.display()))?;
    anyhow::ensure!(
        found.is_dir() && found.uid() == owner,
        "refusing to start: {} is not a directory owned by uid {owner}, so a tenant may have made \
         it; remove it",
        path.display()
    );
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o711))
        .with_context(|| format!("restricting {}", path.display()))
}

/// The engine for the block at `base`: the uid drop that keeps ambient SETUID/SETGID
/// ([`crate::host::engine_drop`]), then rlimits, then the seccomp filter that confines those two
/// capabilities to the block. The filter goes last so nothing after it needs a
/// syscall it refuses.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn become_engine(base: u32, limits: &Rlimits, filter: &[libc::sock_filter]) -> std::io::Result<()> {
    crate::host::engine_drop::become_engine(base)?;
    set_rlimits(limits)?;
    crate::host::seccomp::install(filter)
}

#[cfg(unix)]
fn set_rlimits(limits: &Rlimits) -> std::io::Result<()> {
    for (resource, value) in limits.as_pairs() {
        let lim = libc::rlimit {
            rlim_cur: value,
            rlim_max: value,
        };
        // SAFETY: a plain syscall on a stack value.
        if unsafe { libc::setrlimit(resource as _, &lim) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(all(unix, not(all(target_os = "linux", target_arch = "x86_64"))))]
fn drop_privileges(uid: u32, gid: u32, limits: &Rlimits) -> std::io::Result<()> {
    // SAFETY: called in the child between fork and exec. Only async-signal-safe syscalls here —
    // no allocation, no locks.
    unsafe {
        if libc::setgroups(0, std::ptr::null()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::setgid(gid) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::setuid(uid) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // Belt and braces: if the uid did not actually change, exec'ing would run the engine as
        // the host. Refuse rather than continue.
        if libc::getuid() != uid || libc::geteuid() != uid {
            return Err(std::io::Error::other("uid did not drop"));
        }

        #[cfg(target_os = "linux")]
        {
            // PR_SET_NO_NEW_PRIVS = 38
            if libc::prctl(38, 1, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    set_rlimits(limits)
}

/// Per-child resource ceilings, tuned for sandboxes that compile code.
///
/// Agents developing Wheel run `cargo` and `pnpm` inside these sandboxes, and a build is the most
/// demanding thing that will ever run here. Limits sized for a web service quietly kill it, so the
/// defaults below deliberately favour "the build completes" over "the ceiling is tight", and every
/// one is overridable.
///
/// Two limits are off by default, for reasons specific to builds:
///
/// * **`RLIMIT_AS` (address space).** This is the classic build killer. It caps *virtual* address
///   space, not resident memory, and rustc reserves far more than it commits — thread stacks,
///   allocator arenas, mmapped crate metadata. A value that looks generous still fails as an
///   allocation error deep inside a dependency, which is close to undiagnosable. Real memory
///   containment belongs to the machine's cgroup, which counts what is actually used.
/// * **`RLIMIT_CPU`.** It is cumulative CPU seconds for the life of the process, not a rate. A
///   long-lived engine doing builds for days would eventually be SIGKILLed for no reason anyone
///   could connect to the cause.
#[derive(Clone, Copy)]
pub struct Rlimits {
    /// Processes/threads — the fork-bomb ceiling. Must still allow `cargo -j N` plus rustc's own
    /// threads.
    pub nproc: u64,
    /// Address space. `None` leaves it unlimited; see above.
    pub address_space: Option<u64>,
    /// Largest single file the tenant may create.
    pub fsize: u64,
    /// Open file descriptors. Builds open a lot of them.
    pub nofile: u64,
    /// Cumulative CPU seconds. `None` leaves it unlimited; see above.
    pub cpu: Option<u64>,
}

impl Rlimits {
    #[cfg(unix)]
    /// Returns `(resource, value)` pairs with the resource as `u32`.
    ///
    /// The type is not incidental: glibc declares `setrlimit(__rlimit_resource_t, ...)` where that
    /// is a `c_uint`, while macOS declares `setrlimit(c_int, ...)`. Typing these as `c_int` builds
    /// on a mac and fails to compile on Linux — which is exactly how this shipped a host image
    /// with no host binary in it.
    ///
    /// `as _` rather than a named type on purpose: naming either one is wrong on the other
    /// platform, and naming the *right* one is a no-op cast that clippy's `unnecessary_cast`
    /// rejects — which is how this failed the Linux gate after the type error was fixed.
    /// Inference picks correctly on both.
    fn as_pairs(&self) -> Vec<(u32, libc::rlim_t)> {
        // No core dumps: a core of the engine or a node holds its secrets (adversary note).
        let mut v = vec![
            (libc::RLIMIT_CORE as _, 0),
            (libc::RLIMIT_NPROC as _, self.nproc),
            (libc::RLIMIT_FSIZE as _, self.fsize),
            (libc::RLIMIT_NOFILE as _, self.nofile),
        ];
        if let Some(bytes) = self.address_space {
            v.push((libc::RLIMIT_AS as _, bytes));
        }
        if let Some(secs) = self.cpu {
            v.push((libc::RLIMIT_CPU as _, secs));
        }
        v
    }
}

impl From<&Config> for Rlimits {
    fn from(cfg: &Config) -> Self {
        Rlimits {
            nproc: cfg.rlimit_nproc,
            address_space: cfg.rlimit_address_space_bytes,
            fsize: cfg.rlimit_fsize_bytes,
            nofile: cfg.rlimit_nofile,
            cpu: cfg.rlimit_cpu_secs,
        }
    }
}

#[async_trait]
impl Sandbox for ProcessSandbox {
    /// Create the project's uid, directories and socket directory. Idempotent.
    async fn provision(&self, id: &Uuid, _secrets: &Secrets) -> Result<()> {
        // A unix socket path has to fit in `sockaddr_un.sun_path`, which is about 104 bytes. Past
        // that, `bind` fails at start with an error that says nothing about the real cause, so
        // check it here where we can name the offending path and the setting that produced it.
        let socket = self.socket_path(id);
        let len = socket.as_os_str().len();
        anyhow::ensure!(
            len < 100,
            "engine socket path is {len} bytes and must stay under 100 \
             (sockaddr_un limit): {} — shorten WHEEL_RUN_DIR",
            socket.display()
        );

        let uid = self.uid_for(id).await?;
        let ids = crate::host::layout::Ids::for_block(uid);
        let data = self.project_dir(id);
        #[cfg(target_os = "linux")]
        if std::fs::symlink_metadata(&data).is_ok()
            && !self.store.uid_split(id).await?
            && !crate::host::migrate::is_marked(&data)?
        {
            // From before the uid split: the next start migrates it, once it has stopped
            // everything the project runs.
            return Ok(());
        }

        crate::host::create_passable(&PathBuf::from(&self.cfg.data_dir).join("projects"))?;
        crate::host::layout::ensure(&data, ids)?;
        #[cfg(target_os = "linux")]
        {
            // Every start, before the engine (adversary B2).
            crate::host::migrate::check_engine_files(&data, ids.engine_uid)?;
            if !crate::host::migrate::is_marked(&data)? {
                let fd = crate::host::migrate::open_dir(&data)?;
                crate::host::migrate::write_marker(
                    std::os::fd::AsFd::as_fd(&fd),
                    &mut crate::host::migrate::Kernel,
                )?;
            }
            self.store.mark_uid_split(id).await?;
        }
        // 0700 and engine-only: the control socket inside is the engine's alone (070 criterion 8).
        make_owned_dir(&self.run_dir(id), ids.engine_uid, ids.engine_gid, 0o700)?;
        // SAFETY: geteuid takes no arguments and cannot fail.
        prepare_scratch_parent(self.cfg.scratch_dir.as_ref(), unsafe { libc::geteuid() })?;
        crate::host::layout::ensure_scratch(&self.scratch_dir(uid), ids)?;
        Ok(())
    }

    async fn start(&self, id: &Uuid, secrets: &Secrets) -> Result<()> {
        self.start_as(id, secrets, super::Start::Reconcile).await
    }

    async fn start_as(&self, id: &Uuid, secrets: &Secrets, how: super::Start) -> Result<()> {
        {
            // Idempotent: a second start while running returns the existing process rather than
            // spawning a rival supervisor for the same project.
            let children = self.children.lock().await;
            if children.contains_key(id) {
                return Ok(());
            }
        }

        let uid = self.uid_for(id).await?;
        let gid = uid;
        if let Some(reason) =
            crate::host::kernel::start_refusal(&self.proc_root.join("sys/fs/protected_hardlinks"))
        {
            bail!("refusing to start: {reason}");
        }
        #[cfg(target_os = "linux")]
        if let Some(why) = crate::host::migrate::scratch_reset_refusal(uid) {
            bail!("{why}");
        }
        // Leftovers first: nothing of an earlier run may be alive while the layout is checked.
        self.end_block(uid).await?;
        self.migrate_if_needed(id, secrets, uid, how).await?;
        self.provision(id, secrets).await?;
        crate::host::blocking(|| self.recycle_retired(id, uid))?;

        let socket = self.socket_path(id);
        // A stale socket from an unclean shutdown would make bind fail.
        let _ = std::fs::remove_file(&socket);
        let mut cmd = self.engine_command(id, secrets, &socket, uid)?;

        // Record the uid we are dropping to. This is the line that proves per-project isolation is
        // actually happening in an environment where nobody can attach a shell — without it, the
        // only evidence is that nothing has gone wrong yet.
        tracing::info!(
            project = %id,
            uid,
            gid,
            socket = %socket.display(),
            "spawning engine under its own uid"
        );
        let child = cmd.spawn().context("spawning wheel-engine")?;
        self.children.lock().await.insert(*id, child);

        // Readiness is the engine answering on its socket, not merely a process existing: a child
        // that died on startup would otherwise be reported as running.
        let deadline = Instant::now() + Duration::from_secs(self.cfg.start_timeout_secs);
        while Instant::now() < deadline {
            if healthz_over_socket(&socket).await {
                return Ok(());
            }
            if let Some(child) = self.children.lock().await.get_mut(id) {
                if let Ok(Some(status)) = child.try_wait() {
                    bail!("engine exited during startup with {status}");
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        self.stop(id).await.ok();
        bail!(
            "engine did not answer on its socket within {}s",
            self.cfg.start_timeout_secs
        )
    }

    async fn stop(&self, id: &Uuid) -> Result<()> {
        let Some(mut child) = self.children.lock().await.remove(id) else {
            return Ok(()); // already stopped; stop must converge
        };
        // SIGTERM first: the engine's contract is a clean shutdown within `stop_grace_secs`
        // (agents drained and stopped, sqlite flushed). Killing outright would risk a torn
        // database, or a replayed turn (review round 2, finding 2 — SIGKILLing an engine that is
        // still inside its own drain is exactly the mid-turn kill the shutdown redesign exists to
        // avoid).
        #[cfg(unix)]
        if let Some(pid) = child.id() {
            // SAFETY: pid came from a child we spawned.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
        }

        let graceful =
            tokio::time::timeout(Duration::from_secs(self.stop_grace_secs), child.wait()).await;
        if graceful.is_err() {
            tracing::warn!(project = %id, "engine ignored SIGTERM; killing");
            let _ = child.kill().await;
        }
        let _ = std::fs::remove_file(self.socket_path(id));
        Ok(())
    }

    async fn restart(&self, id: &Uuid, secrets: &Secrets) -> Result<()> {
        self.restart_as(id, secrets, super::Start::Reconcile).await
    }

    async fn restart_as(&self, id: &Uuid, secrets: &Secrets, how: super::Start) -> Result<()> {
        self.stop(id).await?;
        self.start_as(id, secrets, how).await
    }

    async fn destroy(&self, id: &Uuid) -> Result<()> {
        self.stop(id).await?;
        // rm in a child, never a walk by the host, and it follows no link (adversary M2): a
        // tenant can neither aim this elsewhere nor take the host down with a deep tree. Each
        // tree is set aside in root's own 0700 dir first, and goes only once nothing of the
        // block is alive (sdk d8a824f7).
        let base = self.store.get(id).await?.and_then(|r| r.uid_base);
        let blocks: Vec<(u32, u32)> = base.map(|b| (b, self.cfg.uid_stride)).into_iter().collect();
        // `stop` ends only the engine. A node process that outlived it (setsid, or an engine
        // killed before it signalled its children) would still be writing the tree root deletes
        // (adversary D-1): the whole block is ended first, and if anything survives nothing goes.
        // By uid, never by pid: a pid from /proc may be another tenant's by the time it is
        // signalled (sdk's D-1 ruling on adversary 46942fff).
        if let Some(uid) = base {
            let ended = self.end_block(uid).await;
            if let Err(e) = &ended {
                tracing::error!(project = %id, uid_base = uid, error = %e, "uid block still alive; its dirs are kept");
            }
            ended.with_context(|| {
                format!(
                    "not deleting the project's dirs while its uid block {uid} is alive; \
                     remove them by hand once it is not"
                )
            })?;
        }
        if let Some(uid) = base {
            let scratch = self.scratch_dir(uid);
            crate::host::migrate::remove_held(&scratch, &self.proc_root, &blocks)
                .with_context(|| format!("removing {}", scratch.display()))?;
        }
        // The uid allocation deliberately survives in the store: see `Store::allocate_uid`, a
        // recycled uid would inherit any file this project left behind.
        for dir in [self.project_dir(id), self.run_dir(id)] {
            if let Err(e) = crate::host::migrate::remove_held(&dir, &self.proc_root, &blocks) {
                tracing::error!(project = %id, path = %dir.display(), error = %e, "could not remove it");
            }
        }
        Ok(())
    }

    async fn status(&self, id: &Uuid) -> Result<Status> {
        let mut children = self.children.lock().await;
        let Some(child) = children.get_mut(id) else {
            return Ok(Status::Stopped);
        };
        match child.try_wait() {
            Ok(Some(_)) => {
                children.remove(id);
                Ok(Status::Stopped)
            }
            Ok(None) => Ok(Status::Running),
            Err(_) => Ok(Status::Error),
        }
    }

    #[cfg(target_os = "linux")]
    async fn held_back(&self, id: &Uuid) -> Option<String> {
        match self.migrate_backoff(id).await {
            Ok(r) => r.map(|r| r.to_string()),
            Err(e) => Some(format!("{e:#}")),
        }
    }

    fn engine_base(&self, id: &Uuid) -> String {
        // Carries the socket path rather than a host:port. The proxy dials the socket directly;
        // there is no TCP endpoint to address, by design.
        format!("unix://{}", self.socket_path(id).display())
    }
}

/// Probe `/healthz` over the engine's unix socket.
pub(crate) async fn healthz_over_socket(socket: &std::path::Path) -> bool {
    let Ok(stream) = tokio::net::UnixStream::connect(socket).await else {
        return false;
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = stream;
    if stream
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: engine\r\nConnection: close\r\n\r\n")
        .await
        .is_err()
    {
        return false;
    }
    let mut buf = [0u8; 64];
    match stream.read(&mut buf).await {
        Ok(n) if n > 0 => buf[..n].starts_with(b"HTTP/1.1 200"),
        _ => false,
    }
}

/// Pids under `proc_root` whose real uid falls inside `range` and that can still run.
///
/// Split out from the killing so the selection rule is testable without privileges and without a
/// real /proc: this is the function that decides what dies, so it is the one that must be pinned.
/// uid 0 is never in range — a project uid range starting at 0 would mean root, and killing root
/// processes is never what we want, whatever the config says.
/// A `/proc` that cannot be listed is an error, never "nothing is running" (adversary L2).
fn leftover_pids(proc_root: &Path, range: &std::ops::Range<u32>) -> Result<Vec<i32>> {
    if range.is_empty() || range.start == 0 {
        return Ok(Vec::new());
    }
    let me = std::process::id() as i32;
    let entries = std::fs::read_dir(proc_root).with_context(|| {
        format!(
            "cannot list {} to find leftover processes",
            proc_root.display()
        )
    })?;

    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("listing {}", proc_root.display()))?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        if pid == me || pid <= 1 {
            continue;
        }
        let status = entry.path().join("status");
        if let Some(uid) = real_uid(&status)? {
            if range.contains(&uid) && !is_dead(&status) {
                out.push(pid);
            }
        }
    }
    Ok(out)
}

/// Processes running under a uid that has been given out, other than those of a project about to
/// be restored: its start asks its old engine to exit first.
fn stray_pids(
    proc_root: &Path,
    given_out: &std::ops::Range<u32>,
    restoring: &[u32],
    stride: u32,
) -> Result<Vec<i32>> {
    Ok(leftover_pids(proc_root, given_out)?
        .into_iter()
        .filter(|pid| {
            real_uid(&proc_root.join(pid.to_string()).join("status"))
                .ok()
                .flatten()
                .is_some_and(|uid| {
                    !crate::host::uid_floor::is_reserved(uid)
                        && !restoring
                            .iter()
                            .any(|&base| uid >= base && uid - base < stride)
                })
        })
        .collect())
}

/// Kill what no restored project will account for, before any engine starts: after a lost
/// `host.db` nothing else remembers these uids.
pub(crate) async fn kill_strays(cfg: &Config, store: &Store) -> Result<()> {
    let given_out = cfg.uid_range_start..store.watermark(cfg.uid_range_start).await?;
    let mut restoring = Vec::new();
    for rec in store.all_desired_running().await? {
        restoring.extend(store.get(&rec.id).await?.and_then(|r| r.uid_base));
    }
    let proc_root = Path::new("/proc");
    let deadline = Instant::now() + Duration::from_secs(cfg.reap_grace_secs + 1);
    loop {
        let strays = stray_pids(proc_root, &given_out, &restoring, cfg.uid_stride)?;
        if strays.is_empty() {
            return Ok(());
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "{} stray processes survived SIGKILL",
            strays.len()
        );
        for pid in strays {
            tracing::warn!(pid, "killing a process no project accounts for");
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The real uid from a `/proc/<pid>/status` file — field 1 of the `Uid:` line (real, not effective:
/// a process that dropped privileges is still the project's to clean up). `None` only when the
/// process is gone; a status that cannot be read or parsed is an error, never "not this uid"
/// (adversary L2/L11).
fn real_uid(status: &Path) -> Result<Option<u32>> {
    let text = match std::fs::read_to_string(status) {
        Ok(t) => t,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ESRCH) =>
        {
            return Ok(None)
        }
        Err(e) => {
            return Err(anyhow::Error::new(e).context(format!("reading {}", status.display())))
        }
    };
    let uid = text
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|l| l.split_whitespace().next())
        .and_then(|u| u.parse().ok())
        .with_context(|| format!("no real uid in {}", status.display()))?;
    Ok(Some(uid))
}

/// A zombie waiting to be collected: nothing SIGKILL can do to it, and nothing it can do. A leader
/// that exited while its other threads run reads as a zombie too, so the thread count is checked.
fn is_dead(status: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(status) else {
        return false;
    };
    let field = |name| {
        text.lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| v.split_whitespace().next())
    };
    field("State:") == Some("Z") && field("Threads:") == Some("1")
}

/// `cmd` (the migration) in its own process group, at most `limit`. Past it the whole group is
/// killed, so no copy the engine started outlives it, and the error is `migration_timeout`.
#[cfg(target_os = "linux")]
async fn run_bounded(
    mut cmd: tokio::process::Command,
    limit: Duration,
    check: bool,
) -> Result<std::process::Output> {
    cmd.process_group(0)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = cmd
        .spawn()
        .context("spawning wheel-engine --migrate-uids")?;
    let pgid = child
        .id()
        .context("the migration exited before it could be watched")?;
    let wait = child.wait_with_output();
    tokio::pin!(wait);
    tokio::select! {
        out = &mut wait => out.context("waiting for wheel-engine --migrate-uids"),
        () = tokio::time::sleep(limit) => {
            // SAFETY: the group this call made. It still has a member until the wait below
            // completes (the leader, or a child holding the output pipes open), so its id
            // cannot belong to anyone else.
            unsafe { libc::killpg(pgid as libc::pid_t, libc::SIGKILL) };
            let _ = wait.await;
            Err(crate::host::prepare::migration_timed_out(limit, check))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A fake slow migrator: it starts a "copy" of its own and never finishes. The host kills the
    /// whole group at the timeout and says `migration_timeout`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_slow_migration_is_killed_with_its_group_at_its_own_timeout() {
        let dir = std::env::temp_dir().join(format!("wheel-mig-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pidfile = dir.join("copier");
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.args([
            "-c",
            &format!("sleep 60 & echo $! > {}; sleep 60", pidfile.display()),
        ]);
        let started = Instant::now();
        let err = run_bounded(cmd, Duration::from_secs(1), true)
            .await
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(20));
        let text = format!("{err:#}");
        assert!(
            text.contains("migration_timeout") && text.contains("--check"),
            "{text}"
        );
        let copier: libc::pid_t = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let mut gone = false;
        for _ in 0..200 {
            // SAFETY: signal 0 only checks for existence.
            if unsafe { libc::kill(copier, 0) } != 0 {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(gone, "the migration's own child outlived the timeout");

        let mut quick = tokio::process::Command::new("/bin/sh");
        quick.args(["-c", "echo report >&2; exit 3"]);
        let out = run_bounded(quick, Duration::from_secs(10), true)
            .await
            .unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), "report");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Review round 2, finding 2: the engine's own shutdown sequence can legitimately take close
    /// to 25s (a 2s HTTP drain, up to 20s for turns in flight, a 3s SIGTERM grace for its agents),
    /// so a SIGKILL budget shorter than that would cut off exactly the drain the redesign asks the
    /// engine to do.
    ///
    /// A prior version of this test asserted only on the `ENGINE_STOP_GRACE_SECS` constant, which
    /// stayed green even after a reviewer reverted the call site in `stop()` to a shorter hardcoded
    /// timeout — the constant was still correct, it just was not the number `stop()` used. This
    /// pins the production default that `stop()` actually reads.
    #[test]
    fn production_defaults_to_the_full_engine_shutdown_grace() {
        let dir = tempdir();
        let sb = sandbox_in(&dir);
        assert!(
            sb.stop_grace_secs >= 30,
            "ProcessSandbox::new must default stop_grace_secs to ENGINE_STOP_GRACE_SECS (>= 30s), \
             got {}",
            sb.stop_grace_secs
        );
    }

    /// The behavioural half of the same fix: drives the real `stop()` against a real child that
    /// ignores SIGTERM, so a future edit that makes `stop()` stop reading `stop_grace_secs` (the
    /// same class of regression review round 2 found) turns this red, not just a constant check.
    #[tokio::test]
    async fn stop_gives_an_unresponsive_engine_its_configured_grace_before_killing_it() {
        let dir = tempdir();
        let sb = sandbox_in(&dir).with_stop_grace_secs(1);
        let id = Uuid::new_v4();

        // A disposition already set to ignore (as opposed to a handler function) survives execve,
        // so `exec`ing into `sleep` keeps the same pid truly ignoring SIGTERM — the way a wedged
        // engine might.
        let child = tokio::process::Command::new("sh")
            .args(["-c", "trap '' TERM; exec sleep 30"])
            .spawn()
            .expect("spawn a stubborn child");
        let pid = child.id().expect("child pid") as libc::pid_t;
        sb.children.lock().await.insert(id, child);
        // Give the shell time to install the trap before stop() sends SIGTERM: sending it too
        // early would hit the shell's default (terminating) disposition and race the assertion.
        tokio::time::sleep(Duration::from_millis(200)).await;

        let started = Instant::now();
        sb.stop(&id).await.expect("stop");
        let elapsed = started.elapsed();

        assert!(
            elapsed >= Duration::from_secs(1),
            "stop killed the engine before its configured grace period elapsed: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(10),
            "stop should kill promptly once the grace period elapses, took {elapsed:?}"
        );
        // SAFETY: signal 0 sends nothing and only probes whether the pid still exists.
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            -1,
            "the unresponsive engine should have been killed once its grace period elapsed"
        );
    }

    /// Serve one HTTP response on a unix socket, then close.
    async fn socket_answering(path: std::path::PathBuf, response: &'static str) {
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
            }
        });
    }

    /// Short on purpose: a unix socket path must fit in `sun_path`, which is 104 bytes on macOS
    /// and 108 on Linux. The system temp directory plus a full uuid overruns it, and the failure
    /// is an opaque "path must be shorter than SUN_LEN" from bind rather than anything about the
    /// test. `/tmp` and eight hex characters leave plenty of room.
    fn sock(name: &str) -> std::path::PathBuf {
        let id = Uuid::new_v4().simple().to_string();
        std::path::PathBuf::from(format!(
            "/tmp/wh-{}-{}.sock",
            &name[..2.min(name.len())],
            &id[..8]
        ))
    }

    /// A unique data directory for one test. Deliberately not cleaned up: it holds an empty
    /// sqlite file, and a directory left behind is easier to inspect than one raced away.
    fn tempdir() -> PathBuf {
        let p = std::env::temp_dir().join(format!("wheel-host-test-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn sandbox_in(dir: &std::path::Path) -> ProcessSandbox {
        let cfg = Config::for_tests(&dir.display().to_string());
        let store = Arc::new(Store::open(&dir.join("host.db").display().to_string()).unwrap());
        ProcessSandbox::new(cfg, store)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn what_was_left_under_a_new_projects_names_is_cleared_once() {
        let dir = tempdir();
        let sb = sandbox_in(&dir);
        let id = Uuid::new_v4();
        sb.store.upsert(&id, "s", "k").await.unwrap();
        let outside = dir.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("kept"), "").unwrap();
        let start = sb.cfg.uid_range_start;
        let next = sb.store.watermark(start).await.unwrap();
        let planted = sb.scratch_dir(next);
        std::fs::create_dir_all(planted.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&planted).unwrap();
        std::os::unix::fs::symlink(&outside, planted.join("link")).unwrap();

        sb.uid_for(&id).await.unwrap();
        assert!(!planted.exists());
        assert!(outside.join("kept").exists(), "the link was followed");

        std::fs::create_dir_all(&planted).unwrap();
        sb.uid_for(&id).await.unwrap();
        assert!(planted.exists(), "a project's own scratch was wiped");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A project dir from before the uid split is left for its next start, which stops the
    /// project and migrates it; provision must neither refuse it nor change it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn provision_leaves_a_pre_split_dir_for_the_start_to_migrate() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir();
        let mut cfg = Config::for_tests(&dir.display().to_string());
        // A short socket dir: the test TMPDIR alone can pass the sockaddr_un limit.
        let run = std::path::PathBuf::from(format!(
            "/tmp/wr-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        cfg.run_dir = run.display().to_string();
        let store = Arc::new(Store::open(&dir.join("host.db").display().to_string()).unwrap());
        let sb = ProcessSandbox::new(cfg, store);
        let id = Uuid::new_v4();
        sb.store.upsert(&id, "s", "k").await.unwrap();
        let creds = sb.project_dir(&id).join("creds");
        std::fs::create_dir_all(&creds).unwrap();
        std::fs::set_permissions(&creds, std::fs::Permissions::from_mode(0o700)).unwrap();
        let secrets = Secrets {
            engine_secret: "s".into(),
            vault_key: "k".into(),
        };
        sb.provision(&id, &secrets).await.unwrap();
        assert_eq!(
            std::fs::metadata(&creds).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        assert!(!crate::host::migrate::is_marked(&sb.project_dir(&id)).unwrap());
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&run).ok();
    }

    /// Every start of a split project checks the engine's database files on the process backend
    /// too, not only in the docker entry: a second link to wheel.db refuses before any engine runs
    /// (adversary B2, item 1 on ef07aaa7).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn provision_refuses_a_split_project_whose_database_has_a_second_link() {
        use std::os::unix::fs::PermissionsExt;
        if crate::host::skip_unless_root() {
            return;
        }
        let dir = tempdir();
        let mut cfg = Config::for_tests(&dir.display().to_string());
        let run = std::path::PathBuf::from(format!(
            "/tmp/wr-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        cfg.run_dir = run.display().to_string();
        let store = Arc::new(Store::open(&dir.join("host.db").display().to_string()).unwrap());
        let sb = ProcessSandbox::new(cfg, store);
        let id = Uuid::new_v4();
        sb.store.upsert(&id, "s", "k").await.unwrap();
        let base = sb.uid_for(&id).await.unwrap();
        sb.store.mark_uid_split(&id).await.unwrap();
        let data = sb.project_dir(&id);
        std::fs::create_dir_all(&data).unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o711)).unwrap();
        let db = data.join("wheel.db");
        std::fs::write(&db, "x").unwrap();
        std::os::unix::fs::chown(&db, Some(base), Some(base)).unwrap();
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o600)).unwrap();
        let secrets = Secrets {
            engine_secret: "s".into(),
            vault_key: "k".into(),
        };
        sb.provision(&id, &secrets).await.unwrap();
        std::fs::hard_link(&db, data.join("creds").join("planted")).unwrap();
        let e = format!("{:#}", sb.provision(&id, &secrets).await.unwrap_err());
        assert!(e.contains("wheel.db is 2 links"), "{e}");
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&run).ok();
    }

    /// On the process backend the migration back-off is root's record in host.db: the engine
    /// owns the data dir and could unlink an in-dir file to reset it, and that changes nothing
    /// (sdk on U4). Only an explicit start retries.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn deleting_an_in_dir_backoff_file_does_not_lift_a_process_backend_hold() {
        use crate::host::prepare::backoff;
        let dir = tempdir();
        let sb = sandbox_in(&dir);
        let id = Uuid::new_v4();
        sb.store.upsert(&id, "s", "k").await.unwrap();
        let uid = sb.uid_for(&id).await.unwrap();
        let data = sb.project_dir(&id);
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("wheel.db"), "x").unwrap();
        let held = backoff::Record {
            refusals: 1,
            at: u64::MAX / 2,
            code: backoff::WORKSPACE_FAILED.into(),
            reason: format!("{}: ws/a cannot be split", backoff::WORKSPACE_FAILED),
        };
        sb.store
            .set_migrate_backoff(&id, Some(&serde_json::to_string(&held).unwrap()))
            .await
            .unwrap();
        // Whatever the engine does to the data dir: write the file, then delete it.
        backoff::write(&data, &held).unwrap();
        std::fs::remove_file(data.join(backoff::RECORD)).unwrap();

        let secrets = Secrets {
            engine_secret: "s".into(),
            vault_key: "k".into(),
        };
        let e = format!(
            "{:#}",
            sb.migrate_if_needed(&id, &secrets, uid, super::super::Start::Reconcile)
                .await
                .unwrap_err()
        );
        assert!(e.contains(backoff::WORKSPACE_FAILED), "{e}");
        assert!(sb
            .held_back(&id)
            .await
            .unwrap()
            .contains(backoff::WORKSPACE_FAILED));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The layout the supervisor puts under the directory this names, `tmp/<12 hex>`, and a
    /// tool's socket name still have to fit in a socket path.
    #[test]
    fn a_socket_in_an_agents_tmpdir_fits_under_the_pinned_root() {
        let dir = tempdir();
        let mut sb = sandbox_in(&dir);
        sb.cfg.scratch_dir = crate::host::config::SCRATCH_ROOT.into();

        let socket = sb
            .scratch_dir(u32::MAX)
            .join("tmp")
            .join("0123456789ab")
            .join("s".repeat(40));

        let len = socket.as_os_str().len();
        assert!(len <= 107, "a socket path of {len} bytes does not fit");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_project_directory_is_private_whether_it_is_new_or_was_left_open() {
        use std::os::unix::fs::PermissionsExt;
        let mode_of = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        // SAFETY: neither call takes arguments or can fail.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let root = tempdir();

        let fresh = root.join("projects").join("fresh");
        make_owned_dir(&fresh, uid, gid, 0o700).unwrap();
        assert_eq!(mode_of(&fresh), 0o700);
        assert_eq!(mode_of(&root.join("projects")), 0o711);

        let left_open = root.join("projects").join("left-open");
        std::fs::create_dir_all(&left_open).unwrap();
        std::fs::set_permissions(&left_open, std::fs::Permissions::from_mode(0o755)).unwrap();
        make_owned_dir(&left_open, uid, gid, 0o700).unwrap();
        assert_eq!(mode_of(&left_open), 0o700);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_spawned_engine_does_not_inherit_the_hosts_umask() {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "umask"]);
        // SAFETY: one async-signal-safe call, standing in for the host's umask in this child only.
        unsafe {
            cmd.pre_exec(|| {
                libc::umask(0o077);
                Ok(())
            });
        }
        restore_tenant_umask(&mut cmd);
        let out = cmd.output().await.unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "0022");
    }

    #[cfg(unix)]
    #[test]
    fn a_scratch_parent_someone_else_made_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid takes no arguments and cannot fail.
        let me = unsafe { libc::geteuid() };
        let root = tempdir();
        let mode_of = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;

        let parent = root.join("lib").join("scratch");
        prepare_scratch_parent(&parent, me).expect("created");
        assert_eq!(mode_of(&root.join("lib")), 0o711, "a new parent");
        assert_eq!(mode_of(&parent), 0o711);
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o777)).unwrap();
        prepare_scratch_parent(&parent, me).expect("ours, so closed");
        assert_eq!(mode_of(&parent), 0o711);

        // The same directory, to a host running as somebody else.
        let error = prepare_scratch_parent(&parent, me + 1).unwrap_err();
        assert!(error.to_string().contains("tenant"), "{error}");

        let link = root.join("link");
        std::os::unix::fs::symlink(&parent, &link).unwrap();
        assert!(prepare_scratch_parent(&link, me).is_err(), "a symlink");
    }

    /// The names are short because they are uids, so two projects cannot arrive at one. A
    /// directory already there under a project's name but owned by someone else is still refused:
    /// see `layout::tests::anything_that_differs_is_refused_and_left_as_it_was`.
    #[tokio::test]
    async fn no_two_projects_share_a_scratch_name_even_when_their_ids_start_alike() {
        let dir = tempdir();
        let sb = sandbox_in(&dir);
        let ids = [
            Uuid::from_u128(0x0123_4567_0000_0000_0000_0000_0000_0001),
            Uuid::from_u128(0x0123_4567_0000_0000_0000_0000_0000_0002),
        ];
        let mut names = Vec::new();
        for id in ids {
            sb.store.upsert(&id, "s", "v").await.unwrap();
            names.push(sb.scratch_dir(sb.uid_for(&id).await.unwrap()));
        }
        assert_ne!(names[0], names[1]);
    }

    #[tokio::test]
    async fn the_engine_is_told_its_scratch_dir_and_destroy_takes_it_away() {
        let dir = tempdir();
        let sb = sandbox_in(&dir);
        let id = Uuid::new_v4();
        let secrets = Secrets {
            engine_secret: "engine-secret-at-least-16-chars".into(),
            vault_key: "dmF1bHQta2V5".into(),
        };
        sb.store.upsert(&id, "s", "v").await.unwrap();
        let uid = sb.uid_for(&id).await.unwrap();
        let env = sb.engine_env(&id, &secrets, std::path::Path::new("/run/x.sock"), uid);
        let told = env
            .iter()
            .find(|(k, _)| *k == crate::supervisor::ENV_HOST_SCRATCH)
            .map(|(_, v)| v.clone());
        assert_eq!(told, Some(sb.scratch_dir(uid).display().to_string()));

        std::fs::create_dir_all(sb.scratch_dir(uid).join("cargo-target")).unwrap();
        sb.destroy(&id).await.expect("destroy");
        assert!(!sb.scratch_dir(uid).exists());
    }

    /// The bug this pins: the vault key reached the host and stopped there, so every vault write in
    /// production failed with "this engine started without WHEEL_VAULT_KEY". The spawn env is the
    /// contract between host and engine, and nothing else asserts its contents.
    #[test]
    fn the_engine_child_is_given_the_project_vault_key() {
        let dir = tempdir();
        let sb = sandbox_in(&dir);
        let id = Uuid::new_v4();
        let secrets = Secrets {
            engine_secret: "engine-secret-value".into(),
            vault_key: "dmF1bHQta2V5LTMyLWJ5dGVzLWV4YWN0bHkhIQ==".into(),
        };
        let env: HashMap<_, _> = sb
            .engine_env(
                &id,
                &secrets,
                std::path::Path::new("/run/wheel/x.sock"),
                20_000,
            )
            .into_iter()
            .collect();

        assert_eq!(
            env.get("WHEEL_VAULT_KEY").map(String::as_str),
            Some(secrets.vault_key.as_str())
        );
        assert_eq!(
            env.get("WHEEL_ENGINE_SECRET").map(String::as_str),
            Some(secrets.engine_secret.as_str())
        );
        assert_eq!(
            env.get("WHEEL_PROJECT_ID").map(String::as_str),
            Some(id.to_string().as_str())
        );
        assert_eq!(
            env.get("WHEEL_LISTEN").map(String::as_str),
            Some("unix:///run/wheel/x.sock")
        );
        assert_eq!(env.get("WHEEL_ROLE").map(String::as_str), Some("engine"));
    }

    /// `env_clear` plus an explicit list is the whole environment. Asserting the exact key set means
    /// a future edit that lets something else through — a host-wide secret, an inherited token — has
    /// to change this test on purpose rather than by omission.
    #[test]
    fn the_engine_child_inherits_nothing_beyond_the_explicit_list() {
        let dir = tempdir();
        let sb = sandbox_in(&dir);
        let secrets = Secrets {
            engine_secret: "s".into(),
            vault_key: "k".into(),
        };
        let mut keys: Vec<_> = sb
            .engine_env(
                &Uuid::new_v4(),
                &secrets,
                std::path::Path::new("/run/x.sock"),
                20_000,
            )
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "HOME",
                "PATH",
                "TMPDIR",
                "WHEEL_DATA_DIR",
                "WHEEL_ENGINE_SECRET",
                "WHEEL_HARNESS_AUTH",
                "WHEEL_LISTEN",
                "WHEEL_LOG",
                "WHEEL_PROJECT_ID",
                "WHEEL_ROLE",
                "WHEEL_SCRATCH_DIR",
                wheel_kernel::config::ENV_UID_BASE,
                wheel_kernel::config::ENV_UID_STRIDE,
                "WHEEL_VAULT_KEY",
            ]
        );
    }

    /// The engine learns its uid block from the host and refuses to start without one on this
    /// backend. `WHEEL_ISOLATION` is only for tests and manual runs, so the host never sets it.
    #[test]
    fn the_engine_is_told_its_uid_block_and_never_that_it_may_share_a_uid() {
        let dir = tempdir();
        let sb = sandbox_in(&dir);
        let secrets = Secrets {
            engine_secret: "s".into(),
            vault_key: "k".into(),
        };
        let env: std::collections::HashMap<_, _> = sb
            .engine_env(
                &Uuid::new_v4(),
                &secrets,
                std::path::Path::new("/run/x.sock"),
                20_128,
            )
            .into_iter()
            .collect();
        assert!(!env.contains_key("WHEEL_SANDBOX_BACKEND"));
        assert_eq!(env[wheel_kernel::config::ENV_UID_BASE], "20128");
        assert_eq!(env[wheel_kernel::config::ENV_UID_STRIDE], "64");
        assert!(!env.contains_key("WHEEL_ISOLATION"));
        // The docker entry's marker lets an engine listen on TCP under a block; never here.
        assert!(!env.contains_key("WHEEL_ENGINE_ENTRY"));
    }

    /// The operator's engine disk limits reach the engine as set (plan "Disk").
    #[test]
    fn the_engine_gets_the_operators_disk_limits() {
        let dir = tempdir();
        let mut sb = sandbox_in(&dir);
        sb.cfg.engine_disk_env = vec![("WHEEL_SCRATCH_NODE_CAP_BYTES", "4096".to_string())];
        let secrets = Secrets {
            engine_secret: "s".into(),
            vault_key: "k".into(),
        };
        let env: std::collections::HashMap<_, _> = sb
            .engine_env(
                &Uuid::new_v4(),
                &secrets,
                std::path::Path::new("/run/x.sock"),
                20_128,
            )
            .into_iter()
            .collect();
        assert_eq!(env["WHEEL_SCRATCH_NODE_CAP_BYTES"], "4096");
        assert!(!env.contains_key("WHEEL_SCRATCH_PROJECT_CAP_BYTES"));
    }

    #[test]
    fn the_engine_child_gets_the_operators_script_mode_only_when_one_is_set() {
        use crate::config::ScriptExec;
        let dir = tempdir();
        for (mode, want) in [
            (ScriptExec::Off, None),
            (ScriptExec::Isolated, Some("1")),
            (ScriptExec::Trusted, Some("trusted")),
        ] {
            let mut cfg = Config::for_tests(&dir.display().to_string());
            cfg.script_exec = mode;
            let store = Arc::new(Store::open(&dir.join("host.db").display().to_string()).unwrap());
            let secrets = Secrets {
                engine_secret: "s".into(),
                vault_key: "k".into(),
            };
            let env: std::collections::HashMap<_, _> = ProcessSandbox::new(cfg, store)
                .engine_env(
                    &Uuid::new_v4(),
                    &secrets,
                    std::path::Path::new("/run/x.sock"),
                    20_000,
                )
                .into_iter()
                .collect();
            assert_eq!(env.get("WHEEL_SCRIPT_EXEC").map(String::as_str), want);
        }
    }

    /// `WHEEL_HARNESS_AUTH_OAUTH_PROJECTS` (wow-agent-brief task 4): the value that actually reaches
    /// the child is `harness_auth_for`'s, not a fixed constant — an allowlisted project gets
    /// `oauth-token`, everything else (including an empty allowlist) gets the fail-secure default.
    #[test]
    fn the_engine_child_gets_the_allowlist_derived_harness_auth_value() {
        let dir = tempdir();
        let mut cfg = Config::for_tests(&dir.display().to_string());
        let allowed = Uuid::new_v4();
        let other = Uuid::new_v4();
        cfg.oauth_allowed_projects = vec![allowed];
        let store = Arc::new(Store::open(&dir.join("host.db").display().to_string()).unwrap());
        let sb = ProcessSandbox::new(cfg, store);
        let secrets = Secrets {
            engine_secret: "s".into(),
            vault_key: "k".into(),
        };

        let allowed_env: std::collections::HashMap<_, _> = sb
            .engine_env(
                &allowed,
                &secrets,
                std::path::Path::new("/run/x.sock"),
                20_000,
            )
            .into_iter()
            .collect();
        assert_eq!(
            allowed_env.get("WHEEL_HARNESS_AUTH").map(String::as_str),
            Some("oauth-token")
        );

        let other_env: std::collections::HashMap<_, _> = sb
            .engine_env(
                &other,
                &secrets,
                std::path::Path::new("/run/x.sock"),
                20_000,
            )
            .into_iter()
            .collect();
        assert_eq!(
            other_env.get("WHEEL_HARNESS_AUTH").map(String::as_str),
            Some("api-key-only")
        );
    }

    /// A fake /proc: one directory per pid, each with a `status` file shaped like the real one.
    fn fake_proc(entries: &[(&str, &str)]) -> PathBuf {
        let root = tempdir();
        std::fs::create_dir_all(root.join("sys/fs")).unwrap();
        std::fs::write(root.join("sys/fs/protected_hardlinks"), "1\n").unwrap();
        for (name, status) in entries {
            let d = root.join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("status"), status).unwrap();
        }
        root
    }

    #[test]
    fn only_processes_no_restored_project_accounts_for_are_strays() {
        let entries: Vec<(&str, String)> = [
            ("101", 19_999),
            ("102", 20_000),
            ("103", 20_064),
            ("104", 20_127),
            ("105", 20_128),
            ("106", 65_534),
        ]
        .into_iter()
        .map(|(pid, uid)| (pid, status_for(uid)))
        .collect();
        let entries: Vec<(&str, &str)> = entries.iter().map(|(p, s)| (*p, s.as_str())).collect();
        let proc = fake_proc(&entries);

        let mut strays = stray_pids(&proc, &(20_000..70_000), &[20_064], 64).unwrap();
        strays.sort_unstable();

        assert_eq!(strays, vec![102, 105]);
        std::fs::remove_dir_all(&proc).ok();
    }

    fn status_for(uid: u32) -> String {
        format!("Name:\tclaude\nState:\tS (sleeping)\nPPid:\t1\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n")
    }

    #[test]
    fn only_processes_inside_the_projects_own_uid_range_are_selected() {
        let proc = fake_proc(&[
            ("100", &status_for(20_000)),
            ("101", &status_for(20_063)),
            ("102", &status_for(20_064)),
            ("103", &status_for(19_999)),
            ("104", &status_for(0)),
        ]);
        let mut pids = leftover_pids(&proc, &(20_000..20_064)).unwrap();
        pids.sort_unstable();
        assert_eq!(
            pids,
            vec![100, 101],
            "the range is half-open and excludes root"
        );
    }

    /// A project uid range that reached 0 would mean "kill root's processes". Whatever the config
    /// says, that is never the intent, so the rule refuses before it reads anything.
    #[test]
    fn a_range_that_would_include_root_selects_nothing() {
        let proc = fake_proc(&[("100", &status_for(0)), ("101", &status_for(1))]);
        assert!(leftover_pids(&proc, &(0..64)).unwrap().is_empty());
    }

    #[test]
    fn an_empty_range_selects_nothing() {
        let proc = fake_proc(&[("100", &status_for(20_000))]);
        assert!(leftover_pids(&proc, &(20_000..20_000)).unwrap().is_empty());
    }

    #[test]
    fn init_and_the_host_itself_are_never_selected() {
        let me = std::process::id();
        let proc = fake_proc(&[
            ("1", &status_for(20_000)),
            (&me.to_string(), &status_for(20_000)),
            ("4242", &status_for(20_000)),
        ]);
        assert_eq!(leftover_pids(&proc, &(20_000..20_064)).unwrap(), vec![4242]);
    }

    /// A process that is gone is skipped; a status that is there but has no real uid is never
    /// guessed to be someone else's: it refuses (adversary L11).
    #[test]
    fn a_gone_process_is_skipped_and_a_malformed_status_refuses() {
        let proc = fake_proc(&[
            ("kthreadd", &status_for(20_000)),
            ("103", &status_for(20_001)),
        ]);
        std::fs::create_dir(proc.join("104")).unwrap();
        assert_eq!(leftover_pids(&proc, &(20_000..20_064)).unwrap(), vec![103]);
        for bad in ["Name:\tx\nPPid:\t1\n", "Uid:\tnot-a-number\n", ""] {
            let proc = fake_proc(&[("100", bad), ("103", &status_for(20_001))]);
            assert!(
                leftover_pids(&proc, &(20_000..20_064)).is_err(),
                "{bad:?} was read as some uid"
            );
        }
    }

    #[test]
    fn a_proc_that_cannot_be_listed_refuses_rather_than_reading_as_empty() {
        assert!(leftover_pids(Path::new("/nonexistent-proc"), &(20_000..20_064)).is_err());
    }

    /// The real uid, not the effective one: a child that dropped privileges further is still the
    /// project's to clean up.
    #[test]
    fn the_real_uid_is_what_counts() {
        let root = tempdir();
        std::fs::write(
            root.join("status"),
            "Name:\tx\nUid:\t20005\t20009\t20009\t20009\n",
        )
        .unwrap();
        assert_eq!(real_uid(&root.join("status")).unwrap(), Some(20_005));
        assert_eq!(real_uid(&root.join("absent")).unwrap(), None);
    }

    // Liveness of a child is `wait`, never `kill(pid, 0)`: an exited child we have not reaped is a
    // zombie, and a zombie still answers signal-zero. Checking that way would have made the reaper
    // test pass whether or not anything died.

    /// The reaper, proven against a real process rather than only against its selection rule.
    ///
    /// It ships enabled on the production start path and kills things, so "it compiles and the
    /// filter looks right" is not enough. The fixture confines it to one pid we spawned: the range
    /// is this test's own uid, and the process table it reads lists only our child.
    #[tokio::test]
    async fn a_leftover_process_is_asked_to_exit_and_then_killed() {
        let me = unsafe { libc::getuid() };
        let mut child = tokio::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn a victim");
        let pid = child.id().expect("child pid") as i32;

        let proc = fake_proc(&[(&pid.to_string(), &status_for(me))]);
        let dir = tempdir();
        let mut cfg = Config::for_tests(&dir.display().to_string());
        // The project "owns" exactly this uid, so nothing else can be selected.
        cfg.uid_range_start = me;
        cfg.uid_stride = 1;
        cfg.reap_grace_secs = 1;
        let store = Arc::new(Store::open(&dir.join("host.db").display().to_string()).unwrap());
        let sb = ProcessSandbox::new(cfg, store).with_proc_root(proc.clone());

        assert!(
            child.try_wait().unwrap().is_none(),
            "the victim should be running before the sweep"
        );

        // As /proc does, the table forgets the victim once it has exited and been waited for.
        let waiter = tokio::spawn(async move {
            let exited = child.wait().await.expect("wait");
            std::fs::remove_dir_all(proc.join(pid.to_string())).unwrap();
            exited
        });

        sb.reap_leftovers(&Uuid::new_v4(), me).await.expect("reap");

        let exited = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("a process left behind by a previous engine was never reaped")
            .expect("waiter");
        assert!(
            !exited.success(),
            "the victim should have died by signal, not exited cleanly: {exited:?}"
        );
    }

    /// Adversary D-1: a node process that outlived its engine and will not die keeps every one of
    /// the project's dirs from root's rm.
    #[tokio::test]
    async fn destroy_deletes_nothing_while_a_process_of_the_block_survives() {
        let proc = fake_proc(&[]);
        let base = 3_000_000_000;
        let sb = reaper(proc.clone(), base);
        let id = Uuid::new_v4();
        sb.store.upsert(&id, "s", "k").await.unwrap();
        assert_eq!(sb.uid_for(&id).await.unwrap(), base);
        let (data, scratch) = (sb.project_dir(&id), sb.scratch_dir(base));
        for d in [&data, &scratch] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("x"), "x").unwrap();
        }
        // No such pid exists, so the signals land nowhere and it never leaves the table.
        let ghost = proc.join("2147483000");
        std::fs::create_dir_all(&ghost).unwrap();
        std::fs::write(ghost.join("status"), status_for(base)).unwrap();

        let e = format!("{:#}", sb.destroy(&id).await.unwrap_err());
        assert!(e.contains("not deleting"), "{e}");
        assert!(
            data.join("x").exists() && scratch.join("x").exists(),
            "nothing deleted"
        );
        let left: Vec<_> = std::fs::read_dir(scratch.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(
            !left
                .iter()
                .any(|n| n.to_string_lossy().starts_with(".remove-")),
            "nothing even set aside: {left:?}"
        );
        std::fs::remove_dir_all(&proc).ok();
    }

    /// A node process that outlived its engine is ended by uid before root deletes the
    /// project's dirs, which then go (plan D-1).
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn as_root_destroy_ends_a_lingering_process_of_the_block_then_deletes() {
        if crate::host::skip_unless_root() {
            return;
        }
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        let base = 61_440;
        let sb = reaper(PathBuf::from("/proc"), base);
        let id = Uuid::new_v4();
        sb.store.upsert(&id, "s", "k").await.unwrap();
        assert_eq!(sb.uid_for(&id).await.unwrap(), base);
        let (data, scratch) = (sb.project_dir(&id), sb.scratch_dir(base));
        for d in [&data, &scratch] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("x"), "x").unwrap();
        }
        let mut lingering = std::process::Command::new("sh")
            .args(["-c", "trap '' TERM; exec sleep 30"])
            .uid(base)
            .gid(base)
            .spawn()
            .expect("spawn as the block's uid");
        std::thread::sleep(Duration::from_millis(300));

        sb.destroy(&id).await.expect("destroy");

        assert_eq!(lingering.wait().unwrap().signal(), Some(libc::SIGKILL));
        assert!(!data.exists() && !scratch.exists(), "the dirs went");
    }

    /// Adversary U4-L3: whether a start was asked for travels with the call. An asked-for
    /// start that returns early, before the migration, leaves nothing behind, so the next start
    /// nobody asked for still finds the project held.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_asked_for_start_that_returns_early_leaves_nothing_for_the_next_one() {
        use crate::host::prepare::backoff;
        let dir = tempdir();
        // A /proc without protected_hardlinks: every start is refused before the migration.
        let proc = tempdir();
        let sb = sandbox_in(&dir).with_proc_root(proc.clone());
        let id = Uuid::new_v4();
        sb.store.upsert(&id, "s", "k").await.unwrap();
        let uid = sb.uid_for(&id).await.unwrap();
        let data = sb.project_dir(&id);
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("wheel.db"), "x").unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        // Past the first debounce: an asked-for start would retry it.
        let held = backoff::Record {
            refusals: 1,
            at: now - 2 * backoff::DEBOUNCE_SECS,
            code: backoff::WORKSPACE_FAILED.into(),
            reason: "migration_workspace_failed: ws/a".into(),
        };
        sb.store
            .set_migrate_backoff(&id, Some(&serde_json::to_string(&held).unwrap()))
            .await
            .unwrap();
        let secrets = Secrets {
            engine_secret: "s".into(),
            vault_key: "k".into(),
        };
        let early = sb
            .start_as(&id, &secrets, super::super::Start::Asked)
            .await
            .unwrap_err();
        assert!(
            format!("{early:#}").contains("refusing to start"),
            "{early:#}"
        );

        let e = format!(
            "{:#}",
            sb.migrate_if_needed(&id, &secrets, uid, super::super::Start::Reconcile)
                .await
                .unwrap_err()
        );
        assert!(e.contains(backoff::WORKSPACE_FAILED), "still held: {e}");
        for d in [dir, proc] {
            std::fs::remove_dir_all(&d).ok();
        }
    }

    fn reaper(proc: PathBuf, uid: u32) -> ProcessSandbox {
        let dir = tempdir();
        let mut cfg = Config::for_tests(&dir.display().to_string());
        cfg.uid_range_start = uid;
        cfg.uid_stride = 1;
        cfg.reap_grace_secs = 1;
        let store = Arc::new(Store::open(&dir.join("host.db").display().to_string()).unwrap());
        ProcessSandbox::new(cfg, store).with_proc_root(proc)
    }

    /// A process that forks leaves a child no earlier scan saw. Here the second victim enters the
    /// table only once the first has died, as a child forked during the sweep would.
    #[tokio::test]
    async fn a_process_that_appears_during_the_sweep_is_killed_too() {
        use tokio::io::AsyncBufReadExt;
        let me = unsafe { libc::getuid() };
        let mut first = tokio::process::Command::new("sh")
            .args(["-c", "trap '' TERM; echo ready; exec sleep 30"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn the first victim");
        let mut ready = String::new();
        tokio::io::BufReader::new(first.stdout.take().unwrap())
            .read_line(&mut ready)
            .await
            .unwrap();
        let mut late = tokio::process::Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn the late victim");

        let first_pid = first.id().unwrap().to_string();
        let late_pid = late.id().unwrap().to_string();
        let proc = fake_proc(&[(&first_pid, &status_for(me))]);
        let table = proc.clone();
        let appear = tokio::spawn(async move {
            first.wait().await.unwrap();
            std::fs::create_dir(table.join(&late_pid)).unwrap();
            std::fs::write(table.join(&late_pid).join("status"), status_for(me)).unwrap();
            std::fs::remove_dir_all(table.join(&first_pid)).unwrap();
            let status = late.wait().await.unwrap();
            std::fs::remove_dir_all(table.join(&late_pid)).unwrap();
            status
        });

        reaper(proc, me)
            .reap_leftovers(&Uuid::new_v4(), me)
            .await
            .expect("reap");

        let late = tokio::time::timeout(Duration::from_secs(5), appear)
            .await
            .expect("the process that appeared mid-sweep was left running")
            .unwrap();
        assert!(!late.success(), "{late:?}");
    }

    /// Starting beside a process that will not die is the thing the sweep exists to prevent. The
    /// pid is above any the kernel hands out, so the signals reach nothing.
    #[tokio::test]
    async fn a_process_that_cannot_be_killed_fails_the_sweep() {
        let me = unsafe { libc::getuid() };
        let proc = fake_proc(&[(&(i32::MAX - 1).to_string(), &status_for(me))]);

        let error = reaper(proc, me)
            .reap_leftovers(&Uuid::new_v4(), me)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("survived SIGKILL"), "{error}");
    }

    /// `start` itself, not only the sweep: a second engine must never go up beside a survivor.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn start_fails_and_spawns_nothing_when_a_leftover_survives() {
        // SAFETY: neither call takes arguments or can fail.
        let (me, group) = unsafe { (libc::getuid(), libc::getgid()) };
        // The sweep refuses uid 0, so root picks another; anyone else can only own their own.
        let uid = if me == 0 {
            20_000
        } else {
            assert_eq!(me, group, "needs root, or a user whose uid is its gid");
            me
        };
        let proc = fake_proc(&[(&(i32::MAX - 1).to_string(), &status_for(uid))]);
        let mut sb = reaper(proc, uid);
        // Short enough for a unix socket path wherever TMPDIR is.
        let run = format!("/tmp/wr-{}", &Uuid::new_v4().simple().to_string()[..8]);
        sb.cfg.run_dir = run.clone();
        let id = Uuid::new_v4();
        sb.store.upsert(&id, "s", "v").await.unwrap();
        let secrets = Secrets {
            engine_secret: "engine-secret-at-least-16-chars".into(),
            vault_key: "dmF1bHQta2V5".into(),
        };

        let error = sb.start(&id, &secrets).await.unwrap_err();

        assert!(
            format!("{error:#}").contains("survived SIGKILL"),
            "{error:#}"
        );
        assert!(sb.children.lock().await.is_empty(), "an engine was spawned");
        std::fs::remove_dir_all(run).ok();
    }

    /// Plan criterion 7: without hardlink protection an agent could link the engine's files
    /// into its own tree, so no project starts, and nothing is provisioned or spawned.
    #[tokio::test]
    async fn start_refuses_on_a_kernel_without_hardlink_protection() {
        let proc = fake_proc(&[]);
        std::fs::write(proc.join("sys/fs/protected_hardlinks"), "0\n").unwrap();
        let dir = tempdir();
        let store = Arc::new(Store::open(&dir.join("host.db").display().to_string()).unwrap());
        let sb = ProcessSandbox::new(Config::for_tests(&dir.display().to_string()), store)
            .with_proc_root(proc);
        let id = Uuid::new_v4();
        sb.store.upsert(&id, "s", "v").await.unwrap();
        let secrets = Secrets {
            engine_secret: "engine-secret-at-least-16-chars".into(),
            vault_key: "dmF1bHQta2V5".into(),
        };

        let error = sb.start(&id, &secrets).await.unwrap_err();

        assert!(
            format!("{error:#}").contains("protected_hardlinks_off"),
            "{error:#}"
        );
        assert!(sb.children.lock().await.is_empty(), "an engine was spawned");
        assert!(!sb.project_dir(&id).exists(), "the project was provisioned");
    }

    #[test]
    fn a_zombie_is_not_waited_for_but_a_live_thread_group_is() {
        let range = 20_000..20_001;
        let zombie = "State:\tZ (zombie)\nUid:\t20000\t0\t0\t0\nThreads:\t1\n";
        let leader_gone = "State:\tZ (zombie)\nUid:\t20000\t0\t0\t0\nThreads:\t3\n";
        let proc = fake_proc(&[("41", zombie), ("42", leader_gone)]);

        assert_eq!(leftover_pids(&proc, &range).unwrap(), vec![42]);
    }

    /// The sweep must do nothing when there is nothing to sweep — it runs on every start, including
    /// the first start of a brand-new project.
    #[tokio::test]
    async fn a_sweep_with_nothing_to_reap_is_a_no_op() {
        let dir = tempdir();
        let mut cfg = Config::for_tests(&dir.display().to_string());
        cfg.reap_grace_secs = 1;
        let store = Arc::new(Store::open(&dir.join("host.db").display().to_string()).unwrap());
        let sb = ProcessSandbox::new(cfg, store).with_proc_root(fake_proc(&[]));

        // Chiefly: this must return promptly rather than waiting out the grace period.
        let started = Instant::now();
        sb.reap_leftovers(&Uuid::new_v4(), 20_000)
            .await
            .expect("reap");
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    /// A process outside the project's range is never touched, even when the sweep runs.
    #[tokio::test]
    async fn a_process_outside_the_range_survives_the_sweep() {
        let me = unsafe { libc::getuid() };
        let mut child = tokio::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .expect("spawn a bystander");
        let pid = child.id().expect("child pid") as i32;
        let _ = pid;

        let proc = fake_proc(&[(&pid.to_string(), &status_for(me))]);
        let dir = tempdir();
        let mut cfg = Config::for_tests(&dir.display().to_string());
        // A range that deliberately excludes this process's uid.
        cfg.uid_range_start = me + 1000;
        cfg.uid_stride = 8;
        cfg.reap_grace_secs = 1;
        let store = Arc::new(Store::open(&dir.join("host.db").display().to_string()).unwrap());
        let sb = ProcessSandbox::new(cfg, store).with_proc_root(proc);

        sb.reap_leftovers(&Uuid::new_v4(), me + 1000)
            .await
            .expect("reap");
        assert!(
            child.try_wait().unwrap().is_none(),
            "a bystander outside the uid range was killed"
        );
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    /// Readiness has to mean the engine answered, not merely that a process exists. Reporting a
    /// project `running` because a child was spawned would tell an operator their board is live
    /// while every request to it fails.
    #[tokio::test]
    async fn healthz_is_true_only_for_a_200() {
        let p = sock("ok");
        socket_answering(p.clone(), "HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n").await;
        assert!(healthz_over_socket(&p).await);
    }

    #[tokio::test]
    async fn a_non_200_is_not_ready() {
        // An engine that is up but failing its own health check is not ready, and treating any
        // reply as success would mask exactly the startup faults this probe exists to catch.
        for status in [
            "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\n\r\n",
            "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n",
            "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\n\r\n",
        ] {
            let p = sock("bad");
            socket_answering(p.clone(), status).await;
            assert!(!healthz_over_socket(&p).await, "accepted {status:?}");
        }
    }

    #[tokio::test]
    async fn a_socket_that_is_not_there_is_not_ready() {
        // The ordinary case while an engine is still starting, and the permanent case if it died.
        assert!(!healthz_over_socket(&sock("absent")).await);
    }

    #[tokio::test]
    async fn a_socket_that_says_nothing_is_not_ready() {
        // A listener that accepts and never replies. Without the read actually being checked this
        // would hang or, worse, count as ready.
        let p = sock("silent");
        let listener = tokio::net::UnixListener::bind(&p).unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                // Hold the connection open, say nothing, then drop it.
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                drop(stream);
            }
        });
        assert!(!healthz_over_socket(&p).await);
    }

    #[tokio::test]
    async fn garbage_on_the_socket_is_not_ready() {
        let p = sock("garbage");
        socket_answering(p.clone(), "this is not http at all").await;
        assert!(!healthz_over_socket(&p).await);
    }
}
