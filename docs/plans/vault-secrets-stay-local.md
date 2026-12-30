# Task 31: vault wires are `read` or `inject`

Owner of this plan: sdk. Status: draft for adversary review. Base: `main` 9da695c.

This replaces the earlier broker/proxy plan (f7c566a and its amendments), which PM withdrew on 2026-12-29 after
Morgan rescoped the task.

## 1. Goal

Morgan: "agents shouldn't be able to directly access secrets, like with an echo or something similar. When a vault
is wired to an agent, the wire should be set to read if that agent can read anything from source, and if it's set to
inject, the user picks which environment variables get injected into that process' individual environment."

And on the env caveat: "Anything accessible in an agent's env is presumably compromised anyway."

So:
- The goal is **least privilege per wire**.
- It is not secrecy from the AI provider. Anything in an agent's environment is readable by the agent, through
  `echo` or `/proc/self/environ`, and so by its provider. The UI says so plainly.
- Dropped: the provider proxy, the git proxy, the outbound filter, per-harness scrubbers, the Codex capture run and
  the dependency on task 26 V1–V3.

Morgan's intended setup: "this allows users to only point inference credentials at their agents while restricting
other secrets/vaults to be injected other places, like tools, where the secret never enters transcript at all."
- An agent gets `inject` on an inference-credential vault only.
- Every other secret goes to a non-agent consumer through `inject`: a tool node, a script or an MCP server.
- The UI makes that the obvious path (§5).

## 2. Model

### 2.1 Who can take a vault wire

| From | Wire to a vault today | `read` mode | `inject` mode |
|---|---|---|---|
| agent | `read` | env + `secret get` (today) | selected keys as env vars; no `secret get` |
| script | `read` | env + `secret get` (today) | selected keys in the script's process env; no `secret get` |
| tool | `read` (vault fills) | fills may reference any key (today) | fills may reference only the selected keys; nothing reaches a process env, because the engine makes the request |
| mcp | none | not offered | **new matrix cell** `mcp → vault (read)`, `inject` only: selected keys in the MCP server's process env |

- The `mcp → vault` cell is a contract change; PM owns the matrix line.
- It takes effect when MCP nodes are attached to harnesses, which is not built yet. Until then the wire can be drawn,
  and the inspector says "used once MCP servers are attached".
- **Honest limits, stated in the UI:**
  - A **tool** keeps the value inside the engine. It reaches a transcript only if the upstream echoes it, and the
    executor already masks fill values in responses.
  - A **script** runs as its own engine-spawned process. Its value reaches the calling agent only if the script
    prints it.
  - An **MCP server** runs under the agent's harness, so the agent can read that process's environment. Injecting
    into MCP limits what the server sees; it does not hide the value from the agent.

### 2.2 Modes

`read` is exactly today's behaviour: every key of the vault is exported into the env at spawn, under its own name,
**and** `wheel secret get` works for every key. Nothing about `read` changes.

A vault wire from an agent, script or tool gains a **mode** (an mcp → vault wire is always `inject`):

| Mode | `wheel secret get` / MCP `secret_get` | Env at spawn |
|---|---|---|
| `read` (default; today) | allowed for every key of the vault | every key, under its own name (today) |
| `inject` | refused: exit 3, "vault <v> is wired as inject: its values are given only as environment variables" | only the selected keys, each under its own name or a chosen env var name |

- Schema: `Wire` gains `inject: Option<Vec<InjectKey>>`, where `InjectKey = { key, env?: String }`.
  - `None` means `read` mode.
  - `Some(list)` means `inject` mode. An empty list is valid and injects nothing.
  - It is valid only on agent/script/tool/mcp → vault `read` wires and is rejected anywhere else, with a named
    reason, on create, update and apply.
  - An mcp → vault wire without `inject` is refused.
  - On a tool wire, `env` names are refused, since there is no env. The list only limits which keys fills may name,
    and a fill naming an unselected key is refused when the tool is saved or imported. That is the early error. The
    control is at **call time**: the wire can be drawn or narrowed after the tool is saved, so each call resolves
    only selected keys and fails naming the key otherwise.
  - **Engine-side uses over an agent's wire are limited the same way.** A workspace `git.vault_ref` resolved
    through an agent's `inject` wire must name a selected key. Otherwise the start fails naming the key. `inject`
    never lets a node use more than it lists. Endpoint bearer auth has its own endpoint → vault wire and is
    unchanged.
