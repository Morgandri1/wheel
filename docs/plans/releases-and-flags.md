# Releases and feature flags (task 28)

Status: PLAN, for adversary review. No code lands until it clears.
Owner: sdk (architecture). Operator request (Morgan): introduce features and extensions gradually over
semantic versions, with no published package except possibly `wheeld` via `cargo install --git`,
and roll back specific changes without removing their code.

## 0. What exists today and must not be confused

| Thing | Where | Meaning |
|---|---|---|
| `version = "0.1.0"` | every `crates/*/Cargo.toml`, repeated 9 times | never bumped; no tags; no CHANGELOG |
| `EngineInfo.features` | `GET /v1/engine` (`wheel-engine/src/api/engine_routes.rs` `FEATURES`) | **capability discovery**: stable ids of routes and config fields this build honours. Clients ignore unknown ids. |
| `WHEEL_BUILD_SHA` | build stamp; `wheeld --version`, `EngineInfo.build` | the commit a binary was built from |
| wheeld auto-update | `crates/wheeld/src/update/`, `docs/proposals/auto-update.md` | fast-forwards to the latest CI-green `origin/main` commit |

To avoid colliding with the existing `features`, this plan calls the new switches **flags** and the env
variable **`WHEEL_FLAGS`**. PM's draft called it `WHEEL_FEATURES`. Section 2.6 explains how the two lists
relate: a flag that is off removes the capability ids it gates from `features`.

## 1. Versioning

### 1.1 One workspace version
- `[workspace.package] version = "X.Y.Z"` in the root `Cargo.toml`. Every crate uses `version.workspace = true`.
  The shared Cargo.toml has one editor, sdk.
- The version is the version of the **deployment**: engine, wheeld, CLI, API and web ship together. Web reads it
  from the API (`/healthz`, see 2.5). It does not keep its own version number.
- A CI check (QA, `qa/contract/version_consistency.py`) fails if any crate pins its own version, or if a tag `vX.Y.Z`
  points at a commit whose workspace version is not `X.Y.Z`.

### 1.2 What bumps what
These are the compatibility surfaces, and the only things that decide the bump:

1. `docs/PROTOCOL.md`: the engine control plane, `/v1/cli/*`, envelopes, WS events.
2. `docs/API.md`: public API routes and bodies, plus the `x-auth-token` contract.
3. The `wheel` CLI grammar and exit codes (3 = denied, 4 = missing, …), and the MCP tool names and schemas.
4. `docs/schema/*.json`: the exported wheel-core types, which web generates from.
5. On-disk formats: `wheel.db` and `host.db` schemas, board-as-code `wheel.toml`, and the data-dir layout.
6. The engine spawn contract (env names, listen modes) and the operator env of wheeld, host and API.

| Bump | When |
|---|---|
| **major** | Any incompatible change to surfaces 1–6. Examples: a removed or renamed route or field, a changed exit code, a migration that an older binary cannot open, a removed env variable. |
| **minor** | Additive changes on any surface. Also: a flag graduating to default-on (2.2), and a flag being removed. |
| **patch** | Bug fixes and security fixes, with no surface change. No flag changes its default in a patch. |

**Pre-1.0 (decided by Morgan):** we are at 0.1.0. The first tag is **v0.2.0**. While the
version is 0.x, a breaking change bumps the **minor** (Cargo's 0.x convention, so `cargo install --tag`
semantics hold) and the CHANGELOG labels it **BREAKING**. **v1.0.0** is declared by Morgan once PROTOCOL and API
are frozen. From then on, the table above applies literally.

**Migrations and rollback.** Downgrading the *binary* is supported only within a minor line, from X.Y.b to X.Y.a.
For that reason:
- a migration may land only in a minor or major release;
- a migration must be additive (new tables or columns, nullable or defaulted) so that X.Y-1 still opens the
  database, unless the release is major.

Flags (section 2) are the rollback tool *inside* a version. Downgrading the binary is the rollback tool of last resort.

### 1.3 Branches and tags
```
feature PRs ──► sdk/dev-reconciled (dev, integration) ──release PR──► main (production) ──► tag vX.Y.Z
                                ▲                                     │
                                └────── cherry-pick ◄── hotfix PR ◄───┘  (patch tag vX.Y.Z+1)
```
- **dev.** Every change lands here first, the way it does today. Its CHANGELOG `## [Unreleased]` section grows as PRs land.
- **Release.** PM opens the dev→main PR from a `pm/release-vX.Y.Z` branch pinned to a SHA. The PR:
  - bumps the workspace version;
  - turns `[Unreleased]` into `[X.Y.Z] - date`;
  - lists flag stage changes.

  Adversary and QA sign off on the exact tip, as now. Morgan merges. PM then pushes an **annotated tag `vX.Y.Z` on
  the merge commit on main**. Tags exist only on main. The release notes print the tag's commit SHA.
