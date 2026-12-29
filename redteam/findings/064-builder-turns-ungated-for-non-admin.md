# 064 — `POST /v1/projects/{id}/builder/turns` was gated by membership only: any Guest/Prompter could spend credentials

- **Severity:** Medium (spend / availability / inventory disclosure; no key-value disclosure). High if a real non-admin member exists on a deployment running the affected build.
- **Owner:** API (`crates/wheel-api/src/routes/builder.rs`, `auth/policy.rs`).
- **Status:** CLOSED: VERIFIED FIXED (2026-12-29), including the residual. Re-checked against `sdk/dev-reconciled` `76bbd48`; see "Closure". First fixed by #137; the original PR for this file (#145) never merged.

## Closure (verified against `sdk/dev-reconciled` `76bbd48`)
- **The route is admin-only.** `crates/wheel-api/src/routes/builder.rs:39` takes `AdminScope(scope): AdminScope`, not `ProjectScope`.
- **The credential has policy rows.** `auth/policy.rs` has `GET` and `PUT`/`DELETE` rows for `v1/builder/credential`, both `Tier::Admin`. Reads are admin too, so whether a builder credential exists, and of what kind, is not visible to a guest.
- **`builder/turns` is pinned.** It is in `a_lower_tier_is_refused_every_admin_api_route` (`tests/tiers.rs:476`), the test the mutation in "Verification" below turns red. It is also on the policy module's dedicated-route list (`("POST", "v1/builder/turns")`), so the generic proxy still denies it for every tier.
- **The engine side is unchanged on purpose.** `wheel-engine` `builder_routes.rs` has no tier check, so the API gate stays the only one. That is consistent with how every other admin route is gated, and it is why the tier test above is load-bearing.
- **The residual is fixed.** The route scanner now refuses what it cannot read rather than skipping it:
  - `refuse_unreadable_shapes` fails on `any`/`on`/`head`/`options`/`trace`/`connect`, `*_service`, `fallback*`, `merge`, and any `nest` it doesn't expect.
  - Every route must be a plain string literal, with no closure or string literal in its handlers and at least one recognised method.
  - `nothing_in_the_engine_router_is_registered_where_the_scan_cannot_see_it` asserts that the router's total `.route(` count equals the scanned `/v1` + `/v1/cli` routes plus `/healthz`, and pins the nests to `/v1`, `/v1/cli`, `/ingress`. A route registered after `.route_layer(`, or anywhere else outside the scanned chains, now fails the test instead of passing unseen.

Not re-run here: I read the source and tests at `76bbd48` but did not build them (no cargo toolchain in this workspace).

**Run evidence (QA, 2026-12-29, at `9e016bf`, same code as `62eca30`):** the cited tests exist and pass by exact name. Reverting `AdminScope` to `ProjectScope` in place fails `a_lower_tier_is_refused_every_admin_api_route`, and the source was restored byte-identical. Record: `reports/20261229T1930Z-qa-063-064-run-evidence`.
- **Method:** source read of engine `builder::{resolve, from_agent, from_vault, candidate_sources}` and the API route; mutation of the fix in a private `CARGO_TARGET_DIR`.

## Defect
The builder turn route took a bare `ProjectScope` (proves membership, not tier). The engine does not check tier either: its `403 policy` is `CredentialError::Policy` (the deployment's api-key-only rule), and its builder handlers take `State` only. The API extractor was therefore the only tier gate, and there was none. `auth/policy.rs` also had no rows for `v1/builder/credential`, so the credential could not be saved by anyone (fixed in the same PR).

## What a Guest or Prompter could do
- select `credential: Agent{node}` for **any** claude agent by UUID (its wired-vault exports, stored token or its own OAuth store) — no wire check, the builder is not a node;
- select `credential: Vault{node}` for **any** vault and spend the `ANTHROPIC_API_KEY` / `CLAUDE_CODE_OAUTH_TOKEN` in it;
- spend the builder's own stored setup-token;
- send a turn with no credential and read the `needs_auth` answer, whose `sources` lists (ids + names) every agent and vault holding a claude credential — same class as finding 054's key-name leak;
- hold the project's single turn permit, so the admin's own turn returns `429 builder_busy`.

Not possible: reading a key value. The child runs `--tools ""`, no MCP, no `WHEEL_*` env, exactly one credential variable.

## Verification
Mutation: revert `AdminScope(scope): AdminScope` → `scope: ProjectScope`; `cargo test -p wheel-api --features sqlite --test tiers -- a_lower_tier_is_refused_every_admin_api_route` FAILS with `a guest reached POST /v1/projects/<id>/builder/turns`; unmutated control passes. The other doors are closed: the generic proxy has no row for `builder/turns` (denied for all tiers), MCP `engine()` goes through `require_engine_tier`.

## Residual (non-blocking, same PR)
The new `engine_v1_routes()` scanner in `policy.rs` reads the engine's router source text and has silent blind spots (`any`/`on`/`head`/`options`, routes after the first `.route_layer(`, `.merge/.nest/.route_service`, `concat!`/string literals in handler args; the `>= 30` guard has slack of one). A tier decision can still be skipped for a route registered in one of those shapes. Fix: assert non-empty method sets and absence of those constructs, or register routes through one helper that both the router and the test read.

## Would falsify this
A tier check in the engine's builder handlers (none found), or evidence the deployment had no non-admin member (severity, not existence).