- **Env var names.** The *effective* name of an injected key is its `env` if given, otherwise the key itself. Every
  effective name must match `^[A-Z_][A-Z0-9_]*$`. It may not be a name the engine sets or relies on, nor one that
  changes how a process loads code, where its traffic goes, or what TLS it trusts. A collision could silently
  redirect isolation the engine sets up (`CLAUDE_CONFIG_DIR`, `WHEEL_TOKEN_FILE`) or where a credential is sent.
  The list applies to effective names in **both** modes. A `read` wire's raw key names count, because board
  apply or a third-party `wheel.toml` or template can carry mappings someone else chose.
  - Refused at wire create/update and apply, with a named reason. At vault `PUT`, a reserved raw key is refused
    only while an agent or script holds a `read` wire to that vault (MCP wires are inject-only). A key that only a tool reads, or
    that is injected under a safe name, can be stored (e.g. a key `GIT_TOKEN`
    injected as `FORGE_TOKEN`; the reserved name itself is never an env name).
  - Re-checked at spawn: a reserved name that reached storage anyway is skipped there, and the inspector names it.
  - Engine-set variables are applied **after** vault variables at spawn, so the engine always wins even if the list
    grows later while old wires persist.

  Reserved:
  - **engine-set:** `PATH`, `HOME`, `USER`, `SHELL`, `TMPDIR`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `CARGO_HOME`,
    `RUSTUP_HOME`, `IS_SANDBOX`, `CLAUDE_CODE_OAUTH_REFRESH_TOKEN`, `CLAUDE_CODE_OAUTH_SCOPES` (set on the
    login-refresh child), every name in the spawn's inherited-env allowlist (`spawn::INHERITED_ENV`), every other
    name any crate sets on a child (the 3c scan covers all of them), and anything starting with `WHEEL_`;
  - **code and config loading:**
    - anything starting with `LD_`, `DYLD_`, `NODE_`, `PYTHON`, `PERL5`, `GIT_`, `SSH_` or `MALLOC_`;
    - `PERLLIB`, `RUBYOPT`, `RUBYLIB`, `JAVA_TOOL_OPTIONS`, `_JAVA_OPTIONS`, `BASH_ENV`, `ENV`, `IFS`,
      `SHELLOPTS`, `GLIBC_TUNABLES`, `GCONV_PATH`, `LOCALDOMAIN`, `HOSTALIASES`, `RES_OPTIONS`;
  - **CA and traffic routing:**
    - `SSL_CERT_FILE`, `SSL_CERT_DIR`, `CURL_CA_BUNDLE`, `REQUESTS_CA_BUNDLE`, `NODE_EXTRA_CA_CERTS`;
    - every `*_PROXY` (and lower-case `*_proxy`, which the pattern already excludes);
    - `ANTHROPIC_BASE_URL`, `OPENAI_BASE_URL`.

  One inject list may not hold the same effective name twice.
- **One name, one source.** This is judged per node, over the union of every `read` wire's raw key names, every
  `inject` wire's effective names, and the engine-set names.
  - A collision is refused at wire create/update and at vault `PUT` (adding a key that collides through a `read`
    wire), with a 409 naming both vaults and the name. That extends the existing `ambiguous_credential` 409 to every
    name.
  - A start that finds one anyway is refused with that reason; this is the backstop.
  - Separate processes (an agent and its MCP server) have separate envs, so no cross-node rule is needed.
  - This extends today's ambiguity rule for credential keys to the *effective* env name: a key injected as
    `CLAUDE_CODE_OAUTH_TOKEN` counts as that credential.
- **Session conversion keys on the vault key.** A `CLAUDE_OAUTH_SESSION` vault key always becomes its access token,
  whatever env name it is injected under (default `CLAUDE_CODE_OAUTH_TOKEN`). The whole session, refresh token
  included, never lands in env.
- **Missing keys.** A selected key the vault does not hold is skipped at spawn. The inspector marks it "not in the
  vault". The spawn does not fail.