- **Repository rulesets (in place; Morgan approved, PM created them):**
  - `release-tags`: only the repo admin role may create, update, delete or force-move `v*` tags. Adversary read
    both rulesets back through the API; protect-main has no bypass.
  - `protect-main`: a PR is required, with no force-push and no deletion. Required checks: `make check`,
    `integration (docker + fake harness)`, `docker sandbox (wheel-host)`, `e2e (playwright)`,
    `packaged board (npx wheel-web)`. 0 approvals.
  - Renaming a required CI job needs PM told first, so the required list can follow. Otherwise main becomes
    unmergeable, or the check silently stops being required.
  - Still recommended: signed annotated tags, with the public key pinned in wheeld (F7).
- **Hotfix.** A hotfix branches off the tag or main, follows the existing hotfix flow, gets tagged `vX.Y.(Z+1)`,
  and is cherry-picked onto dev together with its CHANGELOG entry.
- Not every merge to main needs a tag. Untagged main commits are "X.Y.Z+main.<sha>" in `--version` output (build stamp).
- **CHANGELOG.md**, in Keep-a-Changelog format:
  - sections Added / Changed / Fixed / Security / Flags / Removed;
  - every PR adds one line, with the flag name if it has one;
  - the Flags section records stage moves (`flag_x: off → beta`).
  - QA's PR lint checks that a PR touching `crates/` or `web/` either adds a CHANGELOG line or carries a `no-changelog` label.

### 1.4 `cargo install`
```
cargo install --locked --git https://github.com/Morgandri1/wheel --tag vX.Y.Z wheeld
```
`--locked` is required; README and the CHANGELOG release notes say so. The repo is public, so no credentials are
needed. Git tags are mutable and `--locked` does not change that, so the release notes also give the verifiable form,
`cargo install --locked --git https://github.com/Morgandri1/wheel --rev <tag sha> wheeld`.
- **Auto-update follow-up** (sdk-runtime, F7, separate PR; behaviour is unchanged until then): a new
  `WHEEL_UPDATE_TRACK=main|tags`, default `main`. With `tags`, wheeld moves only to a `v*` tag that:
  1. fast-forwards from the running SHA and has green CI;
  2. points at a commit reachable from `origin/main`;
  3. has not moved: wheeld records tag→SHA in its state store the first time it sees a tag, and refuses that tag
     for good if it later points elsewhere;
  4. if signed tags are adopted, verifies against the pinned key.

  The `release-tags` ruleset is the server-side half of this, and checks 1–3 are the client-side half. Today the
  agents push with Morgan's admin token, so "admins only" does not yet keep agents away from tags, and the
  client-side half is the only half that constrains an agent. **Checks 1–3 are required, not optional.** Until that token is split (PM is raising it with Morgan; adversary residual R1),
  reachable-from-main and tag→SHA pinning are the real control. Signing (4) remains recommended.
  All existing gates (CI-green, `--locked`, smoke, drain, rollback) apply unchanged.

## 2. Runtime flags

### 2.1 Why not Cargo features
A Cargo feature needs a rebuild to flip, and the rebuild is exactly what a rollback must not need. Flags are
resolved at **process start** from configuration, and both code paths are compiled into every build. The existing
lightweight/full Cargo build split is separate and stays as it is.

### 2.2 Registry (wheel-core, sole editor: sdk-core)
`crates/wheel-core/src/flags.rs`:
```rust
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Flag { ToolMcpExposure, VmDrivers, /* … one variant per flag */ }

pub struct FlagDef {
    pub flag: Flag,
    pub introduced_in: Version,        // first release carrying it (semver)
    pub stage: Stage,                  // Off | Beta | On
    pub default_on_in: Option<Version>,// set when stage becomes On; starts the removal clock
    pub owner: &'static str,           // board agent name: sdk-runtime, web, api, …
    pub scope: Scope,                  // Host | Project (2.4)
    pub apply: Apply,                  // Restart | Live (2.3a)
    pub gates_features: &'static [&'static str], // EngineInfo.features ids it controls (2.6)
    pub summary: &'static str,
}
pub const REGISTRY: &[FlagDef] = &[ … ];
pub const RETIRED: &[&str] = &[ … ]; // removed flags, kept for at least one major (2.3)
```
- **Stages.**
  - `off`: default disabled; experimental; not shown in the UI.
  - `beta`: default disabled; listed in the UI and docs as ready to try; an operator, or a project owner if 2.4
    is approved, may enable it.
  - `on`: default enabled; an operator may disable it, which is the kill switch.
- **Typed use only.** Code asks `flags.enabled(Flag::X)` on an immutable `FlagSet`. No string comparisons outside
  the parser. Gating sits at the **boundary**: route registration, node-kind admission, a spawn option, a UI entry
  point. Gate checks are not scattered through the logic.
