// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The Wheel engine as a library.
//!
//! One process per project is still the model (§2), but the process does not
//! have to be `wheel-engine`: `wheeld` embeds this to run an engine and a host
//! in one executable for local use. The binary in this crate is a thin wrapper
//! around [`serve`], so there is exactly one implementation of what an engine
//! does and no second copy to drift.

use std::path::Path;
use std::sync::{Arc, Mutex};

/// The engine's implementations of Wheel's primitives, wearing the
/// `wheel-core` traits. The engine runs on extensions: this is where its
/// existing machinery (vault, tables, script runner, message delivery) is
/// exposed through a trait object rather than reached for as a concrete type.
pub mod adapters;
pub mod api;
mod cli_socket;
mod harden;
/// The sandbox supervisor: `wheel-host` (ARCHITECTURE §4b), absorbed into this
/// crate so a host and an engine are one library. It has no public domain — the
/// API reaches it over private networking with a bearer secret, and nothing
/// else may — and its own binary (`src/host_main.rs`) is a thin wrapper around
/// [`host::serve`], the same way `src/main.rs` wraps [`serve`].
pub mod host;
mod migrate;
mod migrate_repos;
mod split;
mod uid_recycle;

pub use migrate::{check_uids, migrate_uids, migration_notes};

/// Serves `__as-node` when that is what this process was started for, and says
/// with what code to exit. Every binary that can run a split engine calls this
/// first: a helper runs as a node and must reach nothing else.
pub fn serve_as_node() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    let helper = args.next()? == wheel_kernel::as_node::SUBCOMMAND;
    helper.then(|| wheel_kernel::as_node::serve(args))
}

// The kernel's modules are re-exported so an existing caller that named
// `wheel_engine::db` or `wheel_engine::config` keeps working, and so the
// engine's own code can reach them as `crate::…`. The implementation lives in
// `wheel-kernel`; this is a facade, not a second copy.
pub use wheel_kernel::{
    auth, caps, config, db, events, mcp, oauth, peercred, principal, spawn, tools, update, vault,
};
// The supervisor, the harnesses and the Workflow Builder are extensions the
// engine runs on, not built-in parts of it. Re-exported for the same reason.
pub use wheel_std_extensions::{builder, harness, supervisor};

use anyhow::Context;
pub use api::build_id;
pub use config::Config;
pub use harden::harden_process;
use wheel_board::ListenAddr;

/// How long the HTTP server drains open requests after the shutdown signal. An event stream or a
/// half-sent request would otherwise hold it open forever, and every agent with it.
const HTTP_DRAIN: std::time::Duration = std::time::Duration::from_secs(2);

/// Run an engine until SIGTERM or SIGINT.
///
/// The caller owns the runtime, so an embedder can host this alongside other
/// work rather than being handed a process.
pub async fn serve(cfg: Config) -> anyhow::Result<()> {
    serve_until(cfg, shutdown_signal()).await
}

/// Run an engine until `shutdown` resolves, then stop every agent before
/// returning.
///
/// For an embedder that owns the process's signals: `wheeld` runs many engines
/// and stops each one itself, so none of them may install a handler of its own.
pub async fn serve_until(
    cfg: Config,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    serve_until_with(cfg, shutdown, None).await
}