- **Harness credentials.** Auth detection (`GET auth` → `mode:"env"`), the fallback vault and the ambiguity rule look
  at the effective env names a node will receive from both modes, not at raw vault keys over `read` wires.
  - Auth detection counts only keys the vault actually holds, not the selection. A selected but missing credential
    reads as not authenticated rather than `mode:"env"`.
  - A fallback vault reached over an `inject` wire may supply only its selected keys.
- **`wheel secret list`** (names only): on a `read` wire, every key name. On an `inject` wire, only the selected
  keys.
- **Scripts.** Same rules, applied to the script child's env at each run.
- **A script's access doesn't pass to its caller** (adversary ruling on script laundering). Before `wheel run`, or
  an endpoint → script response, returns, the engine masks stdout, stderr and the exit message. It replaces every
  value the script can read that the caller cannot. The caller can read a value if it holds a `read` wire to that
  vault, or an `inject` wire selecting that key.
  - Matching covers the raw value, base64 (standard and URL-safe, all three alignments), hex, reversed,
    URL-encoded and whitespace-free.
  - Values derived from caller-supplied args go through the same scan.
  - This is a backstop for a script that echoes by mistake. Scripts stay a broker: a script that uses a key and
    returns only a result is the intended pattern, so a caller without its own wire is not refused.
  - The script inspector says "values are masked from callers that can't read them".
  - **Condition, binding when §3e place/update/grant land:** an agent must not change the source, config or wires
    of a script that holds vault access the agent lacks, nor grant vault access to a script it owns. Otherwise
    laundering becomes a three-line script. A script on an `inject` wire gets the selected keys in its process env, and `wheel secret
  get` is refused with its own token.

## 3. Kept from the earlier plan (cheap, and they matter)

- Vault values stay off `/v1/board`, logs and transcripts (exact-match redaction, as today).
- Error strings name keys, never values.
- The agent inspector lists which env vars come from which vault and key, and the mode of each vault wire.

## 4. Migration and changes

- Existing wires stay `read` (`inject` absent), so nothing changes on upgrade. New wires default to `read`, which
  matches today.
- **Updates never widen by omission.** On wire create/update and in apply:
  - an absent `inject` field leaves an existing wire's mode unchanged;
  - only an explicit `null` switches it to `read`.

  A re-POST, an apply or an older client that omits the field can't turn an `inject` wire into `read`.
- The mode and key list are set through the control plane, and by board apply and `wheel.toml` import, which carry
  the field.
  - `POST /v1/wires {from,to,type,inject?}` creates a wire, in `inject` mode if the field is present, otherwise
    `read`. A `POST` with `inject` for a wire that already exists gets 409 `wire_exists` and changes nothing.
  - `PATCH /v1/wires {from,to,type,inject}` changes an existing wire's mode. An absent field means no change, and
    an explicit `null` means `read`. It gets 404 `wire_not_found` if the wire is gone, so a delete followed by a
    late save can't re-create it.
  - Both run validation and the cascade in one transaction.
  - Agents cannot change it: no CLI or MCP route sets it, and a `wheel grant` creates a `read`-mode wire only from a
    `read`-mode wire.
  - Granting from an `inject` wire creates an `inject` wire with a subset of the grantor's keys under the grantor's
    exact names. The grantee never chooses names, and the result is never `read`.
  - **Narrowing cascades.** When the operator narrows a wire (read → inject, or drops keys), every wire granted from
    it is clamped to the intersection, or removed if nothing is left, in the same transaction.
  - The agent `wheel grant` is not on `main` yet. These rules bind when it lands.
  - CLI, MCP and grant request bodies have no `inject` field and reject unknown fields, so a `/v1/cli/*` body
    carrying `inject` is a 400, logged as a denial, not ignored.
  - The builder applies boards only with operator authority. An agent cannot drive the builder to an apply.
  - Setting or changing a mode needs the same API tier as wire create, and no lower tier can change a mode through
    a partial update. api confirms this in I4.
  - `secret get` / `secret_get` refusal is enforced in the engine by wire mode, so one check covers the CLI, MCP and
    script tokens.
  - `place`, `wheel.toml` import, board apply and the builder all go through the same validation as a direct wire
    create. None of them can produce a wire stronger than its caller's authority allows.