- **Registry tests** (in wheel-core; they fail CI):
  1. names are unique and match `^[a-z][a-z0-9_]{2,47}$`;
  2. `introduced_in` ≤ the next minor of the workspace version (X.(Y+1).0), so a flagged PR can name the next
     release (§3.1) while a typo such as 9.0.0 still fails;
  3. `stage == On` ⇔ `default_on_in.is_some()`;
  4. **removal clock:** a flag with `default_on_in` two or more minor versions behind the workspace version fails
     the build with "remove flag X". Removal is mandatory, not best-effort.
  5. every `gates_features` id exists in the engine's `FEATURES`. This one is an engine-side test, because the list lives there.
- **Schema.** `export-schema` emits `docs/schema/flags.json`: the `Flag` enum, plus a `FlagState`
  `{ name, stage, enabled, introduced_in, scope, summary }`. Web generates a TS union from it, so a web gate on an
  unknown flag is a type error.

### 2.3 Resolution
Morgan's ruling: flags at host and project level are both fine, "as long as they can be changed in UI". So the UI
is the normal way to change a flag, and env is the break-glass layer underneath it. In order, with a later step
overriding an earlier one:
1. the registry default (from `stage`);
2. the **host-wide setting** saved through the UI by the deployment operator (2.4);
3. the **per-project setting** saved through the UI by the project owner (2.4);
4. **`WHEEL_FLAGS`** in the process env of **wheeld, wheel-host and wheel-api**: a comma-separated list of
   `+name` / `-name`, e.g. `WHEEL_FLAGS=+vm_drivers,-tool_mcp_exposure`.

Env is last on purpose. It is the **locked** layer: a flag named in `WHEEL_FLAGS` wins over both UI settings, and the
UI shows it as "set by deployment config", read-only. This way the kill switch still works when the API, its
database or the UI is the thing that is broken. A per-project setting can't re-enable a flag that env turned off.
Nor can it re-enable a flag that the host-wide UI setting **explicitly** turned off. Such a project opt-in is ignored
with a warning, like a narrow-form violation. If the host-wide setting is unset or on, projects behave as described
in 2.4, and a project opt-out of an `on` flag is always allowed. This rule only restricts.

Rules:
- **Unknown or malformed names are a startup error.** The process exits non-zero with a one-line reason, per the
  spawn contract. A typo in a kill switch must not silently leave a feature on.
- A name that appears twice is also an error.
- **Rollback must still start.** Three cases would otherwise refuse to start: a binary downgrade X.Y.b → X.Y.a
  while `WHEEL_FLAGS` names a flag introduced in X.Y.b; wheeld's automatic update rollback, with nobody present;
  and an upgrade past a flag's removal while `WHEEL_FLAGS` still names it. The rules for them:
  - the registry keeps `RETIRED` names (removed flags) for at least one major. A retired name is accepted with a
    startup warning and has no effect;
  - **a name introduced later than this binary** is the downgrade case. The registry cannot know it, so wheeld's
    auto-update rollback starts the previous binary with the operator's CURRENT `WHEEL_FLAGS`, minus only the names
    that binary does not know (each dropped name is warned). Every name it knows is kept, so a kill switch
    (`-name`) always survives a rollback. Only if even the filtered value is malformed does it fall back to the
    `WHEEL_FLAGS` value that binary last started with. At each successful start, the state store records only that
    value, the value a rollback replaced (so a restart after rollback can start again), and the binary's SHA, never
    any other env (the env carries the operator token and vault/engine keys). The rest of the env is rebuilt
    exactly as rollback does today. Tests cover rollback with a newer-flag env, a kill switch surviving a rollback
    (adversary, F3 review), and assert that the state store holds no other env value;
  - for a manual downgrade, the runbook says to edit `WHEEL_FLAGS` first;
  - a typo of a live name stays fatal.
- An `off`-stage flag *can* be enabled with `+`, so a feature can be tried on one deployment before it reaches beta.
  This is the operator's choice, and it is logged at startup.
- **Engines do not read their own env for flags.** The host (both backends) and wheeld's embedded runner pass each
  engine its resolved set in the spawn contract:
  - a new `WHEEL_FLAGS_RESOLVED` variable, normalised and canonical, listing every flag with `+` or `-`;
  - the engine refuses to start if a registry flag is missing from it, so host and engine can't drift on versions;
  - the docker arm's env allowlist gains exactly this one variable, and `docker_proxy/policy.rs` validates its VALUE
    the way it validates every allowed key: canonical format only (exact registry names, `+`/`-`, no repeats, every
    registry flag present). It is never just a key allowlist entry.
- The startup log prints the resolved set, one line, flag names only. Env changes are audited by that line; UI
  changes have their own audit event (2.4).
- **Stored UI settings are validated on write** against this binary's registry: unknown names are 400, and so is
  an `off`-stage flag in a project setting. On read at startup, a stored name this binary doesn't know (a newer
  flag after a downgrade, or a retired one) is ignored with a warning, never fatal. Only an operator-typed env
  value fails closed.
