// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `wheel-host` — the sandbox supervisor (ARCHITECTURE §4b).
//!
//! Runs on the single engine machine, one instance only. Owns every project's sandbox and is the
//! only process that holds engine secrets at runtime. It has no public domain: the API reaches it
//! over private networking with a bearer secret, and nothing else may.
//!
//! The security posture is blunt on purpose. Anything that can reach this port can control every
//! tenant's sandbox, so the bearer check is the first thing in the stack and applies to every
//! route including the proxies.

#[cfg(target_os = "linux")]
pub mod as_uid;
pub mod auth_limit;
pub mod config;
pub mod disk;
pub mod docker_proxy;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod engine_drop;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod engine_entry;
pub mod kernel;
#[cfg(unix)]
pub mod layout;
#[cfg(target_os = "linux")]
pub mod migrate;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod migrate_check;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod migrate_reset;
#[cfg(target_os = "linux")]
pub mod prepare;
pub mod proxy;
#[cfg(target_os = "linux")]
pub mod recycle;
pub mod sandbox;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod seccomp;
pub mod self_probe;
pub mod store;
mod uid_floor;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod uid_probe;
pub mod vault_key;

use anyhow::Context as _;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, put};
use axum::{Json, Router};
use config::{Backend, Config};
use sandbox::{Sandbox, Secrets, Status};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Clone)]
pub struct HostState {
    pub cfg: Config,
    pub sandbox: Arc<dyn Sandbox>,
    pub store: Arc<store::Store>,
    pub http: reqwest::Client,
    /// Throttles failed bearer attempts per peer (ADVERSARY: :7100 needs a rate limit as well as
    /// a constant-time compare).
    pub auth_limiter: Arc<auth_limit::AuthLimiter>,
    pub ready: Readiness,
}

/// Whether the host will answer for the projects it owns yet.
///
/// The host has to answer the platform's health check within seconds of starting, but it must not
/// serve project routes while it is still working out which sandboxes it owns — a request answered
/// mid-reconcile sees a host that has forgotten them. So liveness is immediate and project routes
/// are 503 until reconcile finishes.
#[derive(Clone)]
pub struct Readiness {
    open: Arc<std::sync::atomic::AtomicBool>,
    /// Projects restored so far, and how many there are to restore.
    ///
    /// Not decoration. While the host is closed, every project route answers the same 503, so a
    /// host working through fourteen sandboxes and a host wedged on the first one are the same
    /// response — and that ambiguity is what made an outage take an afternoon to read. These
    /// numbers move, so "slow" and "stuck" stop looking alike.
    restored: Arc<std::sync::atomic::AtomicUsize>,
    to_restore: Arc<std::sync::atomic::AtomicUsize>,
}

impl Readiness {
    /// For a host whose projects are already accounted for: an embedder that reconciled before
    /// building it, or a test with nothing to reconcile.
    pub fn serving_from_start() -> Self {
        Self::new(true)
    }

    /// For a host that will reconcile behind its own listener, and calls `open` when it has.
    pub fn serving_after_reconcile() -> Self {
        Self::new(false)
    }