- **Release note (behaviour change to `read`).** Reserved names are now refused as `read`-mode raw keys at vault
  PUT (while a `read` wire reaches that vault), and skipped at spawn if already stored. This includes loader and traffic names such as `HTTPS_PROXY` and
  `NODE_EXTRA_CA_CERTS`. An operator who set a proxy or CA through a vault loses it on upgrade. The inspector names
  each skipped key, and the CHANGELOG `Changed` section says so.

- **Rollback floor (PM ruling, 2026-12-29).** The db carries no schema version, so an older engine reads an `inject`
  wire as `read`: full env plus `secret get`. A release note is not enough, so the newer binary's update/rollback
  driver (wheeld, sdk-runtime) enforces a floor, before it stops the running engine:
  - The floor version is a code constant: the first inject-aware release. If the target version can't be
    determined, it counts as below the floor.
  - Below the floor, the rollback is refused while any project on the host has a wire with `inject` set. An
    unreadable project db counts as having one (fail closed).
  - The refusal names the floor and target versions and, per project, the affected wires by node name (never
    values).
  - Override only by an explicit flag on the rollback command. It prints the affected wires and records an event
    with the actor. No env var or config default can make it implicit.
  - Residual: a rollback outside the driver (deploying an old image by hand) is not covered. Operator procedure
    only.

- **Changing a running agent's selection.** Engine-side gates (`secret get`/`list`, tool fills, workspace
  `vault_ref`) read the current wire on every call, so a mode or selection change applies to them at once. A child's
  env is fixed at spawn, so the engine parks a running agent after its current turn (no mid-turn kill, one stdin
  writer). The next delivery resumes the session (context kept) with the new env. The inspector shows "applies
  after the current turn" until then. Values a running child already received can't be recalled: narrowing stops
  future access, not knowledge already held.
  - The trigger is any change to a node's effective vault env, not just the edited wire: a mode or selection
    change, cascaded grantees, a grantor's deletion, a vault key delete, and a `PUT` that changes or rotates a key
    the node receives. After rotating a leaked token, the agent stops holding the old one once its turn ends.
  - Parking ends the agent's MCP server processes too; they restart with the new env.
  - A turn that never ends keeps the old env until the existing turn and budget limits end it. `stop` is the
    operator's immediate option, and the inspector offers it next to "applies after the current turn".

## 4b. Scope (what "per node" means)

Every child in a project currently shares one uid. Without task 26 V3 (a nested Landlock layer per child), a sibling
agent can read another agent's injected env through `/proc/<pid>/environ`.

So `inject` selects keys **per node only on drivers where task 26 V3 holds**, and **per project** otherwise. On
today's drivers that means: "other agents, scripts and MCP servers on this board can read it until per-node
isolation lands". The inspector and §2.1 say this in those words.
- Today's `read` has the same exposure, so this is not a regression. The plan does not depend on V3 and does not
  claim more than that.
- PM ruled this in writing (2026-12-29: inject is per-node only where V3 holds, per-project until then), and task 26
  V3 stays on the roadmap for it.

## 5. UI (web)

- The UI **creates** a drawn vault wire in its intended state, so a wire is never live in a mode the user didn't
  see:
  - agent → vault: `inject` with the recognised inference keys the vault holds, possibly `[]`;
  - script → vault and mcp → vault: `inject: []`;
  - tool → vault: `inject` with the keys the tool's existing vault fills already name.

  The inspector then opens on that saved state.
- When a vault wire is drawn **to an agent**, the inspector shows `inject` with the
  inference-credential keys it recognises (`CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_API_KEY`, `CODEX_API_KEY`,
  `CODEX_AUTH_JSON`).
  - `read` is one click away, with its wording below.
  - The engine default for API/apply stays `read`, so existing callers are unchanged.
- For other keys on an agent wire, the inspector suggests "give this secret to a tool or script instead".
- When a vault wire is drawn to a **tool, script or MCP** node, the inspector opens on the key picker.

The wire inspector has a mode switch, with plain wording:
- **Read**: "this agent can read every value in this vault (`wheel secret get`), and all of them are in its
  environment".
- **Inject**: "only the selected values are put in this agent's environment. It cannot fetch others. Anything in
  its environment can be read by the agent and its AI provider."