- **The narrow form is also enforced at resolve time.** The resolver that builds `WHEEL_FLAGS_RESOLVED` is the
  host's or wheeld's, and it does not trust values the API pushed. Under **this binary's** registry, a stored
  per-project setting applies only if the flag is `scope: Project` AND the setting is either an opt-in to a `beta`
  flag or an opt-out of an `on` flag. Anything else is ignored with a warning naming the project and flag.
  - Covered cases: a project opted in while X was beta, and X has since gone back to `off`, or the host was
    downgraded to a binary where X is `off`; or the flag's scope has become `Host`.
  - A test covers each case and asserts the stored setting has no effect.

### 2.3a Restart or live, per flag
Every `FlagDef` declares `apply`:
- **`Restart`** is the default, and the only allowed value for anything the engine, supervisor or host reads. Engines
  resolve flags once, at start, from `WHEEL_FLAGS_RESOLVED`.
  - When a UI change saves, the change is **pending** and the UI says so.
  - The save offers "apply now". For a project setting that restarts that project's engine; for a host-wide
    setting it is a rolling restart of every engine.
  - Restarts go through the existing drain, so no turn is killed.
  - `GET /v1/engine` keeps showing the running set until the restart, and the UI shows saved vs running.
  - On the host-wide admin page each flag shows `saved` (the API store), `effective` (what a restart resolves to:
    defaults + saved + env), and `running`: the API's own value for api/web flags, `null` for engine-side flags.
    Each project's engine reports its own running set, on its board and project panel.
  - Changing `WHEEL_FLAGS` itself needs a process restart (wheeld, host, API), as before.
- **`Live`** is allowed only for flags gated entirely in the API or the web, such as a UI entry point or an
  API-only route.
  - The API re-reads its stored settings through a cache with a **TTL of at most 5 s**. A write invalidates the
    cache only on the replica that took it, so with N API replicas, 5 s is the stated kill-switch latency for
    `Live` flags.
  - A test with two replicas on one database turns a flag off through replica A and asserts that replica B
    stops honouring it within the TTL.
  - A registry test rejects `Live` on any flag that appears in `gates_features` or is read by an engine-side crate.
- The UI shows each flag's `apply` mode before the operator saves.
- When the operator enables an `off`-stage flag host-wide from the UI, the save is labelled **experimental** and
  needs a confirmation. It is audited like any other change.

### 2.4 UI write paths (APPROVED by Morgan)
There are two owner-authenticated write paths. Both go through the **API layer**: wheel-api on Railway, or wheeld's
built-in API locally. Neither goes through an engine.

**Host-wide settings** (`scope: Host` or `Project`, any stage):
- Written only by the **deployment operator**, through a new check that returns **404** for everyone else.
  `require_operator` (`wheel-api/src/routes/external_identities.rs`) returns 403, so it is not reused as is.
  Who the operator is:
  - **wheeld:** the token-only owner account that `bootstrap_owner` creates on an empty store, i.e. the holder of
    the operator token.
  - **Railway wheel-api:** that store already has users, so there is no token-only account. The operator is the
    user id pinned in a new API env value, `WHEEL_OPERATOR_USER_ID`. It is never "the first user", an email match
    or a project owner.
  - While `WHEEL_OPERATOR_USER_ID` is unset, `/v1/admin/flags` is 404 for everyone on Railway, which fails closed.
    Env (`WHEEL_FLAGS`) still works there.
- Routes: `GET /v1/admin/flags`, `PUT /v1/admin/flags/:name {enabled: bool | null}`. `null` clears the setting
  back to the default.
- Stored API-side (Postgres on Railway, the wheeld store locally), pushed to the host as a new bearer-gated
  `PUT /host/v1/flags`, and persisted in host.db, so the host can resolve flags for engine spawns after a reboot
  without asking the API.

**Per-project settings** (narrow form, as approved):
- Only flags with `scope: Project`, and only an opt-in to `beta` or an opt-out of `on`. An `off`-stage flag stays
  operator-only.
- Written only by the project's **admin tier** (`Tier::Admin`, which can already rename and delete the project)
  through a dedicated route, `PUT /v1/projects/:id/flags/:name {enabled: bool | null}`. It mirrors the admin route,
  writes one audit row per call, and its extractor returns 404 below the admin tier.
  `PATCH /v1/projects/:id` is not used for flags: it keeps its existing tier-before-body 403 contract.
- Stored with the project record (API side → host `PUT /host/v1/projects/:id/flags`, §2.4a → host.db, or the wheeld store).
  Never in the project's own `wheel.db`.

**Both paths:**
- Every change writes an **audit event** `{ts, actor, scope, project?, flag, from, to, apply}` to a table on the API
  side, plus a request-log line. The UI shows the recent history beside the flag.