/// As [`serve_until`], on a deployment that updates itself
/// (docs/proposals/auto-update.md).
///
/// The hook is how this engine reaches the updater — to carry its notice on
/// `/v1/cli/*` and to record a request — and how the updater reaches this
/// engine to pause delivery while it waits for quiet.
pub async fn serve_until_with(
    mut cfg: Config,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    update: Option<Arc<dyn update::UpdateHook>>,
) -> anyhow::Result<()> {
    // Logging belongs to whoever owns the PROCESS, not to each engine in it.
    // `wheeld` runs several of these together; if serve() installed a global
    // subscriber, the second engine would panic on a logging detail. The
    // binary wrapper installs one; an embedder uses whatever it already has.
    tracing::info!(project = %cfg.project_id, listen = %cfg.listen, "starting");

    // Said at boot, every boot, at warn level. If someone ever has to work out
    // why a tenant read another tenant's data, this line is what they will
    // find -- and if it is absent, the answer is not "shared uid".
    // Named at boot, every boot. This is a hole in the SSRF policy that exists
    // for tests and red-team probes; if anyone ever has to work out how a tool
    // call reached a local address, this line is the answer, and its absence
    // rules the explanation out.
    if !cfg.tool_allow_hosts.is_empty() {
        tracing::warn!(
            targets = %cfg.tool_allow_hosts.join(","),
            "{} is set: tool calls may reach these exact host:port targets despite the SSRF policy. \
             This must never be set in production.",
            crate::config::ENV_TOOL_ALLOW_HOST
        );
    }

    let isolation = wheel_board::UidIsolation::from_env();
    if isolation.is_shared() {
        tracing::warn!(
            isolation = isolation.as_str(),
            "{}",
            wheel_board::SHARED_UID_WARNING
        );
    }

    // ADVERSARY review of #75/F007: said loudly, every boot, at warn level -- so an operator who
    // DID mean to set this sees it confirmed, and anyone auditing logs later can tell it was
    // deliberate rather than a copy-pasted .env nobody re-read. The route itself still refuses
    // every call (`api/script_routes.rs`'s uid self-check) until a spawned script's child is
    // PROVEN to run under a different uid than this engine's own, which nothing does yet -- this
    // flag alone cannot turn script execution on; it can only widen who is refused politely with a
    // clear reason instead of not reaching the route's config check at all.
    if cfg.script_execution_enabled {
        tracing::warn!(
            "{} is set: this deployment has opted into running script nodes. The route itself \
             stays refused until per-node uid isolation (F007) is provably in effect for the \
             spawned child -- see docs/proposals/script-execution-scope.md.",
            crate::config::ENV_SCRIPT_EXEC
        );
    }

    // Before anything is opened or spawned: the database is only as private as
    // the directory it is in.
    // Whatever touches a node's own files refuses a path with a link in it, so
    // every path derived from here on starts from the resolved one.
    std::fs::create_dir_all(&cfg.data_dir)
        .with_context(|| format!("creating {}", cfg.data_dir.display()))?;
    if wheel_kernel::spawn::uid_block().is_some() {
        split::check_data_dir_is_no_link(&cfg.data_dir)?;
    }
    std::fs::canonicalize(&cfg.data_dir)
        .map(|resolved| cfg.data_dir = resolved)
        .with_context(|| format!("resolving {}", cfg.data_dir.display()))?;
    if let Some(block) = wheel_kernel::spawn::uid_block() {
        let scratch = std::env::var_os(supervisor::ENV_HOST_SCRATCH)
            .context("the host names a scratch directory for every split project")?;
        let entry = std::env::var(host::engine_entry::ENV_ENGINE_ENTRY).ok();
        split::check_listen(&cfg.listen, entry.as_deref())?;
        split::prepare(block, &cfg.data_dir, Path::new(&scratch))?;
    }

    let conn = db::open(&cfg.db_path())?;
    tracing::info!(db = %cfg.db_path().display(), "database ready");
    db::board::ensure_tables(&conn)?;
    // Before anything can be given a slot.
    if let Some(block) = wheel_kernel::spawn::uid_block() {
        uid_recycle::free_recycled(&conn, &cfg.data_dir, block)?;
    }

    let listen = cfg.listen.clone();
    let cfg = Arc::new(cfg);
    let db = Arc::new(Mutex::new(conn));
    let events = Arc::new(events::Bus::new());
    let supervisor = Arc::new(supervisor::Supervisor::new(
        cfg.clone(),
        db.clone(),
        events.clone(),
    ));
    // The engine's primitives, built once. The vault key is the supervisor's
    // own (it already parsed and reported a bad one at construction), so the
    // secret store cannot disagree with the supervisor about whether this
    // deployment can read secrets at all.
    let components = Arc::new(adapters::EngineComponents::new(
        db.clone(),
        &cfg,
        supervisor.vault_key().cloned(),
        Arc::new(adapters::AddressOnlyListener::new(
            wheel_core::Address::new("engine", cfg.listen.client_url()),
        )),
    ));
    let state = api::AppState {
        logins: supervisor.logins(),
        supervisor,
        cfg,
        db,
        events,
        ingress_rate: Arc::new(api::ingress::RateLimiter::default()),
        builder: Arc::new(builder::Builder::default()),
        update: update.clone(),
        components,
    };
    // The updater holds only a weak handle; this binding is what keeps it
    // alive, so an engine that has stopped cannot be drained or messaged.
    let control: Arc<dyn update::EngineControl> = Arc::new(
        wheel_std_extensions::SupervisorControl::new(state.supervisor.clone(), state.db.clone()),
    );
    if let Some(hook) = &update {
        hook.attach(state.cfg.project_id, Arc::downgrade(&control));
    }
    // Before serving: agents configured to run on startup come up parked, and
    // any message left queued by the previous run resumes exactly the agents
    // that have work waiting.
    // Bound before anything starts: a child's first call must find it.
    let nodes_socket = serve_nodes(&state)?;
    state.supervisor.start_configured_agents().await;
    // Renewals are timers, and timers do not survive a restart: every vault
    // holding a refreshable login gets its next renewal scheduled again.
    state.supervisor.arm_all_refresh_timers();

    let supervisor = state.supervisor.clone();
    let app = api::router(state);
    // Whatever serving ends in — a clean stop or a bind that failed after startup resumed agents
    // with queued work — no agent outlives the engine that owns it.
    let (asked, stop_asked) = tokio::sync::oneshot::channel::<()>();
    let signal = async move {
        shutdown.await;
        let _ = asked.send(());
    };
    let serving = serve_on(listen, app, signal);
    tokio::pin!(serving);
    let served = tokio::select! {
        result = &mut serving => result,
        () = drain_deadline(stop_asked) => {
            tracing::warn!("requests were still open {HTTP_DRAIN:?} after the shutdown signal; stopping without them");
            Ok(())
        }
    };
    supervisor.shutdown().await;
    // Last: a turn finishing during shutdown still calls home.
    if let Some(serving) = nodes_socket {
        serving.abort();
    }
    served?;

    tracing::info!("shutdown complete");
    Ok(())
}

