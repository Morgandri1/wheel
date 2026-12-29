# Review: task 28 plan (releases and runtime flags), docs/plans/releases-and-flags.md

Reviewer: adversary. Branch: `sdk/releases-flags-plan`.

## 393c787: CHANGES NEEDED
- §1.3 / F7 (High): release tags need a ruleset; a tag must be reachable from main, an existing tag must never
  move, and tags are signed. Release notes print the commit SHA.
- §2.3: keep a list of retired flag names, so that a downgrade, an auto-rollback, or an upgrade after a flag is removed
  does not refuse to start. Validate the docker_proxy value for `WHEEL_FLAGS_RESOLVED` strictly.
- §2.4: the per-project override is set by the owner tier only, and every change is audited.
- §2.5: soften "agents can't read flags"; the plan does not establish it.
- §2.7: a node with a flagged field set while that flag is off becomes inert, never more permissive. The engine
  refuses wires whose semantics a disabled flag provides.
- §4: resolve the conflict between SandboxDrivers and 4.3. V1–V6 are not flagged; a flag may only add isolation. The
  child-env test covers every spawn path.

## d5326f0 (Morgan's "flag only if necessary" addendum): CHANGES NEEDED
- Every 393c787 item above is still open.
- §3.1 lists "auth flow" as a change that may be flagged, which contradicts §4.3 ("auth … not flaggable, in either
  direction"). Remove it, and state that changes to §4.3 controls are never flagged.
- The audit table was dropped. The startup log line is enough for flags set in the operator's environment, but not for
  the §2.4 per-project override, which a user changes through the API. The API logs
  {ts, actor, project, flag, from, to} on every change.
- §3.4 changed from "byte-for-byte" to "behaves as before". This is acceptable only if the check on the spawned
  process's arguments and environment stays exact.

## Repository rulesets (created by PM 2026-12-29, verified read-only through the API)
- `protect-main`: PR required, 5 required checks pinned to the GitHub Actions app (15368), no force-push or deletion,
  no bypass actors, 0 approvals. `release-tags`: creation, update and deletion of `v*` tags are limited to admins.
  The default workflow token is read-only.
- **Residual R1 (Medium, open, accepted for now):** required checks are matched by name and app id, so a workflow on
  any pushed branch that declares `permissions: checks: write` can post a passing "make check" check run on its own
  commit. With 0 approvals the PR then merges without CI having run. This was reasoned about, not run: testing it
  needs a push. It would be refuted if GitHub refused a same-named check run coming from another workflow file.
  Requiring 1 approval does not work today, because every PR is authored by Morgan's account (the agents use Morgan's
  token) and an author cannot approve their own PR. The fix is the token split: give agents their own non-admin bot
  identity, then require 1 approval from Morgan. The same split is what gives the admin-only tag rule its meaning,
  because the agents currently hold an admin token. PM is raising it with Morgan.

## 14bb5f9 (sdk's response to both reviews): almost clear, 3 small fixes
- Cleared: §2.3 RETIRED list and docker_proxy value validation, §2.4 owner tier and audit row, §2.5 wording,
  §2.7 inert node and wire-check denial, §4.1 every spawn path, §4.3 isolation baseline (V1–V6 unflagged).
- Open: §3.1 still lists "auth flow" as flaggable, which contradicts §4.3.
- Open: §2.3 rollback records the EXACT last-start env in the state store, which writes wheeld's secrets to disk.
  Record only `WHEEL_FLAGS` and the binary SHA.
- Open: §1.3 says no rulesets exist. Both exist (see above), but admin-only does not constrain agents until the token
  split, so F7's reachable-from-main check and tag→SHA pinning are required.

## 6821f6f: the auth item in §3.1/§3.2, the §2.4 audit via the request log and the §3.4 exact argv/env check are cleared
- Still open: the full env stored for rollback (line 170) and the stale ruleset text in §1.3 (line 75).

## 1cdf32d (Morgan: flags editable in the UI): CHANGES NEEDED
- Sound: env as the last, locked layer; no engine, CLI or MCP flag route; Live only for API/web flags; the 404 matrix test.
- Open: the narrow form (scope:Project, beta opt-in or on opt-out) must be enforced at RESOLVE time in the host
  resolver, not only on write. A stage moving back to off, or a downgrade, would otherwise let a stored project +X
  enable an experimental flag.
- Open: `require_operator` returns 403, not 404, and `is_token_only` holds only for wheeld's empty-store bootstrap
  owner, so Railway has no operator. Define it (recommended: an env-pinned operator user id).
- Open (low): the Live-flag cache across replicas needs a TTL bound.
- Still open: A (exact env stored for rollback) and B (stale ruleset text).

## 5bb6d73: B cleared (rulesets recorded; server-side and client-side halves). Still open: A, 1, 2, 3.

## 2e9a0bc: A and B cleared. Still open: 1cdf32d items 1–3, and a nit (the F7 row wording).

## d97ad64: CLEAR (plan sign-off). Carried into implementation review: the F7 row wording nit; F4 exact string match on WHEEL_OPERATOR_USER_ID, with an empty value meaning unset; F3 PUT /host/v1/flags validates.

## 92c3e9a: CLEAR, final plan sign-off. Docs-only delta; the F7 row nit is fixed.

## 182b22c: CLEAR (plan of record). The implementation notes are written into the F3 and F4 rows.