- The engine control plane, `/v1/cli/*`, the `wheel` CLI and MCP have **no** flag write route. The API's project
  proxy (`/v1/projects/:id/engine/*`) does not forward to any flag route either.

### 2.4a Push ordering between the API and the host (binding contract for F3 and F4)
A push replaces a whole layer, so a push that lands late must never overwrite a newer one. Otherwise a kill switch
turned off can be undone by an older "on" push, while the API reports success (QA S2 on F4 8d14915).

- **One generation counter, strictly increasing, never reset.** The API keeps a single persisted counter
  (a Postgres sequence on Railway, a row in wheeld's store locally). It shares one counter across every layer.
  - Every flag write bumps it in the same transaction as the setting, the audit row and the pending-push mark.
    That includes host-wide writes, per-project writes, and clears (`null`). A clear is just another generation.
  - A layer's generation is the counter value of the last write to that layer.
- **A push carries a consistent snapshot.** The layer's full contents and its generation are read in ONE
  transaction and sent together:
  - `PUT /host/v1/flags {"generation": n, "settings": {…}}`;
  - `PUT /host/v1/projects/:id/flags {"generation": n, "settings": {…}}`: a dedicated route that updates the flags
    layer of an EXISTING project record only. If no record exists it answers **404** and creates nothing. Flag
    pushes never go through `PUT /host/v1/projects/:id`, which creates or updates and carries the engine secret and
    vault key. A late flag push after a project's DELETE therefore cannot resurrect its record or its secrets, and
    a flag write never re-sends secrets. The API treats a 404 as "project gone" and clears that layer's pending
    push.
- **The host is the arbiter.** It stores the last applied generation per layer in host.db, in the same transaction
  as the layer itself. For an incoming generation `n` against the stored `g`:
  - `n > g`: apply it, and answer 200 `{"generation": n}`;
  - `n == g` with identical contents, compared canonically (as sorted maps, never as raw JSON bytes): an
    idempotent retry. Answer 200 `{"generation": g}` and change nothing;
  - `n == g` with different contents: 409 `generation_conflict`, logged as an error, since it should be impossible;
  - `n < g`: 409 `stale_generation {"current": g}`, and change nothing.

- **Reads (host bearer, as now).** The API needs the host's contents, not just its generations, so it can show both
  values of a diverged layer and offer "keep the host's settings":
  - `GET /host/v1/flags` → `{"generation": g, "settings": {…}, "env_locked": {…}, "projects": {"<project id>":
    {"generation": g, "settings": {…}}, …}}`: the host-wide layer, the env lock, and every per-project flags layer
    the host holds;
  - `GET /host/v1/projects/:id/flags` → `{"generation": g, "settings": {…}}`, or 404 if no record exists.

  A layer the host has never received reads as `generation: 0` with empty settings. The first real push is ≥ 1.
  A push without a generation is 400. There is no unversioned path. Generations are integers from 1 to 2^53 (safe
  in JSON). The host rejects anything outside that range with 400, so a buggy API cannot wedge a layer at i64::MAX.
  The API advances its counter with a checked add.
- **The API marks a push done only on an echo.** A layer counts as pushed only when the host's 200 echoes a
  generation ≥ the one sent.
  - A 409 `stale_generation` means superseded, not failed. The API clears its pending mark for that generation and
    re-pushes only if its own latest generation for the layer is newer than `current`.
  - `pushed: true` in any API response means "the host acknowledged this generation or a newer one". Nothing weaker.
- **The counter never goes backwards, even after a restore.** At boot, and before every push, the API reads the
  host's stored generations from `GET /host/v1/flags` (which returns `generation`, plus the per-project generations
  it holds) and advances its counter past their maximum. Otherwise an API database restored from an old backup
  would have every push rejected as stale, forever.
