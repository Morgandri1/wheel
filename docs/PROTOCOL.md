# WHEEL — Engine protocol (v1)

**Owner:** SDK/Engine. **Consumers:** API (proxies), Web (renders), QA (asserts), ADVERSARY (attacks).
Authoritative for everything between the engine and the world. Where this doc and `ARCHITECTURE.md` disagree,
ARCHITECTURE wins and this is a bug — tell PM.

Types are generated from `crates/wheel-core` into `docs/schema/*.json`. **Those files are normative for JSON
shapes**; this document is normative for routes, semantics, ordering and errors.

---

## 0. Status of this version

**Implemented and pinned by tests:** the data model and wire matrix, the `<AgentPrompt>` envelope, the agent
preamble, delivery states and limits, the engine spawn contract, the control plane and CLI plane routes, agent
supervision (start/stop/park/resume, budgets, ephemeral context), ctx and table nodes, vaults, endpoints and
ingress, tool nodes, workspace materialisation, and the built-in MCP server.

**Documented here but NOT built yet.** This list exists because the failure we keep catching is a capability
that *reads* as present: a doc in the present tense, or a route that answers with a success shape, is
indistinguishable from a working feature until someone depends on it. Each of these is marked at its own entry
too — this is the index, not the only warning.

| Capability | State today | Milestone |
|---|---|---|
| `script` nodes — execution | The runtime and an operator-only route (`POST /v1/scripts/:id/run`) exist but are **gated off by default** (`WHEEL_SCRIPT_EXEC`); `trusted` runs them only under a uid split — see § Script nodes and § Per-node uid split. The AGENT-facing half is still entirely missing: no `POST /v1/cli/run`, and **no `wheel run` subcommand** (it exits 1, "unknown command"). The agent preamble already advertises it, so agents will try it and fail. | M2 |
| `chest` nodes — blob storage | Types, key normalisation and the sqlite index table exist; no blob I/O, no `/v1/chests/*` routes. All four CLI verbs answer an honest 400. | M2 |
| `mcp` nodes — per-node servers | `McpConfig` is validated and stored, but wiring `agent → mcp` attaches nothing to the harness. It is accepted and silently does nothing. The `--mcp-config` the engine passes is the built-in `wheel mcp-serve` server, unrelated to these nodes. | M2 |
| Size ceilings for the two above | `MAX_BLOB_BYTES` and `MAX_SCRIPT_OUTPUT_BYTES` are constants with no call sites. | with the above |

**Isolation: one uid per node under `wheel-host`, one uid per project under `wheeld`.** A project started by
`wheel-host` (process and docker backends) runs under a uid block: the engine as the block's base uid and every
agent, script and fetch child as its own uid (§ Per-node uid split). `wheeld` runs every child as the user `wheeld`
itself runs as (`isolation: shared_uid` on `GET /v1/engine`), where any node can still read any sibling's files.

---

## 1. Transport, auth and errors

The engine listens where `WHEEL_LISTEN` says (§7): `tcp://0.0.0.0:7000` in docker mode, `unix:///run/wheel/<id>/engine.sock`
in process mode. It is never exposed publicly — API → host → engine.

Three authentication realms, deliberately disjoint:

| Realm | Header | Credential | Reaches |
|---|---|---|---|
| Control plane | `Authorization: Bearer <WHEEL_ENGINE_SECRET>` | per-project, held only by the host | `/v1/*` except `/v1/cli/*` |
| CLI / agent | `Authorization: Bearer <WHEEL_TOKEN>` | per-node, rotated on every agent start | `/v1/cli/*` only |

**`/v1/cli/*` is the surface an untrusted process talks to**, so it is the one most worth having written
down. Every route below resolves the caller from its token, checks the wire, and answers `403 wire_denied`
(exit 3 at the CLI) rather than pretending the target does not exist. `ctx/clear` takes no target because
an agent may only clear its OWN context: one that could clear a peer's could erase what that peer was told
without leaving a trace in either transcript.
| Ingress | none | — | `/ingress/*` only |

**The engine secret is never in a child process's environment.** A node token identifies exactly one node and is
the whole basis of that node's authority: the engine resolves token → node → wire set on every call. Tokens are
32 random bytes, stored in sqlite as a SHA-256 hash, and invalidated when the agent stops.

`GET /healthz` needs no auth and returns `200` — the host's readiness probe (§7).

```jsonc
{
  "ok": true,                  // ALWAYS true while the process serves. See below.
  "stalled": [                 // always present; [] when there is nothing to say
    { "agent": "<uuid>", "queued": 3 }
  ],
  "version": "0.1.0",          // CARGO_PKG_VERSION, compile-time
  "build": "a1b2c3d…"          // the commit this image was built from, or "unknown"
}
```

**`ok` is a liveness claim and nothing else, and it never goes false because an
agent is stalled.** The host restarts a sandbox whose `/healthz` fails (§4b), so
a stalled agent reported as unhealthy would restart the whole engine — killing
every OTHER tenant's agents because one is wedged, and re-queueing the same
stuck work on the way back up. The stall is therefore a separate field with a
different consumer: visible to anything that reads the body, fatal to nothing
that acts on the status code (PM ruling, 2026-09-07).

**`stalled` lists agents holding work nothing is coming for**: a message queued
longer than the startup deadline (`WHEEL_STARTUP_DEADLINE_SECS`, default 60),
while the agent is neither transitional nor mid-turn. Three states report NOT
stalled and each is a healthy one that a naive check would flag:
  - **freshly queued** — in flight, not stranded;
  - **mid-turn** — the agent holds a `delivered` message, so the queue behind it
    is waiting its turn;
  - **starting / parked / stopped / needs_auth / budget_exhausted** — not failing
    to deliver, just not delivering. `starting` is judged by the startup deadline
    instead, so the two do not disagree.
  - **rate_limited** — waiting for its usage window (§5c), until its own `resume_at`
    has passed by more than the deadline. Then its resume timer was lost, and it is
    named with reason `rate-limited past its resume time`.
A stall report that names healthy agents is one an operator learns to ignore,
which is the failure it exists to prevent.

**`build` is how you confirm a deploy.** Read it off the RUNNING engine rather
than inferring from an image tag, a merge, or a CI run — each of those describes
an input that may not be the one serving traffic. `unknown` means nothing
stamped this build, and must not be read as anything else.

### Error body

Every non-2xx response from every route:

```json
{ "error": { "code": "wire_denied", "message": "no wire from planner to secrets (need: read)" } }
```

| code | HTTP | Meaning |
|---|---|---|
| `unauthorized` | 401 | Missing/invalid bearer for the realm. |
| `wire_denied` | 403 | Caller's node has no wire to the target granting the required type. |
| `not_found` | 404 | No such node/row/blob/message. Also returned instead of 403 where existence itself is sensitive. |
| `name_taken` | 409 | A node with that name already exists in this project. |
| `invalid` | 400 | Failed validation (name charset, config, path, SQL, limits). `message` says which. |
| `too_large` | 413 | Exceeded a §6 limit. |
| `conflict` | 409 | Illegal state transition (e.g. `auth/complete` for a finished session). |
| `harness_error` | 502 | The agent's CLI failed in a way the engine could not recover. |
| `timeout` | 504 | Script/query exceeded its deadline. |
| `conflict`/`expired` | 409 | `auth/complete` with no login in flight, an expired one, or a superseded `session`. |
| `ambiguous_credential` | 409 | Two vaults an agent can read supply the same key. Names both vaults and the key. |
| `config` | 503 | The engine cannot do this because of how it was STARTED (e.g. no `WHEEL_VAULT_KEY`). Names the variable. Not the caller's fault and not retryable without an operator. |
| `agent_running` | 409 | Rename of an agent that is running or starting. Stop or park it first. |
| `internal` | 500 | A fault in the engine. Anything else is a code above; a 500 is a bug worth reporting. |

**Every error response carries a body**, always the same shape — there is no code that returns a bare
status. Clients can render `error.message` verbatim for every one of them:

```json
{ "error": { "code": "wire_denied", "message": "no wire from worker to secrets (need: read)" } }
```

`wire_denied` is also emitted as a `wire.denied` WS event so denials are visible in the UI and to QA/ADVERSARY,
not silent.

---

## 2. Control plane (`/v1/*`, engine-secret bearer)

### Engine discovery

| Route | Response | M |
|---|---|---|
| `GET /v1/engine` | `EngineInfo` | M1 |
| `GET /v1/primitives` | `PrimitiveSummary` | M2 |

`GET /v1/primitives` names the *implementations* this build carries, across the
four primitives and the derived elements: the agent source kinds, the program
languages a `script` node can run, the packet codecs and socket dialers in the
registry, and a count of each derived node (databases, secrets, contexts, stores,
endpoints). Where `/v1/engine` names the *protocol* capabilities this deployment
honours, this names the concrete set the registry holds — the engine runs on
extensions, so a client can see what a build actually carries rather than
assuming a fixed set.

```jsonc
{
  "agents": ["claude-cli"],          // source kinds with a driver
  "programs": ["python", "js", "ts"],// languages a script node can run
  "codecs": ["agent-prompt", "vec"], // packet codecs in the registry
  "dialers": ["tcp", "unix"],        // socket dialers in the registry
  "databases": 0, "secrets": 0, "contexts": 0, "stores": 0, "endpoints": 0
}
```

`EngineInfo` (`docs/schema/engine-info.json`) is how a client learns what this engine can do, as deployed,
before it sends anything optional. `features` can differ between two deployments of one build: see
`oauth_paste_code` below. Agent configs are `deny_unknown_fields`, so a field the engine does not know is
a `400`, not an ignored key: check `features` first.

```jsonc
{
  "version": "0.1.0",        // CARGO_PKG_VERSION, compile-time
  "build": "a1b2c3d…",       // the same stamp /healthz reports; "unknown" when unstamped
  "api_version": "v1",
  "harnesses": ["claude"],   // harnesses with a driver. codex is modelled but refused (M2), so absent
  "profiles": ["sandboxed"],
  "features": ["board", "wires", "…"]
}
```

- **Additive only.** A client ignores fields and feature ids it does not know. An absent id means the
  capability is not there: do not call its routes or send its fields.
- `harnesses` comes from the same predicate node creation and agent start use, so an advertised harness
  is never refused by either.
- Behind the API this is `GET /v1/projects/:id/engine/v1/engine`, behind the host
  `GET /host/v1/projects/:id/engine/v1/engine`: the ordinary engine proxy, with no route of its own.