    fn new(open: bool) -> Self {
        Self {
            open: Arc::new(std::sync::atomic::AtomicBool::new(open)),
            restored: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            to_restore: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    pub fn open(&self) {
        self.open.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn is_open(&self) -> bool {
        self.open.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How many projects this reconcile has to get through.
    pub fn expect(&self, total: usize) {
        self.to_restore
            .store(total, std::sync::atomic::Ordering::SeqCst);
    }

    /// One more project settled, whether it came up or failed.
    pub fn advanced(&self) {
        self.restored
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// (restored, to restore).
    pub fn progress(&self) -> (usize, usize) {
        (
            self.restored.load(std::sync::atomic::Ordering::SeqCst),
            self.to_restore.load(std::sync::atomic::Ordering::SeqCst),
        )
    }
}

/// Build the sandbox backend named by configuration.
///
/// Kept in the library rather than in `main` so the selection — including the refusal to start on
/// a backend that is not implemented — is testable. Starting with a backend that silently does
/// nothing would look healthy while every project stayed dead.
pub fn build_sandbox(
    cfg: &config::Config,
    store: Arc<store::Store>,
) -> anyhow::Result<Arc<dyn Sandbox>> {
    Ok(match cfg.backend {
        config::Backend::Docker => Arc::new(sandbox::docker::DockerSandbox::connect(cfg.clone())?),
        config::Backend::External => Arc::new(sandbox::external::ExternalSandbox::new(
            cfg.engine_base_url.clone(),
        )),
        // The process backend allocates a uid per project, so it needs the durable store the
        // allocation lives in — a uid derived fresh each boot would move a project's files.
        config::Backend::Process => {
            Arc::new(sandbox::process::ProcessSandbox::new(cfg.clone(), store))
        }
    })
}

/// Everything the host creates from here on is its own until a mode says otherwise. Call before
/// anything is created. Spawned engines are given
/// the usual umask back.
pub fn close_new_files() {
    #[cfg(unix)]
    // SAFETY: `umask` only swaps this process's file-creation mask; it cannot fail.
    unsafe {
        libc::umask(0o077);
    }
}

/// Set the modes of the host's shared directories, existing ones included.
///
/// Each tenant's own tree is beneath them, so their processes must get through, and nothing else in
/// them is theirs: listing `projects` or the run directory names every project on the host.
fn prepare_dirs(cfg: &config::Config) -> anyhow::Result<()> {
    prepare_dirs_with(cfg, chmod)
}

/// How the host sets a mode. A parameter so a test can stand in a filesystem that ignores it.
pub(crate) type Chmod = fn(&std::path::Path, u32) -> std::io::Result<()>;

pub(crate) fn chmod(path: &std::path::Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

fn prepare_dirs_with(cfg: &config::Config, chmod: Chmod) -> anyhow::Result<()> {
    let data = std::path::PathBuf::from(&cfg.data_dir);
    let mut shared = vec![data.clone()];
    if cfg.backend == config::Backend::Process {
        shared.push(data.join("projects"));
        shared.push(cfg.run_dir.clone().into());
    }
    for dir in shared {
        create_passable_with(&dir, chmod)?;
        set_passable(&dir, chmod)?;
        refuse_if_listable(&dir)?;
    }
    if cfg.backend == config::Backend::Process {
        close_tenant_dirs(&data.join("projects"), chmod)?;
        close_tenant_dirs(cfg.run_dir.as_ref(), chmod)?;
    }
    Ok(())
}

/// Every tenant directory already on disk, not only the ones this host goes on to create: an older
/// host may have left one open. Fixed rather than refused, because refusing would keep every
/// project down over a mode the host can safely repair.
fn close_tenant_dirs(parent: &std::path::Path, chmod: Chmod) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let listing = || format!("listing {}", parent.display());
        for entry in std::fs::read_dir(parent).with_context(listing)? {
            let entry = entry.with_context(listing)?;
            // Does not follow a symlink, so one cannot redirect the chmod.
            if !entry.file_type().with_context(listing)?.is_dir() {
                continue;
            }
            let dir = entry.path();
            let mode = entry
                .metadata()
                .with_context(|| format!("inspecting {}", dir.display()))?
                .permissions()
                .mode()
                & 0o777;
            if mode != 0o700 {
                tracing::warn!(
                    dir = %dir.display(),
                    mode = format!("{mode:o}"),
                    "closing a tenant directory left open"
                );
            }
            chmod(&dir, 0o700).with_context(|| format!("restricting {}", dir.display()))?;
            refuse_unless_private(&dir)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn refuse_unless_private(dir: &std::path::Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(dir)
        .with_context(|| format!("inspecting {}", dir.display()))?
        .permissions()
        .mode()
        & 0o777;
    anyhow::ensure!(
        mode == 0o700,
        "refusing to start: {} is mode {mode:o}, not 700",
        dir.display()
    );
    Ok(())
}

/// Create `dir` and any missing parents as passable, leaving those that exist as they are.
pub(crate) fn create_passable(dir: &std::path::Path) -> anyhow::Result<()> {
    create_passable_with(dir, chmod)
}

fn create_passable_with(dir: &std::path::Path, chmod: Chmod) -> anyhow::Result<()> {
    let missing: Vec<_> = dir
        .ancestors()
        .take_while(|p| !p.as_os_str().is_empty() && !p.exists())
        .collect();
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    missing
        .into_iter()
        .try_for_each(|dir| set_passable(dir, chmod))
}

/// Passable but not listable, whatever the umask.
fn set_passable(dir: &std::path::Path, chmod: Chmod) -> anyhow::Result<()> {
    chmod(dir, 0o711).with_context(|| format!("setting mode on {}", dir.display()))
}

/// Refuse to run over a shared directory tenants can list: a filesystem may ignore a chmod.
fn refuse_if_listable(dir: &std::path::Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir)
            .with_context(|| format!("inspecting {}", dir.display()))?
            .permissions()
            .mode()
            & 0o777;
        anyhow::ensure!(
            mode & 0o066 == 0,
            "refusing to start: {} is mode {mode:o}, open beyond the host",
            dir.display()
        );
    }
    Ok(())
}

/// For a test that needs root: `true` (skip) when not root, unless `WHEEL_CI_HAS_ROOT=1` says
/// this run must be root, in which case it panics, so a root CI job can never pass by skipping.
#[cfg(all(test, unix))]
pub(crate) fn skip_unless_root() -> bool {
    // SAFETY: no arguments, cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        return false;
    }
    assert_ne!(
        std::env::var("WHEEL_CI_HAS_ROOT").as_deref(),
        Ok("1"),
        "WHEEL_CI_HAS_ROOT=1 but this test is not running as root"
    );
    eprintln!("skipped: needs root");
    true
}

#[cfg(all(test, unix))]
mod shared_dir_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_file_is_deleted_as_its_block_uid_and_never_for_a_uid_outside_every_block() {
        let bases = [20000, 20064];
        assert_eq!(block_owner(20000, &bases, 64), Some((20000, 20000)));
        assert_eq!(block_owner(20002, &bases, 64), Some((20002, 20001)));
        assert_eq!(block_owner(20061, &bases, 64), Some((20061, 20061)));
        assert_eq!(block_owner(20127, &bases, 64), Some((20127, 20127)));
        assert_eq!(block_owner(20066, &bases, 64), Some((20066, 20065)));
        for outside in [0, 19999, 20128, 65534, u32::MAX] {
            assert_eq!(block_owner(outside, &bases, 64), None, "{outside}");
        }
        assert_eq!(block_owner(20002, &[], 64), None);
    }

    fn mode_of(path: &std::path::Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn set_mode(path: &std::path::Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn the_uid_floor_looks_wherever_a_tenant_can_leave_a_file() {
        let cfg = config::Config::for_tests("/srv/wheel");
        let dirs = project_owned_dirs(&cfg);
        for dir in ["/tmp", "/var/tmp", "/dev/shm", "/srv/wheel/projects"] {
            assert!(dirs.contains(&dir.into()), "{dir} is not floored from");
        }
    }

    #[test]
    fn a_listable_shared_directory_is_refused_and_named() {
        let dir = std::env::temp_dir().join(format!("wheel-host-dirs-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for mode in [0o755, 0o751, 0o715, 0o731] {
            set_mode(&dir, mode);
            let error = refuse_if_listable(&dir).unwrap_err().to_string();
            assert!(error.contains(dir.to_str().unwrap()), "{error}");
        }
        set_mode(&dir, 0o711);
        refuse_if_listable(&dir).unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_tenant_directory_that_is_not_private_is_refused_and_named() {
        let dir = std::env::temp_dir().join(format!("wheel-host-dirs-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for mode in [0o755, 0o711, 0o710, 0o701] {
            set_mode(&dir, mode);
            let error = refuse_unless_private(&dir).unwrap_err().to_string();
            assert!(error.contains(dir.to_str().unwrap()), "{error}");
        }
        set_mode(&dir, 0o700);
        refuse_unless_private(&dir).unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    fn ignored(_: &std::path::Path, _: u32) -> std::io::Result<()> {
        Ok(())
    }

    #[test]
    fn boot_refuses_a_directory_whose_mode_did_not_take() {
        let data = std::env::temp_dir().join(format!("wheel-host-dirs-{}", Uuid::new_v4()));
        let projects = data.join("projects");
        let tenant = projects.join("tenant");
        let run = data.join("run");
        for dir in [&tenant, &run] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let mut cfg = config::Config::for_tests(data.to_str().unwrap());
        cfg.backend = config::Backend::Process;
        cfg.run_dir = run.display().to_string();
        let refusal = || prepare_dirs_with(&cfg, ignored).unwrap_err().to_string();

        for dir in [&data, &projects, &run] {
            set_mode(dir, 0o711);
        }
        set_mode(&tenant, 0o755);
        assert!(refusal().contains("not 700"), "{}", refusal());

        set_mode(&tenant, 0o700);
        set_mode(&projects, 0o755);
        assert!(
            refusal().contains(projects.to_str().unwrap()),
            "{}",
            refusal()
        );
        std::fs::remove_dir_all(&data).ok();
    }

    #[test]
    fn missing_parents_are_created_passable_and_existing_ones_left_alone() {
        let root = std::env::temp_dir().join(format!("wheel-host-dirs-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        set_mode(&root, 0o700);

        create_passable(&root.join("a").join("b")).unwrap();

        assert_eq!(mode_of(&root.join("a")), 0o711);
        assert_eq!(mode_of(&root.join("a").join("b")), 0o711);
        assert_eq!(mode_of(&root), 0o700, "an existing directory was changed");
        std::fs::remove_dir_all(&root).ok();
    }
}

/// Assemble the running state: sandbox backend, durable store, and an http client for the proxy.
pub fn build_state(cfg: config::Config) -> anyhow::Result<HostState> {
    prepare_dirs(&cfg)?;
    let mut store = store::Store::open(&format!("{}/host.db", cfg.data_dir))?;
    if cfg.backend == config::Backend::Process {
        store.floor_uids_from(
            project_owned_dirs(&cfg),
            cfg.uid_range_start..cfg.uid_range_end,
            cfg.uid_stride,
        )?;
    }
    let store = Arc::new(store);
    #[cfg(unix)]
    if cfg.backend == config::Backend::Process {
        // SAFETY: geteuid takes no arguments and cannot fail.
        let host = unsafe { libc::geteuid() };
        sandbox::process::prepare_scratch_parent(cfg.scratch_dir.as_ref(), host)?;
    }
    let sandbox = build_sandbox(&cfg, store.clone())?;
    Ok(HostState {
        cfg,
        sandbox,
        store,
        // Same reasoning as the API's client: this one reaches tenant engines from a network
        // that also holds Postgres, so an upstream redirect must never choose our next hop.
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("building the engine http client")?,
        auth_limiter: std::sync::Arc::new(
            auth_limit::AuthLimiter::new(cfg_auth_failure_budget()).behind(
                wheel_board::client_ip::TrustedProxies::from_env().map_err(anyhow::Error::msg)?,
            ),
        ),
        ready: Readiness::serving_after_reconcile(),
    })
}

/// World-writable directories: a tenant can leave files here that outlive `host.db`.
const SHARED_TEMP_DIRS: [&str; 3] = ["/tmp", "/var/tmp", "/dev/shm"];

/// Where the process backend leaves things owned by a project's uid.
fn project_owned_dirs(cfg: &config::Config) -> Vec<std::path::PathBuf> {
    let mut dirs: Vec<std::path::PathBuf> = vec![
        cfg.scratch_dir.clone().into(),
        std::path::Path::new(&cfg.data_dir).join("projects"),
        cfg.run_dir.clone().into(),
    ];
    dirs.extend(SHARED_TEMP_DIRS.map(std::path::PathBuf::from));
    dirs
}

/// Before any engine starts: end the processes no project accounts for, then remove their
/// scratch.
async fn clear_leftovers(state: &HostState) {
    #[cfg(unix)]
    if state.cfg.backend == config::Backend::Process {
        // Only root can have left processes under project uids, and only root may end them.
        // Anyone else's own uid can sit inside the range.
        // SAFETY: geteuid takes no arguments and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            if let Err(e) = sandbox::process::kill_strays(&state.cfg, &state.store).await {
                tracing::error!(error = ?e, "could not clear processes left under project uids");
            }
            #[cfg(target_os = "linux")]
            {
                // Not knowing who holds what, a quarantine is kept whole.
                let bases = state.store.uid_bases().await.unwrap_or_default();
                reset_scratch_root(
                    std::path::Path::new(&state.cfg.scratch_dir),
                    bases,
                    state.cfg.uid_stride,
                );
            }
        }
        match state.store.uid_bases().await {
            Ok(bases) => uid_floor::sweep_scratch(
                state.cfg.scratch_dir.as_ref(),
                &(state.cfg.uid_range_start..state.cfg.uid_range_end),
                &bases,
                state.cfg.uid_stride,
            ),
            // Not knowing who holds what, nothing is removed.
            Err(e) => tracing::error!(error = ?e, "could not read uids; scratch not swept"),
        }
    }
}

/// The scratch root is the host's own (plan Q2). One left by a tenant before the split is
/// quarantined, never walked by root: what a host block owns in it is deleted as that owner, the
/// rest stays and is named in the log for the operator.
#[cfg(target_os = "linux")]
fn reset_scratch_root(root: &std::path::Path, bases: Vec<u32>, stride: u32) {
    let mut root_ok = true;
    match migrate::reset_scratch_root(root, &mut migrate::Kernel, 0) {
        Ok(None) => {}
        Ok(Some(old)) => tracing::warn!(
            quarantine = %old.display(),
            "quarantined a scratch root the host did not make"
        ),
        Err(e) => {
            root_ok = false;
            tracing::error!(error = ?e, "could not make the scratch root the host's own")
        }
    }
    // A pre-split scratch's holding dir whose delete was cut short is the engine's, not root's:
    // emptied as that engine, then removed (sdk 823bbf99). Any other `.reset-*` stays, named.
    match migrate::engine_resets(root, 0, &bases) {
        Ok((engine, other)) => {
            for name in other {
                tracing::warn!(held = %name, "a .reset-* at the scratch root that is neither root's nor an engine's holding dir; left in place");
            }
            if !engine.is_empty() {
                let root = root.to_path_buf();
                std::thread::spawn(move || {
                    for (hold, base) in engine {
                        if let Err(e) = migrate::remove_engine_reset(&root, &hold, base) {
                            tracing::error!(error = ?e, held = %hold, "could not finish an old scratch's delete");
                        }
                    }
                });
            }
        }
        Err(e) => tracing::error!(error = ?e, "could not list engine holding dirs"),
    }
    // This boot's quarantine and every earlier one's, so none leaks disk (sdk on 98102a3f).
    if let (Some(parent), Some(name)) = (root.parent(), root.file_name().and_then(|n| n.to_str())) {
        match migrate::leftover_quarantines(parent, name, 0) {
            Ok(quarantines) if !quarantines.is_empty() => {
                let parent = parent.to_path_buf();
                std::thread::spawn(move || {
                    for aside in quarantines {
                        clear_quarantine(&parent.join(aside), &bases, stride);
                    }
                });
            }
            Ok(_) => {}
            Err(e) => tracing::error!(error = ?e, "could not list old scratch quarantines"),
        }
    }
    let unfinished = migrate::leftover_resets(root, 0).unwrap_or_default();
    // Unconditionally, every boot: a block may be handed out again after a lost host.db, and
    // no scratch may carry over into it. Removal runs in the background;
    // the holding dir is root's 0700, so nothing a project runs can reach it meanwhile.
    // Fails closed (sdk on dc68c9ea): a scratch that could not be set aside refuses its
    // project's start this boot, and a reset that could not run refuses every start.
    match migrate::reset_project_scratches(root, &mut migrate::Kernel, 0) {
        Ok(reset) if root_ok => {
            migrate::record_scratch_reset(Ok(&reset));
            if let Some(hold) = &reset.hold {
                tracing::info!(held = %hold, "set every project scratch aside; each start makes it anew");
            }
            remove_in_background(
                root,
                reset.hold.into_iter().chain(unfinished).collect(),
                stride,
            );
        }
        Ok(reset) => {
            migrate::record_scratch_reset(Err(()));
            remove_in_background(
                root,
                reset.hold.into_iter().chain(unfinished).collect(),
                stride,
            );
        }
        Err(e) => {
            migrate::record_scratch_reset(Err(()));
            tracing::error!(error = ?e, "could not set project scratch aside; every start is refused this boot");
            // Earlier boots' holding dirs are still removed (adversary nit on d7032d38).
            remove_in_background(root, unfinished, stride);
        }
    }
}

/// Deletes, each as its owner, what a host block owns in a quarantined scratch root, and names
/// what stays (plan M2: root never walks a tree a tenant built).
#[cfg(target_os = "linux")]
pub(crate) fn clear_quarantine(old: &std::path::Path, bases: &[u32], stride: u32) {
    let (Some(parent), Some(aside)) = (old.parent(), old.file_name().and_then(|n| n.to_str()))
    else {
        return;
    };
    let owner_of = |uid: u32| block_owner(uid, bases, stride);
    match migrate::clear_quarantine(parent, aside, &owner_of, &mut migrate::Kernel) {
        Ok(kept) => {
            for (entry, uid) in kept {
                tracing::warn!(
                    quarantine = %old.display(), entry = %entry, uid,
                    "kept in the scratch quarantine: no host block owns it; root's 0700, delete it by hand"
                );
            }
        }
        Err(e) => {
            tracing::error!(error = ?e, quarantine = %old.display(), "could not clear the scratch quarantine; kept whole")
        }
    }
}

/// Runs blocking file work and `rm` children from async code without stalling the runtime's
/// worker: on a multi-thread runtime the worker hands its tasks off first; anywhere else (a
/// current-thread test runtime, or no runtime) it simply runs (adversary L14).
pub(crate) fn blocking<R>(f: impl FnOnce() -> R) -> R {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

/// The uid and gid a delete runs as for a file `uid` owns: the block's engine for its base, the
/// agent group for any other uid of the block; `None` outside every block.
#[cfg(unix)]
pub(crate) fn block_owner(uid: u32, bases: &[u32], stride: u32) -> Option<(u32, u32)> {
    let base = *bases
        .iter()
        .find(|&&b| uid >= b && u64::from(uid) < u64::from(b) + u64::from(stride))?;
    let ids = layout::Ids::for_block(base);
    Some(if uid == base {
        (ids.engine_uid, ids.engine_gid)
    } else if [ids.fetch, ids.vault_credentials, ids.builder].contains(&uid) {
        (uid, uid)
    } else {
        (uid, ids.agent_gid)
    })
}

#[cfg(target_os = "linux")]
fn remove_in_background(root: &std::path::Path, holds: Vec<String>, stride: u32) {
    // Which entries are quiet is decided here, at boot before any project starts (sdk
    // d8a824f7); only the deleting runs in the background.
    let checked: Vec<_> = holds
        .into_iter()
        .filter_map(|hold| {
            match migrate::quiet_reset_entries(root, &hold, std::path::Path::new("/proc"), stride) {
                Ok(quiet) => Some((hold, quiet)),
                Err(e) => {
                    tracing::error!(error = ?e, held = %hold, "could not check old project scratch is unreachable; left in root's 0700 holding dir");
                    None
                }
            }
        })
        .collect();
    if checked.is_empty() {
        return;
    }
    let root = root.to_path_buf();
    std::thread::spawn(move || {
        for (hold, quiet) in checked {
            if let Err(e) = migrate::remove_reset(&root, &hold, &quiet) {
                tracing::error!(error = ?e, held = %hold, "could not remove old project scratch; root's 0700, delete it by hand");
            }
        }
    });
}

/// Restart whatever was running before we went down.
///
/// The host is deliberately a single instance, so nothing else will notice that a project's engine
/// died with us. Without this, a host restart silently stops every tenant's agents.
pub async fn reconcile_on_boot(state: &HostState) {
    clear_leftovers(state).await;
    let wanted = match state.store.all_desired_running().await {
        Ok(w) => w,
        Err(e) => {
            tracing::error!(error = ?e, "could not read desired state; skipping reconcile");
            return;
        }
    };
    let total = wanted.len();
    state.ready.expect(total);
    tracing::info!(count = total, "reconciling projects that were running");
    let began = std::time::Instant::now();

    // Concurrently, and bounded. Serially, each project waits up to start_timeout_secs for its
    // engine to answer, so fourteen of them outlast any platform's health-check window and the host
    // is stopped for being slow — which is how a slow host became indistinguishable from a dead
    // one. Bounded because the other failure is real too: starting fifty engines at once on one
    // machine makes every one of them slow.
    let limit = Arc::new(tokio::sync::Semaphore::new(
        state.cfg.reconcile_concurrency.max(1),
    ));
    let mut tasks = tokio::task::JoinSet::new();
    for rec in wanted {
        let state = state.clone();
        let limit = limit.clone();
        tasks.spawn(async move {
            let _permit = limit.acquire().await;
            restore(&state, rec).await;
            state.ready.advanced();
        });
    }
    while tasks.join_next().await.is_some() {}

    let (restored, _) = state.ready.progress();
    tracing::info!(
        restored,
        of = total,
        elapsed_ms = began.elapsed().as_millis() as u64,
        "reconcile finished"
    );
}

/// Bring one project back, or say why it did not come back.
async fn restore(state: &HostState, rec: store::ProjectRecord) {
    // Rows written before canonicalisation existed still hold an unusable spelling, and boot is
    // the only moment we look at every project. Rewrite them now, so the next restart is clean
    // and the engine we are about to start gets a key it can decode.
    let vault_key = vault_key::canonical_or_passthrough(&rec.vault_key);
    if vault_key != rec.vault_key {
        tracing::info!(project = %rec.id, "rewriting a vault key the engine could not decode");
        if let Err(e) = state
            .store
            .upsert(&rec.id, &rec.engine_secret, &vault_key)
            .await
        {
            tracing::error!(project = %rec.id, error = ?e, "could not persist the corrected vault key");
        }
    }
    let secrets = Secrets {
        engine_secret: rec.engine_secret.clone(),
        vault_key,
    };
    // One project failing to come back must not stop the others.
    if let Err(e) = state.sandbox.start(&rec.id, &secrets).await {
        tracing::error!(project = %rec.id, error = ?e, "reconcile: start failed");
    }
}

/// Bearer check, applied to every route.
///
/// Compared in constant time: a byte-by-byte early-exit comparison leaks the secret's prefix to
/// anyone who can measure response timing across many attempts.
pub async fn require_bearer(State(state): State<HostState>, req: Request, next: Next) -> Response {
    // Peer address, when the server was built with connect info. Absent in unit tests, which
    // exercise the router directly; those fall back to a fixed key so the limiter still applies.
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.ip())
        .unwrap_or(std::net::IpAddr::from([0, 0, 0, 0]));

    let presented = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");

    // A correct bearer always passes, whatever the caller's failure count. The throttle exists to
    // slow guessing; it must never be a lever for locking the real caller out, which is what it
    // becomes if a hostile caller and `wheel-api` can share a client address (a NAT, an edge that
    // is not named in WHEEL_TRUSTED_PROXIES). The price is that past its budget a caller can tell
    // a right guess from a wrong one — acceptable only because the secret is long and random.
    if constant_time_eq(presented.as_bytes(), state.cfg.secret.as_bytes()) {
        return next.run(req).await;
    }

    let client = state.auth_limiter.client(peer, req.headers());
    if !state.auth_limiter.may_attempt(client) {
        tracing::warn!(%client, %peer, "refusing bearer attempt: client is over its failure budget");
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(
                json!({"error": {"code": "rate_limited", "message": "Too many failed attempts."}}),
            ),
        )
            .into_response();
    }
    state.auth_limiter.record_failure(client);
    tracing::warn!(%client, %peer, "rejected host request with bad or missing bearer");
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": {"code": "unauthorized", "message": "Unauthorized."}})),
    )
        .into_response()
}

/// Failed bearer attempts allowed per peer per minute before the host stops answering them.
///
/// Generous by default: the legitimate caller is a single API that authenticates correctly every
/// time, so this budget is only ever consumed by something guessing.
fn cfg_auth_failure_budget() -> u32 {
    std::env::var("HOST_AUTH_FAILURE_BUDGET")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30)
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Unauthenticated liveness, for the platform's health checker.
///
/// A platform health check cannot present the host bearer, so putting the whole router behind
/// `require_bearer` means every check answers 401 and the platform stops the container — which is
/// exactly what happened: the host went down and every project create hung on an unreachable host.
/// This says only that the process is up. Anything that describes the host — backend, project
/// counts — stays behind the bearer on `/host/v1/healthz`.
pub async fn liveness() -> Json<serde_json::Value> {
    Json(json!({ "ok": true }))
}

pub async fn healthz(State(state): State<HostState>) -> Json<serde_json::Value> {
    // Free space is on the health check because the day it mattered, nobody had it: a full volume
    // presented as a sqlite error about shared memory, and the platform's dashboard disagreed with
    // `df` by a factor of thirty. Whoever looks here next gets the number that was missing.
    let (disk_free_mb, disk_used_percent) = match disk::space(&state.cfg.data_dir) {
        Ok(s) => {
            disk::warn_if_filling(&s, state.cfg.disk_floor_mb);
            (Some(s.free_mb()), Some(s.used_percent()))
        }
        Err(e) => {
            tracing::warn!(error = %format_args!("{e:#}"), "could not measure free space");
            (None, None)
        }
    };
    Json(json!({
        "ok": true,
        "sandbox_backend": match state.cfg.backend {
            Backend::Docker => "docker",
            Backend::Process => "process",
            Backend::External => "external",
        },
        "disk_free_mb": disk_free_mb,
        "disk_used_percent": disk_used_percent,
        // Non-null when projects cannot start on this kernel, with the reason.
        "start_refusal": kernel::start_refusal(std::path::Path::new(kernel::PROTECTED_HARDLINKS)),
        // What this platform grants the uid split, probed once at boot (plan S0).
        "uid_split_probe": self_probe::to_json(),
        // Plan G1 option 3: what the split does not yet contain, stated rather than implied.
        "residuals": self_probe::residuals(state.cfg.backend),
    }))
}

#[derive(Deserialize)]
pub struct PutProject {
    engine_secret: String,
    vault_key: String,
}

/// Create-or-update a project's sandbox record. Idempotent, per §4b.
pub async fn put_project(
    State(state): State<HostState>,
    Path(id): Path<Uuid>,
    Json(body): Json<PutProject>,
) -> Response {
    // Canonicalise once, here, and store that. The engine decodes the vault key with the standard
    // base64 alphabet; storing whatever spelling arrived means a host restart reconciles every
    // engine with a key it cannot use, and the API's own fix-up would only reach projects that get
    // started through it again.
    let vault_key = vault_key::canonical_or_passthrough(&body.vault_key);
    if let Err(e) = state
        .store
        .upsert(&id, &body.engine_secret, &vault_key)
        .await
    {
        return internal(e, "storing project record");
    }
    let secrets = Secrets {
        engine_secret: body.engine_secret,
        vault_key,
    };
    match state.sandbox.provision(&id, &secrets).await {
        Ok(()) => (StatusCode::OK, Json(json!({"ok": true}))).into_response(),
        Err(e) => internal(e, "provisioning sandbox"),
    }
}

pub async fn get_project(State(state): State<HostState>, Path(id): Path<Uuid>) -> Response {
    match state.store.get(&id).await {
        Err(e) => internal(e, "reading project record"),
        Ok(None) => (StatusCode::NOT_FOUND, Json(json!({"error": "not_found"}))).into_response(),
        Ok(Some(_)) => match state.sandbox.status(&id).await {
            Ok(status) if status != Status::Running => match state.sandbox.held_back(&id).await {
                Some(why) => (
                    StatusCode::OK,
                    Json(json!({ "status": "error", "last_error": why })),
                )
                    .into_response(),
                None => (StatusCode::OK, Json(json!({ "status": status }))).into_response(),
            },
            Ok(status) => (StatusCode::OK, Json(json!({ "status": status }))).into_response(),
            Err(e) => {
                tracing::warn!(project = %id, error = ?e, "status probe failed");
                (
                    StatusCode::OK,
                    Json(json!({ "status": "error", "last_error": e.to_string() })),
                )
                    .into_response()
            }
        },
    }
}

pub async fn start(State(state): State<HostState>, Path(id): Path<Uuid>) -> Response {
    let Some(rec) = (match state.store.get(&id).await {
        Ok(r) => r,
        Err(e) => return internal(e, "reading project record"),
    }) else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "not_found"}))).into_response();
    };

    // Before anything is spawned: a sandbox started onto a full volume corrupts its own database on
    // the first write, and reports it as an error about shared memory. Refusing names the disk.
    if let Err(e) = disk::check_room(&state.cfg.data_dir, state.cfg.disk_floor_mb) {
        tracing::error!(project = %id, error = %format_args!("{e:#}"), "refusing to start");
        return (
            StatusCode::INSUFFICIENT_STORAGE,
            Json(json!({"status": "error", "last_error": format!("{e:#}")})),
        )
            .into_response();
    }

    let secrets = Secrets {
        engine_secret: rec.engine_secret,
        vault_key: rec.vault_key,
    };
    match state
        .sandbox
        .start_as(&id, &secrets, sandbox::Start::Asked)
        .await
    {
        Ok(()) => {
            // Record intent only after the sandbox is actually up, so a failed start does not make
            // us try to resurrect a broken project on every future boot.
            if let Err(e) = state.store.set_desired_running(&id, true).await {
                tracing::error!(project = %id, error = ?e, "could not persist desired state");
            }
            (StatusCode::OK, Json(json!({"status": "running"}))).into_response()
        }
        Err(e) => {
            tracing::warn!(project = %id, error = ?e, "start failed");
            (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({"status": "error", "last_error": e.to_string()})),
            )
                .into_response()
        }
    }
}

pub async fn stop(State(state): State<HostState>, Path(id): Path<Uuid>) -> Response {
    if let Err(e) = state.store.set_desired_running(&id, false).await {
        return internal(e, "persisting desired state");
    }
    match state.sandbox.stop(&id).await {
        Ok(()) => (StatusCode::OK, Json(json!({"status": "stopped"}))).into_response(),
        Err(e) => internal(e, "stopping sandbox"),
    }
}

pub async fn restart(State(state): State<HostState>, Path(id): Path<Uuid>) -> Response {
    let Some(rec) = (match state.store.get(&id).await {
        Ok(r) => r,
        Err(e) => return internal(e, "reading project record"),
    }) else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "not_found"}))).into_response();
    };
    let secrets = Secrets {
        engine_secret: rec.engine_secret,
        vault_key: rec.vault_key,
    };
    match state
        .sandbox
        .restart_as(&id, &secrets, sandbox::Start::Asked)
        .await
    {
        Ok(()) => (StatusCode::OK, Json(json!({"status": "running"}))).into_response(),
        Err(e) => internal(e, "restarting sandbox"),
    }
}

