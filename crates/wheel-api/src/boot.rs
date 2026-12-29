// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Startup wiring, kept out of `main` so it can be tested.
//!
//! `main` should be the one part of a service that nothing depends on: a shell that reads the
//! environment, hands the values to these functions, and serves. Everything with a decision in it
//! — which orchestrator, which origins are allowed, what maintenance runs — lives here where a
//! test can reach it.

use crate::config::Config;
use crate::db::Db;
use crate::orchestrator::{host::HostClient, Orchestrator};
use crate::state::{AppState, Inner};
use anyhow::{Context, Result};
use std::sync::Arc;
use std::time::Duration;

/// Parse the CORS allowlist.
///
/// Empty entries are dropped rather than passed through: a trailing comma should not turn into an
/// origin of `""`, which is the sort of value that quietly matches something unintended.
pub fn parse_cors_origins(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

pub fn cors_origins_from_env() -> Vec<String> {
    parse_cors_origins(&std::env::var("CORS_ALLOWED_ORIGINS").unwrap_or_default())
}

/// The API owns no container runtime; every lifecycle call goes to the host.
pub fn build_orchestrator(cfg: &Config, http: reqwest::Client) -> Arc<dyn Orchestrator> {
    Arc::new(HostClient::new(
        http,
        cfg.host_url.clone(),
        cfg.host_secret.clone(),
    )) as Arc<dyn Orchestrator>
}

pub fn http_client(cfg: &Config) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(cfg.proxy_timeout_secs))
        // Separate from the overall timeout, and much shorter, because the two describe different
        // failures. A slow *response* is normal — a project start legitimately blocks while the
        // engine comes up. A slow *connect* means the host is not there, and no amount of waiting
        // fixes it: when the host container was stopped, project creation sat for the full request
        // timeout and the platform edge returned its own 502 before we could answer. Failing the
        // connect quickly lets the handler report the outage in our own error envelope.
        .connect_timeout(Duration::from_secs(cfg.host_connect_timeout_secs))
        // Never follow a redirect on the proxy path.
        //
        // This client speaks to the host, which speaks to tenant engines, from inside a private
        // network that also holds Postgres. Following a 302 would let an upstream choose our next
        // destination — `http://postgres.railway.internal:5432`, or the host's own control plane —
        // with our credentials already attached. Relaying the response instead keeps the decision
        // with the caller and off our socket.
        //
        // It is also what the web app needs: its CSP names exactly one API origin, so a redirect
        // that reached the browser would be blocked and would surface as a silent timeout rather
        // than a refusal.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("building the http client")
}

pub async fn connect_and_migrate(cfg: &Config) -> Result<Db> {
    Db::connect(&cfg.database_url).await
}

pub async fn build_state(cfg: Config, db: Db, http: reqwest::Client) -> AppState {
    let jwks = crate::auth::jwks::JwksCache::new(cfg.jwks_url.clone(), http.clone());
    // Only when an external provider is actually in use. Under AUTH_MODE=local there is no JWKS
    // URL to fetch, and priming one anyway made every local boot print a warning about a failure
    // that cannot matter — the first thing a new user sees, and entirely misleading.
    //
    // Where it does apply, priming is best-effort: the provider may be briefly unreachable at
    // boot and the cache refetches on demand, so a cold start should not become an outage.
    if cfg.auth_mode == crate::config::AuthMode::Jwks {
        if let Err(e) = jwks.prime().await {
            tracing::warn!(error = ?e, "could not prime JWKS at startup; will fetch on first request");
        }
    }
    // The deployer's own key source, under AUTH_MODE=external with the `jwks` verifier. A separate
    // cache from the one above: one map holding both issuers' keys would let a `kid` from either
    // satisfy a token naming the other.
    let external_jwks = match cfg.external.as_ref().map(|e| &e.verifier) {
        Some(crate::config::ExternalVerifier::Jwks { url, .. }) => {
            let cache = crate::auth::jwks::JwksCache::new(url.clone(), http.clone());
            if let Err(e) = cache.prime().await {
                tracing::warn!(error = ?e, "could not prime the external JWKS at startup; will fetch on first request");
            }
            Some(cache)
        }
        _ => None,
    };
    let orch = build_orchestrator(&cfg, http.clone());
    let ingress_limiter = crate::http::ratelimit::RateLimiter::new(cfg.ingress_rate_per_min);

    // On Postgres this carries a revocation to every replica within milliseconds. It is the *fast*
    // path only: the guarantee is the bridge's own periodic re-check, so a listener that fails to
    // start costs latency rather than correctness.
    let membership = crate::membership::MembershipEvents::new();
    crate::membership::spawn_listener(&db, membership.clone());

    for warning in &cfg.flags_env.warnings {
        tracing::warn!(warning = %warning, "WHEEL_FLAGS");
    }
    let state = AppState::new(Inner {
        cfg,
        db,
        jwks,
        external_jwks,
        http,
        orch,
        ingress_limiter,
        membership,
        bridges: crate::http::bridges::BridgeCounter::new(),
        auth_limiter: crate::http::authlimit::AuthLimiter::new(10, 50),
        engine_base_override: None,
    });
    start_flags(&state).await;
    start_expose_audit(&state);
    state
}

/// Read the host-wide flag layer once, so `Restart` flags gated here are fixed for this process's
/// life; log the resolved set in one line; and push whatever an earlier write left pending.
async fn start_flags(state: &AppState) {
    match state.flags().startup_host(&state.db).await {
        Ok(host) => tracing::info!(flags = %state.flags().startup_line(&host), "flags resolved"),
        Err(e) => {
            tracing::warn!(error = ?e, "could not read stored flag settings; registry defaults until first read")
        }
    }
    let state = state.clone();
    tokio::spawn(async move { crate::flags::sync_all(&state).await });
}

/// Catch the expose audit up for every running project, so a pull nobody triggered (an engine
/// upgraded while this API was down, say) is still recorded.
fn start_expose_audit(state: &AppState) {
    let state = state.clone();
    tokio::spawn(async move { crate::expose_audit::pull_running(&state).await });
}

/// Reclaim expired rate-limit windows and spent websocket tickets.
///
/// Safe to run in every replica: both sweeps are idempotent deletes of already-expired rows, so
/// concurrent runs cost a little duplicated work and nothing else. No leader election needed.
pub async fn run_maintenance_once(db: &Db) {
    if let Err(e) = crate::http::ratelimit::sweep(db).await {
        tracing::warn!(error = ?e, "rate limit sweep failed");
    }
    if let Err(e) = crate::routes::ws_ticket::sweep(db).await {
        tracing::warn!(error = ?e, "ws ticket sweep failed");
    }
}

pub fn spawn_maintenance(db: Db, every: Duration) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        loop {
            tick.tick().await;
            run_maintenance_once(&db).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cors_origins_parse() {
        assert_eq!(
            parse_cors_origins("https://wheel.dev,https://www.wheel.dev"),
            vec!["https://wheel.dev", "https://www.wheel.dev"]
        );
        // Whitespace and stray commas are operator typos, not origins.
        assert_eq!(
            parse_cors_origins(" https://a.test , , https://b.test ,"),
            vec!["https://a.test", "https://b.test"]
        );
        assert!(parse_cors_origins("").is_empty());
        assert!(parse_cors_origins(",,,").is_empty());
    }
}