| Feature id | What it guarantees |
|---|---|
| `board` | `GET /v1/board`, `POST /v1/nodes`, `PATCH`/`DELETE /v1/nodes/:id`, `PUT /v1/nodes/:id/content` |
| `wires` | `POST`/`DELETE /v1/wires` |
| `messages` | `POST /v1/agents/:id/send` |
| `inbox` | `GET /v1/agents/:id/inbox`, `GET /v1/agents/:id/inbox/:message_id` |
| `tables` | `GET /v1/tables/:id/rows`, `POST /v1/tables/:id/query` |
| `vault` | `GET /v1/vault/:id`, `PUT`/`DELETE /v1/vault/:id/:key` |
| `tools` | `POST /v1/tools/import`, `POST /v1/tools/:id/import`, `GET /v1/tools/:id/ops`, `POST /v1/tools/:id/call` |
| `ingress` | endpoint nodes answer on the public `/ingress/*` realm |
| `idle_parking` | `AgentConfig.idle_timeout_secs` (§5b) |
| `ephemeral_context` | `AgentConfig.ephemeral_context` |
| `budgets` | `AgentConfig.budget` `{max_turns?, max_usd?}` |
| `oauth_paste_code` | `POST /v1/agents/:id/auth/begin` answering `paste_code`, then `POST /v1/agents/:id/auth/complete`. Headless by construction: the engine never opens a browser, the client shows the URL and posts the code back. **Absent on a `WHEEL_HARNESS_AUTH=api-key-only` deployment**, where both routes answer `403 policy_denied` |
| `builder` | `POST /v1/builder/turns` (the Workflow Builder conversation, Server-Sent Events) and `GET`/`PUT`/`DELETE /v1/builder/credential` |
| `oauth_refresh` | The engine RENEWS a vault-held claude.ai login before it expires, so an 8-hour token does not become an 8-hour board. `GET /v1/agents/:id/auth` reports `refreshable: true`, the `expires_at` of the current token, and a `warning` when the last renewal failed. **Absent on `api-key-only`** |
| `interrupt` | `POST /v1/agents/:id/interrupt` exists on this build |
| `script_run` | `POST /v1/scripts/:id/run` exists on this build. **The route existing is not the same as a call succeeding**: it answers `503 config` on any deployment that has not proven per-node uid isolation (F007) — see § "Script nodes". This id promises the route, not that a call will run anything |
| `quota_parking` | the `rate_limited` status with `resets_at`/`resume_at` on `/v1/board`: a closed usage window requeues the in-flight message and the engine resumes by itself (§5c) |
| `credential_fallback` | `AgentConfig.fallback_vault`, a read-wired vault whose credential a spawn switches to once when the window closes (§5c) |
| `await_reply` | `POST /v1/cli/msg` `{await_secs, notify}` and `GET /v1/cli/sent`: the consuming turn's result comes back to the sender (§5c) |
| `primitives` | `GET /v1/primitives` exists on this build: the extension registry's contents (agent sources, program languages, codecs, dialers) and a count of each derived node |

Each id is held to its row by a test that calls the routes or creates an agent carrying the field
(`crates/wheel-engine/src/api/engine_routes.rs`). Advertising an id with nothing behind it fails the suite.

### Workflow Builder

| Route | Body → Response | M |
|---|---|---|
| `POST /v1/builder/turns` | `{mode, turns[], credential?}` → `text/event-stream` | M1 |
| `GET /v1/builder/credential` | → `{configured, kind}` | M1 |
| `PUT /v1/builder/credential` | `{api_key}` or `{setup_token}` → `{configured, kind}` | M1 |
| `DELETE /v1/builder/credential` | → `204` | M1 |

One transient `claude --print` per turn, holding no tools, no MCP and no node token, so its only
output is text (`docs/proposals/workflow-builder-completion.md`). `mode` is `new` or `improve`; in
`improve` the engine attaches **its own** board, redacted (mcp `env` values, imported tool specs,
agent runtime state), never a board supplied by the caller. `turns` is the conversation, last turn
the user's; at most 40 turns, 16 KiB each, 128 KiB in total.

`credential` chooses which of the project's own credentials the turn runs on — `{"source":"builder"}`
(the store above), `{"source":"agent","node":<uuid>}`, or `{"source":"vault","node":<uuid>}`. Exactly
one credential variable ever reaches the child, and a `WHEEL_HARNESS_AUTH=api-key-only` deployment
refuses an OAuth-shaped one at both the store and the spawn.

Frames: `delta {text}` as the answer streams, then either `done {text, boards}` — `boards` counts
`---START-WORKFLOW---` markers, so a client can tell when the contract's "exactly one board" was not
met — or `error {code, message}` with `code` one of `needs_auth`, `builder_error`, `timeout`,
`too_long`. Refusals *before* the stream opens are ordinary JSON: `409 needs_auth` (carrying
`sources`, the agents and vaults that could be designated instead), `403 policy`, `429 builder_busy`,
`400`, `413`. One turn at a time per project.

### Board

| Route | Body → Response | M |
|---|---|---|
| `GET /v1/board` | → `{ nodes: NodeWithState[], project: {id, name, capabilities} }` | M1 |
| `POST /v1/nodes` | `{name, type, config, position}` → `Node` | M1 |
| `PATCH /v1/nodes/:id` | `{name?, position?, config?}` (partial) → `Node` | M1 |
| `PUT /v1/nodes/:id/content` | `{markdown}` → `Node` | M1 |
| `DELETE /v1/nodes/:id` | → `204` | M1 |
| `POST /v1/wires` | `WireSpec {from,to,type}` → `204` | M1 |
| `DELETE /v1/wires` | `WireSpec` → `204` | M1 |

`GET /v1/board` is the only board read; it returns each node with its runtime `state` (agents only, for now).
**Vault values are never included** — a vault node returns only its `config.keys`.

Node creation validates, in order: name charset + reserved names (`user`, `wheel`, `system`, `engine`) + uniqueness;
config against its type; then side effects (create `t_<name>` for a table). *(The `chest/<id>/` directory is
NOT created — chest storage is M2.)*
A rename of a table node renames its sqlite table in the same transaction.

`DELETE /v1/nodes/:id` cascades: removes wires in **both** directions, drops `t_<name>`, stops a running
agent, and deletes that node's queued messages. *(Chest and script directories are NOT deleted — neither is
created yet; M2.)*

Wire creation is checked against the §3 matrix by `wheel_core::check_wire` — **the same function the API calls**,
so the two cannot disagree. Self-wires are rejected. Creating a wire that already exists is idempotent (`204`).

### Agents

| Route | Body → Response | M |
|---|---|---|
| `POST /v1/agents/:id/start` | → `{status, session_id?}` | M1 |
| `POST /v1/agents/:id/stop` | → `{status}` | M1 |
| `POST /v1/agents/:id/restart` | → `{status, session_id?}` | M1 |
| `POST /v1/agents/:id/clear` | → `{status, session_id}` — new session, prompt re-composed | M1 |
| `POST /v1/agents/:id/send` | `{body, reply_to?}` → `MessageReceipt` | M1 |
| `GET /v1/agents/:id/log?since=<seq>&stream=<s>&limit=<n>` | → `{lines: LogLine[], next: <seq>}` | M1 |
| `POST /v1/agents/:id/interrupt` | → `{status}` — cancels the in-flight turn | M2 |
| `GET /v1/agents/:id/inbox?since=<ts>&limit=<n>` | → `{messages: Message[]}` | M1 |
| `GET /v1/agents/:id/inbox/:message_id` | → `Message` (exact original body) | M1 |