pub async fn delete_project(State(state): State<HostState>, Path(id): Path<Uuid>) -> Response {
    // Destroy the runtime first: a sandbox whose record we already deleted is one nothing will
    // ever clean up.
    if let Err(e) = state.sandbox.destroy(&id).await {
        return internal(e, "destroying sandbox");
    }
    match state.store.delete(&id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => internal(e, "deleting project record"),
    }
}

/// A 500 in the shape every Wheel service renders errors in.
///
/// The uniform envelope matters here specifically because the API relays this body to the user: a
/// bare `{"error":"internal"}` from one route and `{"error":{"code","message"}}` from the proxy
/// means a client cannot read a host failure without knowing which code path produced it.
///
/// The cause is logged and never returned. Storage and orchestration details are operator
/// information, and `what` is written for an operator reading logs, not for a tenant.
pub fn internal(e: anyhow::Error, what: &str) -> Response {
    tracing::error!(error = %format_args!("{e:#}"), "{what} failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({
            "error": {
                "code": "internal",
                "message": format!("The host could not complete this request while {what}."),
            }
        })),
    )
        .into_response()
}

/// Bind and serve until the process is asked to stop.
///
/// The binary is a wrapper around this, so the boot sequence — reconcile before accepting traffic,
/// connect info for the bearer limiter — has one implementation that tests can drive rather than
/// a second copy in `main` that only ever runs in production.
pub async fn serve(cfg: config::Config) -> anyhow::Result<()> {
    let bind = cfg.bind_addr.clone();
    let state = build_state(cfg)?;

    // Listen first. Reconciling fourteen projects takes longer than the platform's health-check
    // window, and a host that is stopped for failing that check is a host that never reconciles at
    // all. Project routes stay 503 until `ready` flips, so nothing is served from a half-restored
    // view; only liveness answers early, which is all the checker asks.
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    tracing::info!(addr = %bind, "listening");
    self_probe::spawn(state.cfg.backend);

    // One line, at boot, because the day the volume filled nobody had this number: the platform's
    // dashboard said 127 MB of 5 GB while `df` said 100%, and the failure arrived disguised as a
    // sqlite error about shared memory.
    match disk::space(&state.cfg.data_dir) {
        Ok(s) => tracing::info!(
            volume = %state.cfg.data_dir,
            free_mb = s.free_mb(),
            used_percent = s.used_percent(),
            "volume"
        ),
        Err(e) => tracing::warn!(error = %format_args!("{e:#}"), "could not measure free space"),
    }

    let reconciling = state.clone();
    tokio::spawn(async move {
        reconcile_on_boot(&reconciling).await;
        reconciling.ready.open();
        tracing::info!("reconcile complete; project routes are open");
    });

    serve_on(listener, state).await
}