Inject mode has a key picker with an optional env var name per key, and validation messages from the engine. The
agent inspector shows each injected env var with its vault and key.

## 6. Tests (QA updates the VAULT-* IDs)

1. An `inject` wire puts exactly the selected keys, under the chosen names, into the child env. Nothing else from
   that vault is present. A `read` wire behaves as today.
2. `wheel secret get` and MCP `secret_get` on an `inject` wire give exit 3 with the named reason. A `read` wire
   works.
3. Validation: `inject` on a non-vault wire is refused. A refused or invalid env name is refused. Two wires mapping
   one env name into a node give 409. A later key collision refuses the start.
4. Auth detection: a key injected as `CLAUDE_CODE_OAUTH_TOKEN` counts as authentication. A collision between it
   and another vault's credential is refused.
5. Migration: existing wires come out `read`. Export, import and apply round-trip the field.
3c. The engine-set list is a superset of every env name the supervisor and kernel actually set on a child. The test
    derives those names from the spawn code, not from a copy, so the list can't drift as the supervisor grows.
3b. Reserved names: a reserved name as a `read`-mode raw key is refused at vault PUT while a `read` wire reaches
    that vault (and stored when none does), and skipped at spawn. Engine
    variables win over vault variables at spawn. A vault PUT that creates a collision through a `read` wire gets 409.
4b. Fallback honours inject: a fallback vault over an `inject` wire supplies only the selected keys under their
    effective names. A selected but missing credential reads as not authenticated.
6. Grant: from an `inject` wire, the result is never wider than the grantor's: no `read`, and no key or name it
   lacks. Place, import, apply and builder go through the same validation.
6d. Narrowing a grantor wire clamps or removes the wires granted from it. A `/v1/cli/*` body carrying `inject` gets
    400.
6b. Omission: re-POSTing or applying an existing `inject` wire without the field leaves it `inject`. An explicit
    `null` makes it `read`.
6c. A `CLAUDE_OAUTH_SESSION` key injected under any name yields only the access token.
6a. Reserved names: each reserved name and prefix is refused as an inject name. A vault key with a reserved name on
    a `read` wire is skipped at spawn. `secret list` on an inject wire shows only the selected keys.
7. A script on an `inject` wire gets only the selected keys, and `secret get` is refused.
7a. A tool on an `inject` wire resolves fills only from the selected keys. A fill naming another key is refused at
    save/import. An `env` name on a tool wire is refused.
7a2. Narrowing a tool's inject list after save makes the next call naming a dropped key fail with that key named.
     A workspace `vault_ref` naming an unselected key fails the start.
7b. `mcp → vault` is accepted only with `inject`. Its keys reach the MCP process env once MCP attachment exists.
7c. Script laundering: an agent that can't read a value runs a script that can, and the script prints it. The agent
    receives no listed form of the value. A caller that can read the value receives it unmasked. A script that uses
    the value and returns a result works for both. When §3e lands: the agent cannot edit or re-wire such a script, or
    grant it vault access.
8. Redaction: a value from either mode never appears on `/v1/board`, in logs or in transcripts.
9. Rollback floor: refused with one inject wire, allowed with none, allowed to a target at or above the floor,
   override path lists the wires and records the actor, an unreadable db fails closed.
10. Live change: after narrowing a running agent, `secret get` of the dropped key is refused at once; the in-flight
    turn completes; the next turn's env lacks the key, and so does its MCP server's. The same park follows a key
    rotation by `PUT`, a key delete, and a cascaded grant clamp.

## 7. Milestones and owners

| M | Work | Owner |
|---|---|---|
| I1 | Schema (`Wire.inject`, validation, env-name rules), migration, kernel env selection, effective-name ambiguity and auth detection, grant rule | sdk-core |
| I2 | Spawn env (agents, scripts, builder), `secret get` / MCP refusal, control-plane route | sdk-runtime (builder: sdk-extensions) |
| I1b | Matrix cell `mcp → vault (read)`; tool-fill check against selected keys | sdk-core |
| I3 | Wire inspector mode switch and key picker (agent default: inject with inference keys), agent inspector env list | web |
| I4 | Apply/import carry the field; nothing else unless review finds something | api |

No flags: `read` is today's behaviour and `inject` is opt-in per wire.