- **A restore is detected and surfaced, never silently reverted.** A host generation for a layer that is newer
  than anything in the API's store IS the restore signal: the store lost writes the host has. For each such layer
  the API:
  1. writes one audit row per flag that differs, with actor `system:restore`, `from` = the host's value and
     `to` = the store's value;
  2. logs one error-level line naming the layer;
  3. marks the layer **diverged** on the admin page (host-wide) or the project panel (per-project), showing both
     values;
  4. does **not** push automatically. The host keeps its newer contents, which stay in effect. The operator (or
     the project admin, for a project layer) chooses either "apply stored settings" or "keep the host's
     settings", which adopts the host's values into the store. Either choice is an ordinary write with a NEW
     generation from the advanced counter, never a resend of an old one, so the host accepts it.

     Routes: `POST /v1/admin/flags/resolve {"keep": "stored" | "host"}` (operator; 404 to everyone else) and
     `POST /v1/projects/:id/flags/resolve {"keep": "stored" | "host"}` (project admin tier; 404 below). Either
     answers 409 `not_diverged` when the layer is not diverged. Each choice is audited with the user as actor,
     then pushed under the normal echo rule. `resolve` is a static segment under `…/flags/`, so it joins `apply`
     in `wheel_core::flags::RESERVED`.
  5. The counter may have gaps (a Postgres sequence value is not rolled back with a failed write). Gaps are
     harmless under the `n > g` rule, and `docs/API.md` says so.

  While a layer is diverged, an **ordinary write** to it (`PUT …/flags/:name`) gets 409 `diverged`. Otherwise an
  unrelated write would silently re-push the store's whole layer, which is "apply stored settings" without anyone
  choosing it. The user resolves first. `WHEEL_FLAGS` stays the kill switch during that window, and `docs/API.md`
  says so.

  **"Keep the host's settings" adopts values only through the write checks** (adversary). Each adopted value goes
  through `check_host_write` / `check_project_write`: unknown names are dropped; project layers get the narrow form
  and the host-off cap; the host-wide layer gets the env lock. Every drop gets a warn line and an audit row.
  - The off-stage rule applies too. The resolve body takes `confirm_experimental: bool`, exactly as an experimental
    host-wide save does.
  - Without that confirmation, adopting `on` for an `off`-stage flag is dropped like any other failing value: warned,
    audited, and not adopted.
  - The store never ends up holding a setting a user could not write today.

  Env-locked flags are unaffected by any of this: `WHEEL_FLAGS` stays the real kill switch (§4.4) and wins over
  both stored layers.
- **Tests (F3 and F4 each carry their side):**
  1. Two concurrent pushes of the same layer landing out of order: the older gets 409 and the host keeps the newer.
     The final state is the newer snapshot, and the API reports pushed only for the newer. This includes the
     **one-replica** case: a write's own push racing a spawned background retry of the same layer in one process. Each
     write's API **response** is asserted (`pushed` is true only on an echo ≥ the generation sent), not just the host's
     final state.
  2. Clear-then-set and set-then-clear (the ABA case): the later generation wins, whatever order they arrive in.
  3. Retry of the same push (response lost): 200 with the same generation, and nothing changes.
  4. API counter behind the host (simulated restore): the API advances its counter past the host's maximum, marks
     the layer diverged and pushes nothing. The next resolve is accepted under the new generation.
  5. The host persists generations across a restart. After a reboot it still rejects an older push.
  6. Delete a project, then a late or retried flag push for it: 404, and no host record or secrets are recreated.
  7. A simulated restore produces the `system:restore` audit rows, the error line and the diverged state, and
     pushes nothing until a user chooses.
  8. A generation of 0, 2^53 + 1 or a negative number gets 400 from the host.
  9. An ordinary write to a diverged layer gets 409 `diverged` and pushes nothing.
  10. Resolve with keep=host, against env-locked and `off`-stage host values, both with and without
     `confirm_experimental`: only values that pass the write checks are adopted, and each drop is audited. Resolve
     with keep=stored pushes the store under a new generation.
  11. The store issues a generation the host already holds, with different contents (a write before the counter has
     caught up): the host answers 409 `generation_conflict`, and the API marks the layer diverged with
     `system:restore` rows and does not count it as pushed (adversary A1).

  The API's own counter has the same 1..2^53 bound: a checked add, where overflow is a 500 and never a wrap. Because
  every push first reads `GET /host/v1/flags`, a host outage makes every write answer `pushed: false` until the host is
  back. `docs/API.md` says so.

### 2.5 Exposure to clients
- `GET /v1/engine` (authenticated) gains `flags: [FlagState]`, the engine's resolved set. `/v1/board` includes the
  same list under `project.flags` so the board UI can gate without a second request.
- `GET /healthz` (API, host, wheeld; unauthenticated) gains only `version` and `build`, not the flag set. Flag
  states are operational detail, and an unauthenticated probe does not need them.
- Web gates on the server's answer, never on a `NEXT_PUBLIC_*` build variable. A Vercel rebuild must not be part
  of a rollback. Web-only flags are still in the registry, with `owner: "web"`, and the API serves them in
  `GET /v1/flags` (authenticated), resolved from its stored settings and its own `WHEEL_FLAGS`.
- Writes exist only on the two API routes in 2.4. No route, CLI command or MCP tool reads or writes flag state for
  an agent. Flags are not secret, though: where an agent can see `features`, a missing id may
  imply that a flag is off.

### 2.6 Relationship to `EngineInfo.features`
`features` keeps its meaning: "this deployment honours capability id X". A capability id whose gating flag is off
is **omitted** from `features`, exactly as `oauth_paste_code` is omitted under the API-key-only policy today.
Clients that only know `features` therefore gate correctly without learning about flags.