/// Serve an already-bound listener. Split out so a test can bind port 0 and drive the real router.
pub async fn serve_on(listener: tokio::net::TcpListener, state: HostState) -> anyhow::Result<()> {
    // With connect info, so the failed-bearer limiter can key on the peer address rather than
    // throttling every caller together.
    axum::serve(
        listener,
        build_router(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;
    Ok(())
}

/// Refuse project routes until boot reconciliation has finished.
///
/// A 503 with `Retry-After` is the honest answer: the host is up, it does not yet know which
/// sandboxes it owns, and the caller should come back. Answering them anyway would report projects
/// as stopped that are in fact running, and the API would faithfully relay that to the user.
async fn require_ready(
    State(state): State<HostState>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    if state.ready.is_open() {
        return next.run(req).await;
    }
    let (restored, to_restore) = state.ready.progress();
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [("retry-after", "2")],
        Json(json!({
            "error": {
                "code": "starting",
                "message": format!(
                    "The host is still restoring projects from its last run ({restored} of {to_restore})."
                ),
                "restored": restored,
                "to_restore": to_restore,
            }
        })),
    )
        .into_response()
}

/// Assemble the host router. Split out of `main` so tests can drive the real routes — including
/// the bearer middleware — without binding a port or owning a container runtime.
pub fn build_router(state: HostState) -> Router {
    Router::new()
        .route("/host/v1/healthz", get(healthz))
        .route(
            "/host/v1/projects/{id}",
            put(put_project).get(get_project).delete(delete_project),
        )
        .route("/host/v1/projects/{id}/start", axum::routing::post(start))
        .route("/host/v1/projects/{id}/stop", axum::routing::post(stop))
        .route(
            "/host/v1/projects/{id}/restart",
            axum::routing::post(restart),
        )
        .route("/host/v1/projects/{id}/engine/{*rest}", any(proxy::engine))
        .route(
            "/host/v1/projects/{id}/ingress/{*rest}",
            any(proxy::ingress),
        )
        // Ready-gate inside the bearer layer: an unauthenticated caller learns nothing about
        // whether we are still starting, because it never gets past the bearer.
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_ready,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_bearer,
        ))
        // Merged AFTER the layer, so it is the one route the bearer middleware does not cover.
        .merge(Router::new().route("/healthz", get(liveness)))
        .with_state(state)
}