/// The nodes' own socket, where a split process-mode engine needs one.
fn serve_nodes(state: &api::AppState) -> anyhow::Result<Option<tokio::task::JoinHandle<()>>> {
    let (Some(block), Some(path)) = (
        wheel_kernel::spawn::uid_block(),
        supervisor::node_socket(&state.cfg),
    ) else {
        return Ok(None);
    };
    let listener = cli_socket::NodeListener::bind(&path, block)?;
    let app = api::cli_socket_router(state.clone())
        .into_make_service_with_connect_info::<cli_socket::PeerUid>();
    tracing::info!(path = %path.display(), "listening for nodes");
    Ok(Some(tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!(error = %e, "the nodes' socket stopped");
        }
    })))
}

/// Resolves `HTTP_DRAIN` after the shutdown signal fired, and never if serving ended first.
async fn drain_deadline(stop_asked: tokio::sync::oneshot::Receiver<()>) {
    match stop_asked.await {
        Ok(()) => tokio::time::sleep(HTTP_DRAIN).await,
        Err(_) => std::future::pending().await,
    }
}

async fn serve_on(
    listen: ListenAddr,
    app: axum::Router,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    match listen {
        ListenAddr::Tcp(addr) => {
            let listener = tokio::net::TcpListener::bind(&addr).await?;
            tracing::info!(%addr, "listening");
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await?;
        }
        ListenAddr::Unix(path) => {
            // The socket is the whole tenant boundary in process mode, so a
            // stale one is removed rather than inherited, and the parent
            // directory is expected to already be owned by the project uid.
            if path.exists() {
                std::fs::remove_file(&path)?;
            }
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
                // 0700: the directory is the first line of the tenant boundary,
                // and every project's socket dir sits on one shared kernel.
                std::fs::set_permissions(
                    parent,
                    std::os::unix::fs::PermissionsExt::from_mode(0o700),
                )?;
            }
            let listener = tokio::net::UnixListener::bind(&path)?;

            // Set the mode EXPLICITLY rather than inheriting it from the
            // umask. Connecting to a unix socket requires the write bit, so a
            // permissive umask would silently publish this engine's control
            // plane to every uid on the machine — and in process mode all of a
            // host's tenants share one kernel. Observed 0755 here by umask
            // accident; that must not be what we depend on.
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
                .context("restricting the engine socket to its own uid")?;

            // Second lock on the same door: the mode above says who MAY
            // connect, this says who DID. If the mode is ever loosened by a
            // umask, a chmod, or a host that recreates the directory, this is
            // what still refuses another tenant.
            let listener = peercred::PeerCredListener::new(listener);

            tracing::info!(path = %path.display(), mode = "0600", "listening");
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await?;
            let _ = std::fs::remove_file(&path);
        }
    }
    Ok(())
}

/// SIGTERM is how the host stops a sandbox, so it must be a clean shutdown —
/// children stopped and sqlite flushed — not a kill.
async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};

    let mut term = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(error = %e, "cannot install SIGTERM handler");
            return;
        }
    };
    let ctrl_c = tokio::signal::ctrl_c();

    tokio::select! {
        _ = term.recv() => tracing::info!("SIGTERM received, shutting down"),
        _ = ctrl_c => tracing::info!("SIGINT received, shutting down"),
    }
}

/// Install a global tracing subscriber, if there is not one already.
///
/// Returns whether THIS call installed it. Uses `try_init` rather than `init`
/// because a global subscriber can only be set once per process: `wheeld` runs
/// several engines in one process, and the second one panicking on a logging
/// detail is not an acceptable way to find that out.
///
/// A library caller should generally not call this at all — logging belongs to
/// whoever owns the process. [`serve`] deliberately does not.
pub fn init_tracing(json: bool) -> bool {
    use tracing_subscriber::{fmt, EnvFilter};
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if json {
        fmt().with_env_filter(filter).json().try_init().is_ok()
    } else {
        fmt().with_env_filter(filter).try_init().is_ok()
    }
}

#[cfg(test)]
mod tests {
    /// A global subscriber can only be set once per process. `wheeld` runs
    /// several engines together, so a second call must be a no-op rather than
    /// a panic — the failure mode this replaced was the SECOND engine dying on
    /// a logging detail, which is a miserable thing to debug.
    #[test]
    fn installing_tracing_twice_is_not_a_panic() {
        let first = super::init_tracing(false);
        let second = super::init_tracing(false);
        // Whether THIS test installed it depends on what else ran first, so
        // the assertion is that the two calls disagree at most about who won —
        // never that either of them panicked.
        assert!(
            !(first && second),
            "only one call may claim to have installed it"
        );
        // And a third, for the same reason.
        super::init_tracing(true);
    }
}