### 2.7 Data written while a flag was on
Turning a flag off must never make an existing board unloadable or destroy data:
- **Config fields.** Node configs `deny_unknown_fields`, so a flagged config field stays in the schema and in
  parsing regardless of the flag. **If a node has a flagged field SET and the flag is off, the whole node is inert.**
  It refuses to act and says why (`inert: flag <name> is off`, on the board and in its error). A node never runs with
  semantics that differ from its stored config. Ignoring the field instead would let a kill switch *remove* a
  restriction, such as an auth mode, an allowlist, a budget or a filter. A node whose flagged fields are all unset
  runs normally.
- **Node kinds.** A node of a flagged kind loads and shows as inert, the same way an unknown extension kind is
  inert today. It is never deleted.
- **Schema.** A flagged feature's migrations run whether or not the flag is on. They are additive (1.2).
- **Wires.** Creating a wire whose semantics a disabled flag provides is refused with `flag_disabled` (409, naming
  the flag). Existing wires of that kind stay stored, and the **engine's wire check denies them** (exit 3, naming
  the flag) for as long as the flag is off. Being shown as inert in the UI is not enough.

## 3. Process

Morgan's addendum governs: flags only "if necessary". This is a lightweight convention, not a framework.

1. **Flag only changes with real rollback risk.** Those are: a new feature or extension (node kind, harness,
   wire semantics, route or CLI command that agents or users will start depending on), or a behaviour change to an
   existing path (delivery, parking, spawn, scheduling). The author decides, and a reviewer may ask for
   a flag. A small additive change that is cheap to revert with `git revert` and a patch release does not need one.
   A flagged change ships at `stage: off` (or `beta` if it is meant to be tried at once), with `introduced_in` =
   the next release. The PR template gains one optional line: `Flag: <name>`.
2. **Never flagged:** bug fixes, security fixes, refactors without a behaviour change, docs, tests, CI. Changes to
   any §4.3 control are never flagged either: auth, wire enforcement, envelope escaping, secret redaction, sandbox
   and uid isolation, SSRF policy and tokens. They ship as reviewed changes.
3. **Graduation.**
   - `off → beta`: any release.
   - `beta → on`: only in a **minor** release, recorded in the CHANGELOG Flags section.
   - Removal: two minor releases after default-on, enforced by the registry test. The removal PR deletes the
     off-path and the flag variant. Removal is a minor bump.
4. **The off state equals the previous behaviour.** Each flagged PR carries a test showing that with the flag off,
   the changed boundary behaves as before the PR (for example: the route is absent, the `features` id is absent).
   The spawn argv/env check is **exact**: with the flag off, the child's argv and env are identical to before the
   PR, because that is where an off-path would leak a new capability. If the flag adds a config field or wire semantics, the test also shows that a
   node with the field set is inert and that an existing wire is denied by the wire check while the flag is off (2.7).
5. **Both states are tested.** `wheel_core::flags::testing::with_flags(&[(Flag::X, bool)])` builds a `FlagSet` for
   unit tests. Every test touching flagged code runs in both states, via a `for_each_state(Flag::X, |fs| …)` helper.
   - When the registry is non-empty, QA adds one CI job that runs the integration suite with every flag flipped
     from its default. It is one job, not a power set, and it does not exist while there are no flags.
   - Web: a `withFlags()` test util. Vitest covers both branches.
   - Coverage rules are unchanged; both arms count toward the 90 % floor.
6. **Kill switch runbook** (in `docs/operations/flags.md`, owned by sdk-runtime):
   - Railway: set `WHEEL_FLAGS` on the `wheel-host` (and `wheel-api`) service, then redeploy or restart. The host
     restarts engines one project at a time, with the existing drain, so no turn is killed.
   - VPS wheeld: edit `/etc/wheel/wheeld.local.env` (`wheeld.env` belongs to `install.sh` and is rewritten by it),
     then `systemctl restart wheeld`.
   - Verify with `GET /v1/engine` → `flags`.
   - The runbook also names the expected downtime.

## 4. Security rules

1. **Only operators and owners set flags.** Host-wide flags are set by the deployment operator, through the UI or
   process env. Per-project flags are set by the project owner tier, through the UI, and only in the narrow form of
   2.4. Agents have no route, CLI command or MCP tool to read or write them. A test calls every flag write route as
   a node token, a member, a guest and a non-owner, and expects 404 each time. Children are spawned with `env_clear` plus
   the platform allowlist, so `WHEEL_FLAGS` and `WHEEL_FLAGS_RESOLVED` never reach an agent, script or MCP child.
   A test asserts this for **every spawn path**: harness, script, program/MCP, builder child, the docker arm's
   container env (which carries only the validated `WHEEL_FLAGS_RESOLVED`, to the engine, never to its children)
   and wheeld's embedded runner.
2. **A security fix is never flag-gated.** A fix PR must not add a `Flag` variant, and PR review enforces this:
   adversary checks the PR template line on every fix.