**`start` is idempotent** (§3c#13): starting a running agent is a no-op that returns the existing `session_id`.
The supervisor holds a per-agent mutex across spawn, so concurrent starts cannot race into two processes.
**A message never starts a process** — it enqueues.

**The unix socket admits only its own uid and root.** In process mode the socket is the tenant boundary, so
it carries two locks: mode `0600` in a `0700` directory (who *may* connect) and a `SO_PEERCRED` check on every
accepted connection (who *did*). Anything else is closed immediately and logged with the peer's uid and pid.
Root is admitted because the host proxies API traffic through this socket and runs privileged in process mode.
The second lock exists because the first is a file permission, and file permissions are lost to umasks, chmods
and restored backups; verified in a container by deliberately making the socket `0666` in a `0777` directory
and confirming another uid is still refused.

**A dead child is reaped, and a start after a failure really starts.** The supervisor owns the process, so it
is the only thing that decides an agent is no longer running: when the child's pipes close, its slot is
cleared, anything written to it that never ran a turn goes back to `queued`, its node token is revoked, and the
status settles (`needs_auth` / `error` / `stopped` — an exit with nothing on stderr is `stopped`, because that
is also what a clean shutdown looks like). Each spawn carries a run id, so a dying child never settles a slot
that already holds its replacement. Before this, a slot left occupied made every later `start` a silent
no-op — `200 OK`, no process — which is exactly the path an operator walks when authenticating for the first
time.

### Vault nodes — secrets, and credentials per account

```
PUT    /v1/vault/:id/:key   {value}   → {key, stored: true}   write-only
DELETE /v1/vault/:id/:key             → 204
GET    /v1/vault/:id                  → {keys: [...]}         NAMES only
GET    /v1/cli/whoami                      → {name, id, type, position, wires}
GET    /v1/cli/connections                 → {wires: [{peer, type, outgoing, semantics}]}
GET    /v1/cli/list                        → {agents: [{name, status, session_id, hosted_on}]}
GET    /v1/cli/ls[?node=<n>&prefix=<p>]    → {keyspaces} with no node, else {keys}
GET    /v1/cli/read?addr=<node>[/<row>]    → ctx markdown / table row  (chest blob: M2, returns 400)
POST   /v1/cli/write   {addr, value}       → upsert; ctx replace, table row  (chest blob: M2, returns 400)
POST   /v1/cli/rm      {addr}              → {node, row, removed}
POST   /v1/cli/query   {table, sql}        → {rows}   read-only, one table
POST   /v1/cli/msg     {to, body, reply_to?, await_secs?, notify?} → {id, sha256, bytes, state} (202)
                       with await_secs: + {outcome, result?, error?} (200)   §5c
GET    /v1/cli/sent?id=<id>[&wait=<secs>]  → the same outcome, for a message I sent   §5c
GET    /v1/cli/inbox[?id=<message id>]     → {messages} or one message, verbatim
POST   /v1/cli/ctx/clear                   → {node, cleared, status}   own context only
GET    /v1/cli/usage                       → {turns, usd, status, quota?, resets_at?, resume_at?, fallback_until?,
                                              max_turns?, pct_of_max_turns?, max_usd?, pct_of_max_usd?}   own agent only
GET    /v1/cli/tool?node=<tool>            → {tool, operations}  agent-fill fields only
POST   /v1/cli/tool   {node, op, args, curl?} → the call result, or the masked curl
GET    /v1/cli/mcp/tools                   → {tools} the MCP tool list for this node
GET    /v1/cli/secret?addr=<vault>/<key>   → {node, key, value}   wire-gated, agents
GET    /v1/cli/secret/keys?node=<vault>    → {node, keys}         wire-gated, agents
GET    /v1/cli/update                      → {update: UpdateNotice?}   what this deployment's updater would say
                                              right now (docs/proposals/auto-update.md); 403 update_disabled if
                                              WHEEL_AUTO_UPDATE is off
POST   /v1/cli/update                      → 202 {requested, already_requested, update} accepted/already queued;
                                              200 {requested: false, reason} nothing pertinent to update;
                                              409 update_refused if suspended (circuit breaker) or otherwise
                                              blocked; 403 update_denied for a non-agent caller (an endpoint can
                                              start a script, so a request from one would hand the internet a
                                              restart lever) — always targets the CI-green tip of main, never a
                                              caller-chosen ref
```

Values are encrypted at rest with AES-256-GCM under the project's `WHEEL_VAULT_KEY`, and each
ciphertext is bound to its vault id and key name — a row copied to another key or another node fails
to decrypt rather than quietly becoming that other secret. Values never appear on `GET /v1/board`,
in a log line, or in a transcript.

A key whose name is one of `CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_API_KEY`, `CODEX_API_KEY` or
`CLAUDE_OAUTH_SESSION` is a **credential**: it is exported into the child's environment at spawn, so
an agent with a read wire to a vault holding one is authenticated without anything being pasted into
the UI.

`CLAUDE_OAUTH_SESSION` is the odd one and the important one: it holds a **renewable claude.ai login**
— the CLI's whole credential object, refresh token included — and it is the only credential the
engine keeps alive by itself. It is never exported as-is. The child receives
`CLAUDE_CODE_OAUTH_TOKEN=<the access token>` derived from it, so for ambiguity the two occupy the
same slot and one vault may not hold both. Three rules follow, each enforced:

| | |
|---|---|
| `PUT /v1/vault/:id/CLAUDE_OAUTH_SESSION` | **403 `not_writable`.** A login enters a vault only through a sign-in the engine ran (`auth/complete` with `save_to_vault`). A login pasted from elsewhere has another live holder that will spend the same single-use refresh token, and the loser of that race has its store wiped by the CLI |
| `GET /v1/cli/secret?addr=<vault>/CLAUDE_OAUTH_SESSION` | **403 `not_readable`.** The refresh token stays with the engine; an agent holding one would be a second refresher, and a place to steal it from |
| renewal | one refresher per vault, serialised, ~30 min before expiry. Running agents move onto the new token at their next turn boundary | That is how one
project runs several accounts of the same provider — **one vault per account**, and an agent uses the
vault it is wired to. A vault-supplied credential wins over a pasted one: the vault is the thing the
operator can see and change on the board. `GET .../auth` then reports
`{authenticated: true, mode: "env", source: "<vault name>"}` — the name, never the value.

**Ambiguity is refused, never resolved.** An agent wired to two vaults that both define the same key
has no correct answer; resolving it would choose an account on the user's behalf and say nothing. It
is rejected in three places, because there are three ways to reach the same broken state:

| Where | Response |
|---|---|
| creating the second `agent → vault (read)` wire | `409 ambiguous_credential`, naming the key and both vaults |
| `PUT /v1/vault/:id/:key` adding a key another wired vault already supplies | `409 ambiguous_credential` |
| agent start | refused with the same reason — the only check guaranteed to run for a board restored from an export, or wired before this rule existed |

The rule covers **any** duplicate key, not only the three credential names: every vault key is
exported as an environment variable, so two vaults defining `FOO` is the same silent coin-flip. The
message says `ambiguous credential <KEY>` for a recognised credential and `ambiguous vault key <KEY>`
otherwise. Two *different* agents may of course use different vaults for the same key — the check is
per agent, or the multi-account feature would forbid itself.

Vaults are **read-only to agents** (§3e): `wheel secret get` and `wheel secret list` work, `set` does
not. An agent that could write a vault could rewrite the credential another agent runs as.

Secrets an agent can read are redacted from its log and transcript lines. That is
**accidental-echo protection, not a containment boundary** — an agent that can read a value can
transform it past any matcher. It exists because children print their own environment constantly.

### `run_on_startup` — parked, not running

An agent configured `run_on_startup` comes up **`parked`** at engine boot: logically on, no process (§2 —
`run_on_startup` starts them parked). It spawns when something is addressed to it, resuming its session
transparently. A board of twenty such agents therefore costs zero idle processes, which is the whole point;
the trade is explicit — **an agent that is never messaged never spawns.** Work queued while the engine was
down is not stranded by this: boot resumes exactly those parked agents that already have a queued message.

Every enqueue path goes through the supervisor's `deliver`, which resumes a parked agent before pumping, so
"queued to a parked agent" is never a message that waits forever.

### `ephemeral_context`

When a turn completes on an agent configured `ephemeral_context`, the engine discards the session and starts a
new one — system prompt and every wired `ctx` node re-injected — and only then drains the next queued message.
The stored session id is cleared *before* the restart, so the new child does not `--resume` the context that
was just discarded. `POST /v1/agents/:id/clear` (and `wheel ctx clear`) take the same path on demand; the two
are the same code, so they cannot drift apart.

`GET .../log` `stream` filter accepts `stdout | stderr | engine | transcript`. `transcript` is the exact bytes
the engine wrote to the child's stdin (§3c#10), exposed on this same route and as ordinary `log` events so the
UI needs no second subscription (agreed with Web, M2). `seq` is monotonic per agent and is the resume cursor.

**Who may read message bodies (finding 062).** The transcript, the inbox and the `message` event carry every
operator instruction, agent-to-agent message and webhook payload an agent was ever given. A **Guest** (the
`x-wheel-actor-tier` header; absent or unrecognised is Guest) may read only the bodies of messages they sent
(`on_behalf_of` equal to their `x-wheel-actor-id`); Prompter and Admin read all of them, byte-identical to
before. One predicate decides it, `may_read_bodies(tier)` in `api/actor.rs`.

| Surface | Guest |
|---|---|
| `GET .../log?stream=transcript` | `403 tier_required` — never an empty page |
| `GET .../log` (no stream, or another) | transcript rows omitted; `next` advances over the rows returned only |
| `log` events with `stream:"transcript"` on `/v1/events` | not sent (dropped, not edited; other tiers on the same broadcast still get them) |
| `GET .../inbox`, `.../inbox/:id`, `message` events | `body` is `[hidden: prompter tier or above]` for a message they did not send; `id`, `from`, `to`, `state`, `bytes`, `sha256` and timestamps are unchanged |

Residuals, stated rather than fixed: `stdout` is what the agent *said* and may quote an instruction back, and a
guest reads it by design; `bytes`, `sha256` and timing of a hidden body stay visible (metadata, no content); and
`state.last_error` on the board can carry harness text. The board itself — every `system_prompt` and ctx node —
is readable by a guest by design. A client must treat `stream=transcript` as tier-dependent.

### Auth (per agent node)

| Route | Body → Response | M |
|---|---|---|
| `POST /v1/agents/:id/auth/begin` | → `AuthBegin {mode, url, instructions, session}` (claude only) | **M1** |
| `POST /v1/agents/:id/auth/complete` | `{api_key?}` \| `{setup_token?}` \| `{code?}`, each with optional `save_to_vault` → `AuthStatus` | api_key **M1** · code/setup_token **M2** |
| `GET /v1/agents/:id/auth` | → `AuthStatus {authenticated, mode, account?}` | **M1** |
| `DELETE /v1/agents/:id/auth` | → `204`, forgets the stored credential | **M1** |

**`expires_at`** (RFC3339, omitted when absent) says when the stored credential stops working. It is
reported for `mode: "env"` (from the vault row the credential was stored on) and for
`mode: "oauth_session"` (from the harness's own store, which is the same file the child reads).

**`refreshable`** (`true`, omitted otherwise) says the engine renews this credential itself before
`expires_at`, so that deadline is not the operator's to meet — it is a renewable login in a vault
(`CLAUDE_OAUTH_SESSION`), and `expires_at` moves forward on its own.

**`warning`** (omitted when there is nothing to say) is what the operator must act on BEFORE the
credential stops working: today, that the last automatic renewal failed, naming the vault, the CLI's
own reason, and how long agents keep running on the current token. The same text arrives on
`/v1/events` as the agent's `node.state.last_error` while its status is unchanged, so a client shows
it without polling. When the token does lapse, readers park `needs_auth` with their messages still
queued — signing in again resumes every agent that reads that vault, not only the one that signed
in.

**Absent means durable OR unknown — those are not the same thing, and the engine will not guess.** A UI
must not render a deadline when the field is missing. When it IS present and in the past, the agent will
not start: `POST /v1/agents/:id/start` returns `needs_auth` with a `last_error` naming the vault and the
durable fix, and no child process is spawned — the operator sees the one status they can act on instead
of a harness failing on its first request.

**`mode` is `CredentialKind`**: `"api_key"` · `"oauth_token"` · `"oauth_session"` · `"env"` · `null` when
nothing is stored. It says what kind of credential the node holds, which is a different axis from `AuthMode` on
`auth/begin` (how one is *obtained*) — the two share a field name and nothing else.

#### Paste-code OAuth (`claude`)

Two calls with a **live child process between them**, which is the only real complexity in this flow:

1. `POST auth/begin` spawns `claude auth login --claudeai` in a **staging directory the engine made
   for this one login** — not the node's own `CLAUDE_CONFIG_DIR`/`HOME` — reads the authorize URL off
   its stdout and returns `{mode:"paste_code", url, instructions, session}`. The child is left alive,
   blocked reading stdin. The staging directory is why what the engine reads back afterwards is what
   the LOGIN produced: an agent is untrusted code whose HOME is its own config dir, so anything read
   back from there might be something the agent put there instead (ADVERSARY, credential-distribution
   rule).
2. The user opens the URL, signs in, and the Anthropic-hosted callback shows them a code. `POST auth/complete
   {code, session?}` writes it to that child's stdin and waits for it to exit.

The engine parses the URL by looking for `https://`, not for the sentence around it — the CLI's wording
("If the browser didn't open, visit: ") is cosmetic and has no contract behind it. Verified against the real
bytes of `claude 2.1.261`, which are pinned in a test.

`session` is optional but recommended: it stops a stale browser tab completing a login the user already
restarted. A second `auth/begin` kills the first child rather than leaking a process per retry.

A login that is abandoned — the common case, a user who signs in halfway and closes the tab — is collected
after **10 minutes** by a timer armed when it starts, so nothing has to call back in for that child to be
reaped. One timer per login rather than a sweep: an engine where nobody is signing in must not wake up to
discover that.

| Outcome | Response |
|---|---|
| success | `200 AuthStatus {authenticated:true, mode:"oauth_session"}` |
| no login in flight, expired, or superseded `session` | `409 {"error":{"code":"expired"}}` |
| the CLI rejected the code | `400` carrying **the CLI's own reason**, not a generic failure |
| the CLI never printed a URL, or never answered | `502` / `504` |
| the CLI exited 0 but wrote no credentials | `502` — success here would leave an agent that looks signed in and fails on its first turn |
| the deployment is `WHEEL_HARNESS_AUTH=api-key-only` | `403 {"error":{"code":"policy_denied"}}` from `auth/begin`, before any login child exists, and from `auth/complete` for `code`, `setup_token` or an OAuth-shaped `api_key` |

With `save_to_vault`, a login that carries a refresh token and scopes is stored as the vault's
`CLAUDE_OAUTH_SESSION` and the response reports `{"key": "CLAUDE_OAUTH_SESSION", "exports_as":
"CLAUDE_CODE_OAUTH_TOKEN", "refreshable": true, "expires_at": ...}`; it supersedes a bare
`CLAUDE_CODE_OAUTH_TOKEN` in that same vault. Without `save_to_vault` the login is installed into the
node's own config dir, which is the per-agent login: that agent refreshes it itself, and nothing is
shared.

`codex` signs in by device code, which is a poll rather than a submit; `auth/begin` on a codex node returns
`400` saying so rather than a paste-code envelope nothing can satisfy.

#### `setup_token` — the credential to prefer for a shared board

`auth/complete {setup_token}` takes a long-lived token from `claude setup-token`. It is a separate field
from `api_key` rather than a second spelling of it, because it **asserts durability**: a credential that
is not a `sk-ant-oat…` setup-token is refused here with a message pointing at `api_key` instead. The whole
reason to reach for this field is the promise that the credential will not expire underneath a board of
agents, and silently accepting a session token would break that promise where nobody would see it.

Stored as `CLAUDE_CODE_OAUTH_TOKEN`; `mode` comes back as `"oauth_token"`. Claude only — a codex node
takes `api_key` (`CODEX_API_KEY`).

**Operator flow for a board of N agents:** run `claude setup-token` once, then
`POST auth/complete {setup_token, save_to_vault: "<vault>"}` against any one agent that has a read wire to
that vault. Every agent wired to it authenticates with `mode: "env"` on its next start. No expiry, no
refresh, one text box.

`save_to_vault` works with all three credential fields.

#### Handing the credential to the rest of the board (`save_to_vault`)

`auth/complete` accepts an optional `save_to_vault: "<vault name>"`. After a successful login the engine
reads the credential out of that node's own store and writes it to the named vault as
**`CLAUDE_CODE_OAUTH_TOKEN`**, through the same encrypted, write-only path as `PUT /v1/vault/:id/:key` —
so the ambiguity rule applies and the value never appears on `/v1/board`, in a log, or in a transcript.
Every agent with a read wire to that vault then authenticates with `mode: "env"` on its next start, which
is how one browser round-trip authenticates a board of six agents.

**A credential that expires is REFUSED for a vault other agents read.** The spawn gate checks the vault's
expiry per agent, so one lapsed session credential in a vault with N readers stops all N at once — and the
person who saw the warning is not the person stranded. Response is `409 shared_expiry`, naming every peer
that would be affected:

```jsonc
{ "error": { "code": "shared_expiry", "message":
  "this credential expires, and researcher, reviewer also read anthropic: when it lapses they all stop at
   once. Use a `claude setup-token` credential, which does not expire, or resend with allow_shared_expiry
   to accept that." } }
```

`allow_shared_expiry: true` proceeds anyway — it exists because an operator with no CLI cannot run
`claude setup-token`, and for them paste-code + `save_to_vault` is the only way to authenticate a board.
The point is to make it a decision rather than a surprise. The success response then carries `shared_with`
listing the peers. A durable credential (`sk-ant-oat…`) never triggers this, and a provider API key has no
expiry to begin with.

**Only a signed-in session may write a credential to a vault.** `auth/begin` and `auth/complete` with
`save_to_vault` from an API token (the proxy stamps how the caller authenticated) are `403 session_required`.
Under a uid split a sign-in that will be saved must say so when it starts: completing with `save_to_vault` a
login begun without it is `400 login_begun_without_vault`, and the remedy is to begin again naming the vault.

A sign-in stopped while it is finishing (the agent is stopped, the engine shuts down, or a new
`auth/begin` supersedes it) answers `409 expired`. If the stop landed after the vault write, the vault
already holds the new credential: an `expired` answer to a `save_to_vault` call does not mean the vault is
unchanged. Check the vault's agents with `GET auth` before signing in again.

The agent **must already have a `read` wire to the vault**; without one this is `403 wire_denied`. The
wire is the capability here as everywhere else: an agent may not write its credential into a keyspace it
has no relationship with.

**Which credential ends up in the vault, and the catch.** The engine takes the access token from the
harness's own credential store. A subscription login stores a **session** credential that the CLI
refreshes in place, so a copy of it in a vault works now and stops working when it expires — silently,
for every agent reading that vault. The response therefore reports what was stored:

```jsonc
{ "authenticated": true, "mode": "oauth_session",
  "vault": { "name": "anthropic", "key": "CLAUDE_CODE_OAUTH_TOKEN", "stored": true,
             "expires_at": 1799999999000,
             "warning": "this is a session credential and will expire; for a durable one, run
                         `claude setup-token` and submit that token as api_key instead" } }
```

`warning` is present whenever what was found is not durable. **The durable path is
`claude setup-token`**, which mints a long-lived `sk-ant-oat…` with no expiry; submit that through
`auth/complete {api_key}` (the engine routes it to `CLAUDE_CODE_OAUTH_TOKEN` by prefix) or store it in the
vault directly with `PUT /v1/vault/:id/CLAUDE_CODE_OAUTH_TOKEN`. Prefer it for anything shared.

If the CLI reorganises its credential store and the engine cannot find a token, this is `502` naming the
file and pointing at `setup-token` — never a success that vaulted the wrong string.



**Authenticating resumes the agent.** Saving a credential on a `needs_auth` agent moves it to `parked` and
delivers anything queued immediately — no restart, no second call. With an empty queue it stays parked and
costs nothing. The agent was started by someone who wanted it running, and a stuck queue behind a solved
problem is not a state worth making an operator clear by hand.

`auth/complete {api_key}` carries **either** a provider API key **or** the long-lived OAuth token from
`claude setup-token`, and the engine tells them apart by prefix rather than making the caller declare which it
has:

| Token | Kind | Env var handed to the child |
|---|---|---|
| `sk-ant-oat…` | `oauth_token` | `CLAUDE_CODE_OAUTH_TOKEN` |
| anything else on a claude node (`sk-ant-api…`, a gateway key) | `api_key` | `ANTHROPIC_API_KEY` |
| anything on a codex node | `api_key` | `CODEX_API_KEY` |

Exactly one variable is ever set — exporting both would leave the winner to the harness's own precedence.
The kind is re-derived from the stored token on every read, never recorded in a second file that could drift
out of sync with it. A token beginning `sk-ant-` sent to a **codex** node is refused with `400`: it
authenticates nothing there, and accepting it buys a node that starts, looks healthy, and fails on its first
turn. Subscription accounts with no API key at all are the reason this path exists — `claude setup-token` is
their only headless credential, and sent as `ANTHROPIC_API_KEY` it is rejected in a way that reads as bad
credentials rather than a mis-addressed envelope.

Credentials live per node under `<data>/creds/<node_id>/`; each child gets its own `CLAUDE_CONFIG_DIR` /
`CODEX_HOME`, which is what lets two agent nodes in one sandbox be two different accounts (verified in a
container: two config dirs produce two independent `0600 .claude.json` trees).

The two harnesses need **opposite** flows, which is why `AuthMode` keeps them distinct:

| | `claude` | `codex` |
|---|---|---|
| Mode | `paste_code` — a **submit** | `device_code` — a **poll** |
| Who makes the code | the browser | the CLI |
| `auth/begin` | spawn `claude auth login --claudeai` on pipes, read the authorize URL off stdout, keep the child alive (TTL 10 min) | run `codex login --device-auth`, return `url` + `user_code` |
| `auth/complete` | write `<code>#<state>\n` to that child's stdin | returns current status; the engine is already polling |
| Pasted credential | `ANTHROPIC_API_KEY` or `CLAUDE_CODE_OAUTH_TOKEN`, routed by prefix (above) | **`CODEX_API_KEY`** — *not* `OPENAI_API_KEY`, which `codex doctor` reports as fine but which is not in the auth chain |
| Safe probe | `claude auth status --json` (`loggedIn`, `authMethod`) | `codex login status` |
| Unsafe probe | — | `codex exec` — proceeds unauthenticated and dies later on a runtime 401 |
| Keyring | none on Linux; plain `0600` file | `CODEX_HOME` does **not** isolate the OS keyring — each node's `config.toml` must set `cli_auth_credentials_store = "file"` |

`claude auth login` needs **no reachable localhost**: the redirect URI is Anthropic-hosted
(`platform.claude.com/oauth/code/callback`), the browser displays the code, and the container never receives a
callback. Verified live: over a pipe with no TTY the CLI prints the URL and consumes a piped code (a fake one
produced a real `400` from the token exchange, proving the mechanism rather than a hang).

### Distinguishing `needs_auth` from misconfiguration — verified

`bypassPermissions`-as-root and not-being-logged-in both exit 1, so the exit code alone is useless. The
**stream** discriminates, and this is what the supervisor keys on:

| Observation | Meaning |
|---|---|
| a `system`/`init` line on stdout, then failure | the process started fine — auth or runtime problem |
| **no stdout at all** + exit 1 | misconfiguration (the root trap), **not** `needs_auth` |
| `claude auth status --json` → `loggedIn:false` | authoritative `needs_auth` |

`needs_auth` is only ever set from the explicit probe or an authenticated-failure signal — never inferred from
an exit code.

### Data nodes

| Route | Notes | M |
|---|---|---|
| `PUT /v1/vault/:id/:key` | `{value}` → `204`. Write-only: no route ever returns a vault value to the control plane. | M2 |
| `GET /v1/tables/:id/rows?limit&offset` | → `{node, columns, rows: object[], total, limit, offset}` | **M2** |
| `POST /v1/tables/:id/query` | `{sql}` → `{node, rows}`. Read-only, 5s timeout. | **M2** |
| `GET /v1/chests/:id/ls?prefix` | → `{entries:[{key,bytes,modified_at}]}` | M2 |
| `GET /v1/chests/:id/blob?key` | → raw bytes | M2 |
| `PUT /v1/chests/:id/blob?key` | raw body → `204` | M2 |
| `POST /v1/scripts/:id/run` | `{args?: string[]}` → `{stdout, stderr, exit_code, timed_out, stdout_truncated, stderr_truncated}` | M2, **gated off** |

#### Table nodes

A table node **is** its sqlite table: `t_<name>`, with an implicit `key TEXT PRIMARY KEY` plus the configured
columns. The table is created, renamed and dropped with the node itself (in `db::board`, not in the route), so a
table node always has storage and a rename never orphans rows from their address. A table node's name must
already be a sqlite identifier — a node name may contain `-`, an identifier may not — so creating `my-notes` as a
table fails with a message naming `_` as the fix, rather than silently mangling the name.

| Address | Wire | Behaviour |
|---|---|---|
| `read <t>` | read | all rows, paged (`limit`/`offset`, ceiling 10,000) |
| `read <t>/<row>` | read | one row as JSON, `404` if absent |
| `write <t>/<row>` | write | upsert by key. The body is a JSON object of column values |
| `rm <t>/<row>` | write | → `{removed: bool}` |
| `ls <t> [prefix]` | read | row keys, ordered; the prefix is matched **literally** (`%` and `_` are escaped) |
| `query <t> "<SELECT …>"` | read | read-only SQL, scoped to that one table |

A write **replaces** the row: a column the caller omits becomes `NULL` rather than keeping its previous value, so
writing the same key twice with different fields cannot leave a hybrid of the two behind. A column the caller
invents is a `400` listing the real columns — never a silent no-op, which would report success and write nothing.
`key` may not appear in the body: it comes from the address, and accepting both would let them disagree. Values
are checked against the column type rather than coerced (`{"count": "three"}` is refused); `null` is always
allowed. `blob` columns are base64; `json` columns round-trip as the value written, not as a string containing it.

**`wheel query` is the only place an agent's own string reaches sqlite**, so it is layered rather than clever.
Each of these alone would be an argument; together they are the boundary:

1. A **separate connection**, opened `READ_ONLY`, so nothing can touch the engine's own connection or its
   transactions — and a slow query cannot stall message delivery.
2. An **authorizer that denies by default** and allows reading exactly one table. The allow rule is
   **case-insensitive**, because sqlite identifiers are: a case-sensitive rule would be bypassed by
   `SELECT * FROM T_SECRETS`. `sqlite_master` is denied too — which tables exist is itself information the
   querying node may not be wired to.
3. **One statement only**, because `prepare` stops at the first and silently discards the rest.
4. A **5 s deadline**, because `WITH RECURSIVE` can spin without touching a table, so the authorizer would never
   be consulted again.
5. **Size caps**: 8 MiB per value (`SELECT randomblob(1e9)` is one row, so the row ceiling never sees it) and
   16 MiB per response. The 10,000-row ceiling is a fetch counter, not a truncation of something already in
   memory, so a cartesian self-join costs 10,000 rows rather than all of them.

`ATTACH`, `DETACH`, `PRAGMA`, every write verb, and `load_extension` are all rejected. Refusals name the object
sqlite blocked and add why.

#### Script nodes

`POST /v1/scripts/:id/run` runs the node's **current** `config.source` as the project owner, from the board —
not by way of a wire, the same way `POST /v1/tables/:id/query` needs none for the owner. It writes `source` to
a fresh directory under `scripts_dir()/<node_id>/`, picks the interpreter from `language` (`python3`; `node`;
`node --experimental-strip-types` for `ts` — Node 22 strips TypeScript types natively rather than needing a
second interpreter), and runs it through `child_command` (§ Isolation gap below) in its own process group so a
`timeout_secs` kill reaches whatever the script itself started. `stdout`/`stderr` are each capped at 1 MiB
(`stdout_truncated`/`stderr_truncated` say so); a run that outlives `timeout_secs` is killed and reported with
`timed_out: true`, `exit_code: null`.

**Gated off by default** (`WHEEL_SCRIPT_EXEC`, unset/`0`): `docs/proposals/script-execution-scope.md` records
PM's ruling that per-node uid isolation (F007, the §0 isolation gap above) is a precondition of *running* a
script, not later hardening — every child on a project shares one uid today, so a script can read every sibling
node's 0600 token file and reach whatever the host's network can, with no SSRF policy of its own (`validate.rs`'s
`host_is_denied` governs `tool`/`mcp` URLs only). A deployment that has not closed that gap and had ADVERSARY
review the resulting egress gets `503 config` naming both. This route is the operator-only half of the gap in
§0's status table; the agent-facing half (`wheel run`, `/v1/cli/run`, the MCP `run` tool) remains **not built** —
see the CLI grammar below and `wheel-engine/src/mcp.rs`'s test pinning `run` absent from the MCP surface.

### Events — `GET /v1/events` (WebSocket)

One JSON object per frame; shapes in `docs/schema/event.json`.

| `type` | Payload | Fires when |
|---|---|---|
| `node.state` | `{node_id, state}` | An agent's status/session/error changes. |
| `message` | `{message}` | A message is created, delivered or consumed (state transition). |
| `log` | `{line}` | A line of stdout/stderr/engine/transcript output. |
| `board.changed` | `{at}` | Nodes or wires changed — client refetches `GET /v1/board`. |
| `wire.denied` | `{denial}` | A capability check failed. |

`board.changed` is deliberately coarse: the board is small, and a second mutation protocol would inevitably drift
from the REST one. Subscribers get a snapshot by calling `GET /v1/board` on connect; there is no replay.

---

## 3. Message delivery

The rules that matter, all from §3/§3c, all testable:

1. **Persist first.** A message is written to sqlite (`queued`) before any delivery is attempted. A crash mid-delivery
   loses nothing.
2. **Single writer** (§3c#12). The per-agent delivery loop is the *only* code that writes to a child's stdin.
   Nothing else — not logs, not scripts, not the MCP server, not `exec` — has a path to it.
3. **Strictly serial.** One message per turn. The next line is written only after the harness emits `result`.
4. **Priority lane.** `from=user` messages are ordered ahead of queued agent/endpoint/script messages, but are
   **never injected mid-turn**. Interrupting is a separate explicit action (`/interrupt`, M2).
5. **One process per agent** (§3c#13). Messages never spawn; they enqueue.
6. **Never truncate** (§3c#11). If a body cannot be delivered the message stays `queued` with `last_error` set and
   is surfaced in the UI. Nothing is ever silently clipped.
7. **Byte-exact** (§3c#3). `sha256` and `bytes` are stored on the row and returned by `wheel msg`. What arrives
   inside the envelope is byte-identical to what was sent, modulo the documented close-tag escape.

### States

`queued → delivered → consumed`, forward only (`MessageState::can_advance_to` rejects everything else, so a bug
cannot walk a message backwards into a re-delivery).

| State | Means |
|---|---|
| `queued` | Persisted, not yet written. Agent stopped, or an earlier message is in flight. |
| `delivered` | Written to the child's stdin. |
| `consumed` | The harness reported the turn containing it complete (`result`). |

### The envelope

Exactly these bytes, as the `text` of a stream-json user turn:

```
<AgentPrompt id="<message uuid v4>" from="<from name>" type="<agent|user|endpoint|script|system>">
<body>
</AgentPrompt>
```

`reply_to="<uuid>"` is added to the open tag when the message is a reply (M2).

`on_behalf_of="<principal>"` is added when a *person* asked for the message, after `reply_to`. Both
optional attributes append after the three that are always present, so anything anchored on the
opening `<AgentPrompt id="…" from="…" type="…"` prefix keeps reading the same thing.

Which plane a message arrived on decides whether it carries one, and the rules are not symmetrical:

| Plane | `on_behalf_of` |
|---|---|
| `/v1/*` control plane (engine secret; the API's hop) | the `x-wheel-actor-id` the API set, re-validated by the engine |
| `/v1/cli/*` (node tokens) | **absent** — the header is not read at all, so an agent cannot assert an actor |
| `/ingress/*` (public) | absent — the hit is anonymous and already `type=endpoint` |

The value is generated from the message row, never interpolated from a body, and a principal's
charset excludes quotes, whitespace and control characters — so it cannot close the attribute. The
engine re-applies that check rather than trusting the API, because a layer that assumes the other
one ran is not a layer (ADVERSARY 009).

**Known limit, not fixed here (ADVERSARY 037).** An agent that lifts `WHEEL_ENGINE_SECRET` from the
engine's environ — confirmed by run on the single-uid backend — can call the control plane *as the
host* and set this attribute to anything. That is forged attribution and it closes with per-node
uids, not here. An agent that merely steals a *sibling's node token* reaches the CLI plane, where the
header is ignored, so that failure is **missing** attribution rather than forged — which is the
better of the two, and is why the plane rules are asymmetrical on purpose.

Attribution is **engine-generated and unforgeable**: the `from`/`type` attributes come from the resolved sender
node, never from anything the sender controls. A body containing `</AgentPrompt>` (any case) has the `/` escaped
to `<\/AgentPrompt>` so it cannot close the envelope early and open a forged one. `wheel inbox <id>` returns the
original unescaped body from sqlite, so nothing is lost.

---

## 4. Harness spawn contract

### Claude (`harness: "claude"`) — M1

Verified against Claude Code **2.1.261**.

```
claude --print
       --input-format stream-json
       --output-format stream-json
       --verbose
       --permission-mode bypassPermissions
       --append-system-prompt-file <path>
       [--model <model>]        # omitted entirely when config.model is null
       --mcp-config <path>      # ALWAYS passed: it carries the built-in `wheel mcp-serve`
                                # server (§3c#1). Per-node `mcp` nodes are NOT yet attached to
                                # the harness — wiring one is accepted and silently does
                                # nothing until M2.
       [--resume <session_id>]  # resume only; never on a fresh start
```

- `--print` + `--input-format stream-json` is what makes the CLI read *repeated* turns from stdin instead of
  one-shotting.
- `--verbose` is **required** for stream-json output, not optional.
- `--permission-mode bypassPermissions`: an interactive permission prompt would deadlock a headless child
  forever. This means an agent's tools are unrestricted *inside its sandbox* — the sandbox boundary is therefore
  the entire security story (ADVERSARY finding 002, accepted).
- **The prompt is passed as a file, never as argv.** `argv` is world-readable across uids, and the composed
  preamble contains injected ctx. The engine writes it into the node's `0700` config dir and passes the path.
- **`bypassPermissions` is refused when running as root**: exit 1 with *empty stdout* and
  `--dangerously-skip-permissions cannot be used with root/sudo privileges` on stderr. That exit is
  indistinguishable from an unauthenticated CLI, so children run **non-root with `IS_SANDBOX=1`**, and
  `needs_auth` is **never** inferred from an exit code alone — only from stderr or an explicit probe
  (`claude auth status --json`).

**Stdin, one line per turn**, newline-terminated, flushed, nothing else ever written:

```json
{"type":"user","message":{"role":"user","content":[{"type":"text","text":"<envelope>"}]}}
```

**Stdout parsing.** The engine matches only the event types it knows and treats everything else as opaque log
output. There is no exhaustive match and no "unexpected event" error path — the real CLI emits types that are not
in this document (`rate_limit_event`, `system/thinking_tokens` were observed), and an engine that pattern-matched
exhaustively would fall over in production.

| Event | Engine action |
|---|---|
| `system` / `init` | Record `session_id`, `model`; status → `idle`. |
| `assistant` | Append text to the log. |
| `user` | Tool results — append to the log. |
| `result` | **Turn complete.** Usage fields feed `state.spend` and the agent `budget`. Its text is kept on the consumed message (`wheel sent`, §5c). `is_error` → status `error` + `last_error`, unless it is a usage limit (§5c) or needs_auth, which requeue; else in-flight message → `consumed`, status → `idle`, then ephemeral clear if configured, then deliver next queued. |
| `rate_limit_event` | Session-matched like `result`. Recorded as the agent's `quota` window; `status: "rejected"` marks the current turn as ended by a closed usage window (§5c). |
| anything else | Logged verbatim, ignored. |

A **non-JSON line on stdout is never fatal**: it is logged verbatim as a `stdout` line and the stream continues.
stderr is captured as `stream=stderr` and never parsed as JSON.

### Codex (`harness: "codex"`) — M2

> **GUARDED as of 2026-09-07 — a `codex` node is refused, not silently substituted.**
> There is no codex driver: `Supervisor::new` hardcodes `ClaudeDriver` (`supervisor/mod.rs:267`) and
> `ClaudeDriver::program()` returns `"claude"`. `agent_cfg.harness` picks which credential env vars to export,
> never which binary to spawn. So before the guard, a codex node was created, handed `CODEX_API_KEY`, and then
> `claude` was spawned with it — the operator's harness choice silently substituted. The codex auth code being
> real is what made it convincing: the credential half existed, the execution half did not.
> Now: placing one is refused at create/PATCH, and starting an existing one is refused with status `Error` and
> a `last_error` naming codex.
>
> The route here is worth recording. The guard first broke `AUTH-cred-codex-var`, which asserted codex
> credential routing *by spawning a codex node* — an assertion that could only pass because spawning one ran
> claude. SDK reverted to clear a red `main`; QA independently reshaped the test to assert the REFUSAL, keeping
> the credential-routing claim PENDING against Codex landing rather than deleting it. The guard was then
> re-landed, which is what the test now requires. Two correct fixes to one conflict, from opposite ends; the
> combination needed both, and briefly neither worked alone.

Deferred. The auth spike established that `codex exec` is not a safe auth probe (it proceeds unauthenticated and
dies at request time with a 401) and that the API-key env var is **`CODEX_API_KEY`** — `OPENAI_API_KEY` is noticed
but is *not* in the auth resolution chain. Exact event names for `codex exec --json` are unverified; they will be
pinned with QA before M2 rather than guessed.

---

## 5. The `wheel` CLI

Yoke-shaped by PM decision (§3): every node is a keyspace, identity comes from the token and is never passed,
denial is **exit 3**. Reaches the engine at `WHEEL_ENGINE_URL` with the token read from the file named by
`WHEEL_TOKEN_FILE`. **Not `WHEEL_TOKEN`**: an env var is readable through `/proc` by any process of the same
uid, so the CLI refuses it outright rather than falling back (F007). This page said `WHEEL_TOKEN` until
2026-09-07 and was contradicting the fix described elsewhere in it.

```
wheel whoami                          identity: name, id, type, position, wires both directions
wheel connections                     my wires, in plain language
wheel ls                              every keyspace I'm wired to, with wire type   (§3c#7)
wheel ls    <node> [prefix]           table row keys  (chest paths: M2, returns 400)
wheel msg   <agent> "<text>"|--stdin|--file <p>   → {id, sha256, bytes, state}      (§3c#3)
            [--await-reply[=SECS]] [--notify]     wait for the answer / be told when it finishes (§5c)
wheel sent  <message-id> [--wait[=SECS]]          how a message I sent ended, and its answer (§5c)
wheel read  <node>                    ctx markdown / table rows / chest listing
wheel read  <node>/<row>              table row JSON / chest blob (--out <file>)
wheel write <node> "<v>"|--stdin|--file           ctx: replace markdown
wheel write <node>/<row> "<v>"|--stdin|--file     table: upsert by key; chest: put blob
wheel rm    <node>/<row>              table row / chest blob (needs write)
wheel query <table> "<SELECT …>"      read-only SQL, scoped to that one table
wheel secret get <vault>/<key>        vault value
wheel run   <script> [args…]          M2 — NOT IMPLEMENTED. There is no `run` subcommand today: it exits 1
                                      with "unknown command". Note the agent preamble already advertises it
                                      (wheel-core/src/preamble.rs), so an agent WILL try it and fail.
wheel inbox [--since <ts>] [--limit n] | wheel inbox <id>    re-read my messages    (§3c#2)
wheel ctx clear                       clear my own context
wheel usage                           my own turn/spend total and proximity to my budget, if one is set
```

Every command prints one human line, or JSON with `--json`.

| Exit | Meaning |
|---|---|
| 0 | Success. |
| 1 | Usage / local error. |
| 2 | Engine error. |
| **3** | **Wire denied** — `no wire from <me> to <node> (need: write)`. |
| 4 | No such node. |
| 5 | `--await-reply` / `sent`: the turn that consumed it ended in `error`, or it was `undeliverable`. |
| 6 | `--await-reply` / `sent`: not finished yet — the wait ran out, or it is still pending. The message is still live. |

**Argv hazard warning** (§3c#1). A body passed as argv goes through the agent's shell, where backticks and `$(…)`
are substituted and the message is silently corrupted — this is a real defect observed on YOKE, and it is why
`msg`/`write` warn on stderr when a value contains `` ` `` or `$(` and point at `--file`/`--stdin`. The durable
fix is the built-in MCP server (`wheel mcp-serve`, M2) so agents call tools instead of shelling out; the preamble
tells them to prefer it.

---

## 5b. Idle parking and lifecycle (§3c#14)

Compute frugality is an operator directive, not an optimisation: one live process per agent forever is what
made YOKE unusable. So:

- After `idle_timeout_secs` (default 300, `0` disables) the supervisor **stops the process and keeps the
  session id**. Status `idle → parked`. The next message resumes with `--resume <session_id>`, so parking
  never loses context — except under `ephemeral_context`, where the context was being cleared anyway.
- A parked agent has **no live process**, and that is healthy. Nothing may treat process liveness as a proxy
  for agent health.
- Per-host cap on concurrently `running` agents (env, default 32) with a fair queue. `run_on_startup` starts
  agents **parked**, not running.
- `budget: {max_turns?, max_usd?}` → on reach, status `budget_exhausted`; the engine will not self-restart.
- The engine idles at ~0 CPU: no polling loops anywhere — channels, WS and inotify only.

Statuses: `stopped | starting | needs_auth | running | idle | parked | budget_exhausted | rate_limited | error`, plus
`hosted_on` (`"cloud"` | runner id | `null`). **`null` means unhosted, which is a loud, alarming state** —
an agent nobody can run is broken, and the UI says so rather than showing it as merely stopped.

## 5c. Usage windows and delegation (`docs/proposals/agentgrid-parity.md`)

**`rate_limited`.** A turn ends on a closed usage window when its `result` is `is_error` and either a
session-matched `rate_limit_event` with `status: "rejected"` arrived in that turn, or the error text names a
usage limit. The engine then, in order:

1. returns the in-flight message to `queued`, with `last_error` saying so. It does this at most
   **12** times per message (`limit_requeues`); after that the message is consumed with an error;
2. stops the child, keeping its session;
3. sets status `rate_limited` with `resets_at` (the harness's reset, or `null`) and `resume_at` (when it
   will try again). `resume_at` is the reset plus 5–64 s of jitter, or, with no reset, a backoff of 15 min
   doubling to 5 h. It is clamped to 8 days ahead;
4. arms one timer for `resume_at`. When it fires the agent is set `parked`, and `deliver` resumes it if work
   is queued. The timer does nothing if the status has changed since (an operator `start`/`stop` wins), and
   it is re-armed from `agent_state` at engine boot.

Messages sent to a `rate_limited` agent queue as they do for `parked`. `state.quota` always carries the last
window the harness reported (`{status, window?, utilization?, resets_at?, observed_at}`).

**`fallback_vault`** (agent config, optional). It names a vault the agent **already has a `read` wire to**.
A missing node, a non-vault or an unwired vault is refused (`400 invalid`) when the field is set or changed,
and a wire removed later makes spawn ignore it. The existing ambiguity rules are unchanged, so the fallback
supplies a different credential key from the primary (e.g. `CLAUDE_CODE_OAUTH_TOKEN` → `ANTHROPIC_API_KEY`).

- A **normal** spawn withholds the fallback vault's credential keys.
- The first closed window restarts the agent once, immediately, on the fallback. `state.fallback_until` is
  set to the primary's resume time.
- A **fallback** spawn exports that vault's credential keys and no other credential: other vaults' and the
  node's stored token are withheld. Non-credential keys are exported as always.
- A closed window on the fallback parks the agent, never bounces it back.

**Delegation.** `POST /v1/cli/msg` with `await_secs` (default 600, clamped to 1..3600) waits, holding no lock,
until the turn that consumed the message ends, then returns `outcome`:

| outcome | meaning |
|---|---|
| `consumed` | `result` is that turn's final text: the harness's own `result`, from the recipient's session |
| `error` | the turn failed; `error` is why |
| `undeliverable` | quarantined |
| `timeout` | the wait ended first; the message is still delivered, and `GET /v1/cli/sent` collects the answer later |

The result is disclosed only if the caller still holds the `send` wire (`403` otherwise). A wait that would
close a cycle — the target is already waiting, directly or through others, on the caller — is refused at
once with `409 await_cycle`, and nothing is sent. More than 8 open waits per caller is `429 too_many_awaits`.

`notify: true` (agents only) enqueues exactly one `system` message to the sender when the message settles,
threaded with `reply_to` to it. It carries the outcome and at most 4 KiB of the result, labelled
agent-authored, and says where the full text is. It goes through the normal queue and the envelope escaping
like any other message, and the excerpt is withheld if the send wire is gone.

## 6. Limits (§3c#6)

Enforced client-side *before* sending, so callers get a clear error rather than discovering a limit by failing —
and re-checked by the engine, which never trusts a child.

| Thing | Limit | On exceed |
|---|---|---|
| Message body | 256 KiB | `too_large`, refused at send |
| ctx markdown / table row value | 1 MiB | `too_large` |
| Chest blob | 50 MiB | `too_large` — *constant only, NOT enforced; no chest storage yet (M2)* |
| Script output captured | 1 MiB | *constant only, NOT enforced; no script runtime yet (M2)* |
| Script runtime | `timeout_secs`, default 60, max 300 | `timeout`, process killed |
| Table query | 5 s | `timeout` |

Exceeding a limit never truncates a *message* (§3c#11).

---

## 7. Engine spawn contract (§4b)

`wheel-host` (owned by API) starts one engine per project. Names pinned in `wheel_core::spawn`.

| Env | Meaning |
|---|---|
| `WHEEL_PROJECT_ID` | uuid of the project this engine serves |
| `WHEEL_ENGINE_SECRET` | control-plane bearer |
| `WHEEL_VAULT_KEY` | base64 per-project key for vault encryption at rest |
| `WHEEL_DATA_DIR` | sqlite db, chest blobs, scripts, creds |
| `WHEEL_LISTEN` | `tcp://0.0.0.0:7000` or `unix:///run/wheel/<id>/engine.sock` |
| `WHEEL_LOG` | `json` for structured logs |
| `WHEEL_ROLE` | `engine` (default) or `host` — one image ships both |

Guarantees the engine makes to the host:

- `/healthz` answers `200` within **10 s** of spawn.
- Misconfiguration → **non-zero exit with a one-line reason on stderr**, immediately. It never starts half-configured.
- `SIGTERM` → stops children, flushes sqlite, exits within **15 s**.
- In `process` mode it runs as the uid the host already dropped to; it does not attempt privilege changes itself.

Children are spawned with `WHEEL_TOKEN_FILE`, `WHEEL_ENGINE_URL`, `WHEEL_NODE`, plus the keys of every wired
vault. Never `WHEEL_ENGINE_SECRET`.

**The capability token is passed as a `0600` file, not an environment variable** (ADVERSARY finding 007).
`/proc/<pid>/environ` is readable by the same uid, so an env token would hand every co-resident child every
other child's authority. Paired with a **per-node uid** (each child gets its own uid from the project's range;
the engine holds ambient `CAP_SETUID`/`CAP_SETGID` only; credential dirs are `0700`; shared workspaces are
setgid), a file only the token's own uid can read is the real boundary.

**Gap, stated deliberately:** per-node uid separation lands in **M2** for the docker backend and **M3** for the
process backend. Until then all of a project's children share one uid, so the token file is a defence in depth
rather than a boundary, and a compromised child can reach its siblings' tokens. This is a known, accepted,
time-boxed gap — not an oversight.

### Forged harness events (ADVERSARY finding 008)

An agent controls its own stdout, so it can print a line that looks like a top-level `result` event and try to
end its own turn early, skip accounting, or desynchronise the delivery loop. Two rules:

- A `result` is accepted as turn-complete only when its `session_id` matches the session the supervisor
  started. Forged or foreign events are logged and ignored.
- **Budget and turn counting are enforced supervisor-side**, from the supervisor's own record of turns
  delivered — never from usage numbers reported by the child.

---

## 8. Test images

`make engine-image` → `wheel-engine:dev` (production layout).
`make engine-image-test` → `wheel-engine:test` — identical, plus QA's `qa/harness/fake-claude` and `fake-codex`
shadowing `/usr/local/bin/{claude,codex}`. The fakes speak the same stream-json protocol, so **the engine cannot
tell the difference** and tests exercise the real supervision path rather than a mock of it. The fakes are absent
from the production image and a make target asserts it.

## Embedding the engine (M1.7)

`wheel-engine` is a library with a thin binary, so `wheeld` can run an engine
in-process instead of shelling out to one:

```rust
use wheel_engine::{serve, Config};

let cfg = Config::from_env()?;          // or build one directly
runtime.block_on(serve(cfg))?;          // runs until SIGTERM / shutdown
```

`serve` does not own a runtime and does not call `std::process::exit`, so an
embedder can host it alongside other work. The binary is a wrapper around this
exact call — there is one implementation of what an engine is, and no second
copy to drift from it.

### Shared-uid mode ("laptop mode")

The supported posture is **one unix uid per project** (§2, §5b): the data dir is
0700 to that uid and the engine socket is openable only by it. A local user
without the privileges to `setuid` can opt out of that:

```
WHEEL_ALLOW_SHARED_UID=1
```

It is an **opt-in, never a fallback**. A production host that silently dropped
to a shared uid after a permissions change would keep serving, keep looking
healthy, and have no tenant isolation — and nothing in its logs would be
alarming enough to catch it. So `setuid` failing is an error, not a downgrade.

With it set, the engine logs `SHARED_UID_WARNING` at **warn** on every boot,
naming what is gone rather than saying "reduced isolation":

> every project runs as THIS user, so the per-project boundary does not exist.
> Any agent can read any project's data directory, open any project's engine
> socket, and read any other child's environment. Vault values are protected
> only by the encryption key, which lives in that same environment.

`wheel_core::UidIsolation::from_env()` is the single reader of that variable
(`crates/wheel-engine/src/lib.rs`'s `serve_until` is the only caller), so nothing
downstream can read a second, disagreeing answer from the same environment.

**What is NOT yet true, stated plainly rather than implied by the paragraph
above (ADVERSARY, 2026-09-12):**

- **Nothing refuses a second project in this mode.** The intent — "one project as
  one user is a convenience; two projects as one user is a tenancy boundary that
  does not exist while claiming to" — is not enforced anywhere in this codebase.
  Neither `wheel-host` nor `wheeld` counts how many projects are running shared
  and refuses a second. The paragraph this replaces claimed the check exists; it
  does not.
- **`wheeld` — the one deployment that genuinely runs every project shared-uid
  by construction (`crates/wheeld/src/embedded.rs`'s own header) — never sets
  `WHEEL_ALLOW_SHARED_UID` and never calls `UidIsolation::from_env()` at all.**
  So the warning above **never fires** on the one binary whose normal operation
  is exactly the condition it exists to announce. This is not a hypothetical
  misconfiguration; it is `wheeld`'s documented, accepted default mode running
  with the safety rail silently disengaged. Tracked as follow-up **F5** in
  `docs/proposals/wheeld-native-production.md` (PR #67), owned SDK/Engine + API.
  Fix it there, either by having `wheeld` engage this mechanism honestly or by
  this section stopping its claim that shared-uid mode is announced and
  single-project-enforced when, for `wheeld`, it is neither.

### Per-node uid split

Under `wheel-host` each project owns a block of `WHEEL_UID_STRIDE` uids starting at `WHEEL_UID_BASE` (docker:
10001, stride 64). The engine runs as the base; base+1 is the agents' group; node slots start at base+2; the
top three are the fetch uid (base+61), the vault-credential uid (base+62) and the Builder (base+63). Every
child the engine starts runs as its node's uid with its own private `TMPDIR`; a deleted node's uid is retired
and reissued only after the host has swept it (`uid-retired.json` / `uid-recycled.json` in `engine-tmp/`).

**`WHEEL_ISOLATION`.** Read only by the `wheel-engine` binary. Unset: `WHEEL_UID_BASE` and
`WHEEL_UID_STRIDE` are required, the engine must run as the base with a gid other than base+1, its effective capabilities
must be exactly `CAP_SETUID`+`CAP_SETGID` and it must hold no supplementary group; otherwise it exits 2 naming the reason. `shared_uid` (with neither variable
set) boots with every child on the engine's uid and refuses trusted script runs. `shared_uid` together with a
base or stride, or any other value, exits 2. No production path sets it: the host never does, the docker entry
refuses to start with it present, and `wheeld` builds its configuration itself. It exists for tests and manual
single-user runs.

**Listening.** Under a split the engine listens on its unix socket only. The one exception is the docker
backend's `tcp://0.0.0.0:7000`, allowed only when `wheel-host engine-entry` started the engine; anything else
exits 2 (`listen_refused`). Named residual, reported on the host's healthz as L1: inside the docker network
node children and other projects' containers can reach :7000; every route still needs the engine bearer.

**First start after the split** migrates the data dir once (`docs/runbooks/uid-split-deploy.md`). Refusals a
caller can see: `uid_block_busy` (a process of the block is still alive), `database_untrusted` (a `wheel.db`,
`-wal`, `-shm` or `-journal` that is not a regular file the engine owns), `migration_workspace_failed` (names every workspace
that could not be carried over, including a SHA-256 git repository, which the migration cannot copy). A
`wheel.db-wal` whose header does not fit `wheel.db` is never opened: `--check` reports it as
`database_log_set_aside`, and the run renames `-shm` then `-wal` aside (kept, 0600). What only that log held is
lost.

**Workspaces and the git mirror.** A private repository is fetched once per (url, credential) by the fetch uid
into `mirror/<key>` (0711, key = HMAC of the url and the credential's vault/key NAME), and each agent's store
borrows from it. An agent without a read wire to the workspace's vault gets `workspace_vault_unwired`, never an
anonymous or stale copy. The engine records every mirror it has lent a store and writes the store's
`objects/info/alternates` from that record, never from the file. A workspace the credential scrub cannot search
does not start (`scrub_failed`); a copied pack that fails `git index-pack --verify` at first checkout is moved
to `objects/pack-quarantine` (`pack_quarantined`).

Named residual: **a mirror's path is a bearer capability to that repository's future objects for any node in
the project that learns it; revoking a credential wire stops new fetches by that agent but does not retract a
mirror already handed out.** Rotating the credential's value does not help, because the mirror is keyed by the
credential's name. Pointing the workspace at a different vault/key name starts a new mirror; the old one stops
updating only once no workspace in the project uses that url and name, and the engine keeps lending it to
stores that borrowed from it. Only deleting `mirror/<key>` on the host (as the
fetch uid, while no holder runs) ends it.

**Scripts.** `WHEEL_SCRIPT_EXEC=trusted` runs a script as its node's uid and is refused unless a uid split is in
effect and nothing a run reads (the interpreter, `PATH`, the scripts directory and every ancestor) can be
changed by any uid but root and the engine. The source is named relatively in argv (`python3 -I main.py`).
**Script arguments are on the child's command line, which every uid on the host can read: never pass a
secret as a script argument.**

## Tool nodes (§3d)

The engine is the ONLY parser. Web sends the raw document and renders what comes back, so a spec cannot
import differently in the preview than in the node.

### `POST /v1/tools/import` — preview, creates nothing

Request `{ "raw": "<document>", "format"?: "openapi"|"swagger2"|"postman"|"insomnia" }`. `format` is
optional; every format announces itself and detection is preferred.

```jsonc
{ "format": "openapi",
  "base_url": "https://api.petstore.example/v1",
  "operations": [ {
      "id": "listPets",              // charset-safe, unique in the node; becomes half an MCP tool name
      "method": "GET",
      "path": "/pets/{petId}",       // Postman's `:petId` is normalised to this shape
      "summary": "List all pets",
      "enabled": true,
      "params": [ {
          "name": "limit",
          "location": "query",       // header | path | query | cookie | body
          "required": false,
          "description": "how many",
          "schema": { "type": "integer" },
          "fill": { "mode": "agent" }   // ALWAYS agent on import; see Fills
      } ] } ] }
```

Errors: `400 invalid` — `"could not tell what kind of document this is…"`, `"this is neither valid JSON
nor valid YAML"`, `"no operations found in this document"`. A document with one unusable operation out of
forty imports the other thirty-nine rather than failing.

### Body fields are FLAT NAMES, not JSON pointers

**This deviates from the wording in ARCHITECTURE.md §3** (`fills: { "<json-pointer or dotted path>": Fill }`)
and Web should build against what is here, which is what the engine and `wheel-core` actually do.

A JSON request body contributes one param per **top-level property**, with `location: "body"` and `name`
set to that property name. There are no pointers, no dotted paths, and no `body` object in the config:

```jsonc
// requestBody schema { "properties": { "name": {...}, "address": { "type": "object", ... } } }
"params": [
  { "name": "name",    "location": "body", "schema": { "type": "string" }, "fill": {"mode":"agent"} },
  { "name": "address", "location": "body", "schema": { "type": "object" }, "fill": {"mode":"agent"} }
]
```

**Nested objects are kept whole.** `address` is one field whose value is an object; it does not become
`/address/city` and `/address/street`. An agent filling one object is clearer than filling three strings,
and the schema stays honest about the shape the API wants. A body that is not an object (an array, a
string) becomes a single field named `body`.

**A header value containing CR, LF or a null is REFUSED** (`400 invalid`, naming the header): its value
would otherwise be able to add another header. `reqwest` also refuses it, but its message —
`builder error: failed to parse header value` — names neither the header nor the reason, and an agent
reading that cannot tell a bad value from a broken engine. The explicit check is what makes the refusal
actionable; reqwest is the backstop.

**Cookie values are percent-encoded**, like path and query values. `;` is legal in a header value so
nothing downstream rejects it, and an unencoded cookie value of `x; admin=true` would be two more cookies
the caller never granted.

In `args` they are therefore addressed by plain name, and a body field keeps the caller's own JSON type —
`{"address": {"city": "Berlin"}}` is sent as an object, not as a string. Header, path, query and cookie
values are always sent as text.

### `POST /v1/tools/:id/import` — re-import into an existing node

Diffs by `method` + `path`. **Fills survive, and so does `enabled` and the operation's `id`.** Re-importing
must never hand a field back to the agent that an operator pinned to a vault, or a routine spec refresh
silently becomes "the agent can now set the API key". A field that disappears and later returns is matched
by name and gets its pin back.

```jsonc
{ "operations": [ ... ],        // the merged set, as above
  "added":   ["createPet"],     // ids present in the spec and not in the node
  "removed": ["deletePet"],     // ids in the node that the spec no longer has —
                                // REPORTED, not deleted: the operator decides
  "unpinned": [] }              // pins this import would drop (see below)
```

Operations are matched with method and path compared **case-insensitively, ignoring a trailing slash**, and
params by **location + name** (case-insensitively). `id` in the path and `id` in the query are different
fields; an upstream normalising `/pets` to `/pets/` is not a new operation.

**A re-import that would drop a pin is REFUSED.** A renamed parameter has nowhere to put the operator's
`vault`/`static` fill, so the replacement would default to `agent` — turning a credential slot the agent
must never see into one it controls, with no add/remove signal because the operation itself still matched.

```jsonc
{ "error": { "code": "would_unpin", "message":
  "this spec no longer has getData.Authorization (vault), so a field pinned to the board would become
   agent-fillable. Re-pin on the new field names, or resend with allow_unpin to accept that." } }
```

`allow_unpin: true` proceeds, and the response's `unpinned` lists every dropped pin as
`{ "op", "param", "was": "vault"|"static" }`.

### `GET /v1/tools/:id/ops` — exactly what an agent sees

The same projection the CLI and (later) the MCP input schema are built from, so the UI's "what can the
agent do" and the agent's own view cannot drift. Disabled operations are absent. **Only `agent`-mode
fields appear**, and no `fill` block is included at all — a static value or a vault ref is not shown here,
because this is the agent's view.

```jsonc
{ "tool": "petstore",
  "operations": [ {
      "id": "listPets",
      "name": "petstore__listPets",     // the MCP tool name
      "method": "GET",
      "path": "/pets",
      "summary": "List all pets",
      "input_schema": {                  // JSON Schema of the agent's fields only
        "type": "object",
        "properties": { "limit": { "type": "integer", "description": "how many" } },
        "required": []
      } } ] }
```

### `POST /v1/tools/:id/call`

Request `{ "op": "listPets", "args": { ... }, "dry_run"?: false }`.

```jsonc
{ "status": 200, "headers": { "content-type": "application/json" },
  "body": { ... },              // parsed JSON, or a string when it is not JSON
  "duration_ms": 143, "bytes": 2048 }
```

`dry_run: true` sends nothing and returns the equivalent command instead, with **every static and vault
value masked** — in headers, cookies, body and the URL, in both its raw and percent-encoded spellings (a
secret placed in a query or path fill is stored encoded, so masking only the raw form missed every base64
credential):

```jsonc
{ "curl": "curl -X POST -H 'Authorization: <redacted>' -d '{\"text\":\"hi\"}' 'https://api.example.com/messages/g'" }
```

The agent's `/v1/cli` equivalents are `GET /v1/cli/tool?node=<tool>` and
`POST /v1/cli/tool {node, op, args, curl?}`, both gated on a `read` wire to the tool node.

### Refusals

| Situation | Code | HTTP | Message |
|---|---|---|---|
| Argument names a `static`/`vault`/`hidden` field | `invalid` | 400 | `"Authorization" is set by the board (a vault), not by the caller` |
| Argument names no field at all | `invalid` | 400 | `"admin" is not a field of operation listPets` |
| A required agent field is missing | `invalid` | 400 | `field "room" is required` |
| A `{placeholder}` left unfilled | `invalid` | 400 | `path parameter "room" was not supplied` |
| Operation is disabled | `invalid` | 400 | `operation deletePet is disabled` |
| No such operation | `not_found` | 404 | `no operation "nope" on petstore` |
| A `vault` fill whose vault the tool has no wire to | `wire_denied` | 403 | `no wire from petstore to creds (need: read) — wire the tool to the vault` |
| A `vault` fill naming a missing key | `not_found` | 404 | `creds has no key "API_KEY"` |
| Engine started without `WHEEL_VAULT_KEY` | `config` | 503 | names the variable |
| The upstream call failed, was denied by SSRF policy, timed out, or exceeded 5 MiB | `tool_error` | 502 | the reason |

There is no "ambiguous pointer" refusal, because there are no pointers — a duplicate body property is
impossible in JSON Schema, and two params with the same name are prevented at config validation
(`duplicate tool operation id` / a param list is per-operation).

**A field the board owns is REFUSED when an agent names it, never ignored.** Ignoring it would let an
agent believe it had set an authorization header the operator actually controls.

### Table node names

A `table` node's name becomes the sqlite table `t_<name>`, so it must already BE an identifier:
**`^[a-z][a-z0-9_]{0,62}$`** — stricter than the name rule every other node type follows, which permits `-`
and a leading digit. `table-1` is a legal node name and an illegal table node.

It is **refused, never rewritten**. Silently turning `table-1` into `table_1` would put the node at an
address the operator did not choose, and every `wheel read table-1` afterwards would fail for a reason
nothing explains. The error names the fix. Web should validate the same rule in the inspector so the
refusal arrives while the operator is still typing.

### Import limits

`raw` is capped at **2 MiB**. Separately, **YAML anchors and aliases are refused** (`400 invalid`, naming
the token): libyaml expands them with no limit and exposes no option to bound it, and a few hundred bytes
of aliases expand to ~10^9 nodes. `$ref` is the idiomatic mechanism and is depth-bounded instead. The size
cap is not the defence here — a billion-laughs document is tiny — so the two limits are separate on
purpose. JSON documents are unaffected.

### SSRF policy on every call (§3d rule 4)

**IPv4 hidden inside IPv6 is judged as the IPv4 it is** (ADVERSARY 026). `169.254.169.254` reached through
6to4 is the same request to the same metadata service; only the spelling differs, and a deny-list that reads
the spelling rather than the destination is one an attacker picks the spelling to defeat. Extracted and
checked for: IPv4-mapped (`::ffff:a.b.c.d`), IPv4-compatible (`::a.b.c.d`), **6to4** (`2002::/16`), **NAT64**
(`64:ff9b::/96`) and **Teredo** (`2001::/32`, both the server field and the client field, which is obfuscated
by XOR with all-ones and must be recovered before it is judged). Ordinary public IPv6 is unaffected.

### `WHEEL_TOOL_ALLOW_HOST` — a hole for tests, never for production

Testing the redirect loop, the response cap and the timeout needs a real server, and the SSRF policy
correctly refuses every address one can be started on. So the engine reads an allowlist:

```
WHEEL_TOOL_ALLOW_HOST=127.0.0.1:8080[,127.0.0.1:9090]
```

- **Exact `host:port` matches only.** No wildcards, no CIDR, no bare hosts — a bare host would permit every
  port on it, and a wildcard would be a range wearing an allowlist's clothes. A malformed entry is a boot
  error.
- **Consulted after the address is resolved and pinned**, so it permits ONE literal target: with
  `127.0.0.1:8080` allowed, `127.0.0.2:8080` and `127.0.0.1:9090` are still refused, and the metadata
  endpoint is never reachable through it.
- **The engine REFUSES TO BOOT when it is set with `WHEEL_ENV=prod`** (non-zero exit, one-line reason naming
  the targets). It is a hole in the SSRF policy; in production that is a refusal to start rather than a
  warning nobody reads.
- When set outside production it is logged at **warn** on every boot, naming the targets. If anyone ever has
  to work out how a tool call reached a local address, that line is the answer — and its absence rules the
  explanation out.
- An empty or whitespace-only value reads as unset, so clearing it does not require deleting it.


`base_url` is checked at config time; every CALL re-checks, because a redirect is a destination nobody
named. Literal and suffix denials first (no DNS), then the host is resolved ONCE and the connection pinned
to the validated address — a name that answers differently a moment later cannot become a different
destination. **Every** resolved address must be public, not just the one chosen. Redirects are followed
manually, re-checked per hop, max 3, and the body is sent on the FIRST HOP ONLY so credentials do not
follow a redirect off-origin. 30s timeout, 5 MiB response ceiling.

## MCP: the board as tools (§3c #1)

The CLI is for scripts and humans. **MCP is what an LLM should use**, because a tool call is structured all
the way down — a body passed as argv goes through a shell first, where backticks and `$(…)` are substituted
before `wheel` ever sees it, and what arrives is silently not what was sent.

Every agent is started with an MCP config written to its run directory:

```jsonc
{ "mcpServers": { "wheel": {
    "type": "stdio", "command": "wheel", "args": ["mcp-serve"],
    "env": { "WHEEL_TOKEN_FILE": "/data/run/<node id>/token" } } } }
```

The token is passed as a **file path**, never a value — argv is world-readable across uids (§5b).

`wheel mcp-serve` speaks JSON-RPC 2.0 over stdio: `initialize`, `ping`, `tools/list`, `tools/call`. A
notification (no `id`) is never answered. The tool LIST comes from `GET /v1/cli/mcp/tools` rather than being
compiled in, so it reflects the caller's **current** wires — a tool node wired after the agent started
appears without a restart.

**Built-in tools**: `msg` · `ask` · `sent` · `read` · `write` · `rm` · `ls` · `query` · `secret_get` · `inbox` ·
`whoami` · `connections` · `ctx_clear` · `usage`. Each maps to the `/v1/cli/*` route that already implements it,
so there is one implementation of what a tool does and nothing to drift. `ask` is `msg` with `await_secs`
(§5c): its content is the recipient's answer, and anything but `consumed` is a tool error that says why.

`run` is deliberately **absent** until script nodes exist (M2). A tool whose route returns 404 teaches a
model that the board is unreliable, and it stops trying things that would have worked.

**Tool-node operations** appear as `<tool>__<op>` (§3d rule 7), with only the agent-fill fields in the input
schema — the same projection `GET /v1/tools/:id/ops` returns, so what the model is offered and what the
engine accepts are the same list. Only the FIRST `__` splits node from operation.

Descriptions name the nodes the caller can actually reach (`"Send a message to another agent: reviewer,
editor"`), which is the difference between a model guessing an address and knowing one. An agent wired to
nothing is told so plainly rather than shown a dangling list.

**A denial is a tool error, not a protocol error.** A wire refusal comes back as a successful JSON-RPC
response with `isError: true` and the engine's own message, so the model reconsiders and tries something
else. Reported as a protocol error it would tell the harness the server is broken, and it would stop asking.