3. **No flag may weaken a security control.** Wire enforcement, envelope escaping, secret redaction, auth, sandbox
   and uid isolation, SSRF policy and token handling are not flaggable, in either direction.
   - A flagged feature *adds* behaviour. Its off-path is the pre-existing, already-reviewed code.
   - If a flagged feature needs a new security control, the control ships unflagged, applied whether the flag is
     on or off, or the feature isn't flaggable.
   - The registry carries no "security" flags. Adversary reviews every new `FlagDef` together with its off-path.
   - **Isolation.** Task 26's vault isolation (V1–V6) ships UNFLAGGED; it is the baseline. A flag may only ADD
     isolation beyond the shipped baseline (for example the VM drivers FC0–FC4, `vm_drivers`), and its off-path is
     that baseline, never weaker.
4. **Failure mode is closed for env.** An unparsable `WHEEL_FLAGS` refuses to start. The process does not fall back
   to defaults, so a kill switch that failed to apply is visible as a failed deploy, not as a running feature. A UI
   write is validated before it is stored (2.3). Env locks a flag against the UI, so a compromised owner account
   cannot undo an env kill switch.
5. Flag states are not secrets, but they are not served unauthenticated (2.5).

## 5. Delegation (after the plan clears; one editor per path)

| Step | Owner | Paths | Depends on |
|---|---|---|---|
| F1 workspace version + `version.workspace`, CHANGELOG.md seed, version-consistency check | sdk (Cargo.toml), QA (check) | `Cargo.toml`, `crates/*/Cargo.toml`, `CHANGELOG.md`, `qa/contract/` | — |
| F2 registry, `FlagSet`, parser, test helpers, schema export | sdk-core | `crates/wheel-core/src/flags.rs`, `docs/schema/flags.json` | F1 |
| F3 resolution in wheeld and host (UI layers + env lock, narrow form re-checked at resolve time), `PUT /host/v1/flags` + host.db persistence with §2.4a per-layer generations (validates names and shape exactly as the resolver does, bearer or not), spawn contract `WHEEL_FLAGS_RESOLVED`, docker value check, `/v1/engine` + board exposure (running vs saved), `features` filtering, apply-now restart via drain, child-env test, runbook; the engine's decode path treats `Live` flags as always off (debug_assert if one is queried), so engine code cannot come to depend on one; the project panel shows "disabled by operator" when a host-wide explicit off caps an opt-in | sdk-runtime | `crates/wheeld`, `crates/wheel-engine` (incl. host), supervisor, `docs/operations/flags.md` | F2 |
| F4 API: stored host-wide + per-project settings, the §2.4a generation counter and echo rule, `/v1/admin/flags` (operator: 404 check, `WHEEL_OPERATOR_USER_ID` compared to the authenticated user id as an exact string, never parsed leniently because jwks ids are not uuids, and an empty value counts as unset), `PUT /v1/projects/:id/flags/:name` (admin tier, 404 below), audit table, `Live` flag cache, `/v1/flags`, healthz version, push to host | api | `crates/wheel-api`, `docs/API.md` | F2, F3's host route |
| F5 UI: flags page (operator) and project flags panel (owner) with stage, apply mode, env lock, saved vs running, history; gating from server flags; `withFlags` util | web | `web/` | F3, F4 |
| F6 PR template line, CHANGELOG lint, flag matrix CI job; lint that wheel-core's `testing` feature is enabled only from `[dev-dependencies]` | qa | `.github/`, `qa/` | F2 |
| F7 `WHEEL_UPDATE_TRACK=tags` (reachable-from-main, tag→SHA pinning, optional signature check), rollback with the current `WHEEL_FLAGS` minus unknown names (last-start value only if malformed) + binary SHA only (no other env stored) | sdk-runtime | `crates/wheeld/src/update/` | F1 |
| PROTOCOL.md sections for flags and versioning | sdk | `docs/PROTOCOL.md` | F3 |
| Tagging and release PRs | pm | tags, `pm/release-*` | F1 |

The first release under this process is v0.2.0, cut from dev after F1–F3. Flags are not retrofitted onto shipped
features; F2 starts with an empty registry, except for any feature still unreleased on dev at that point.

## 6. Decisions and open questions

Decided:
- Per-project overrides: approved by Morgan in the narrow form (2.4).
- Host-wide and per-project flags are both editable in the UI (Morgan). Env stays as the locked break-glass layer.
- First tag v0.2.0 (Morgan: "we don't have an RC yet"). 0.x breaking changes bump the minor; v1.0.0 when Morgan
  declares PROTOCOL/API stable.
- Env name `WHEEL_FLAGS` (PM).
- Removal window: 2 minor releases after default-on (PM).
- The repo is public, so `cargo install --git` needs no credentials (PM, verified via the API).

- Rulesets `release-tags` and `protect-main` are in place (1.3).

Open:
1. **(Morgan, optional)** Signed release tags, with the key pinned in wheeld.
