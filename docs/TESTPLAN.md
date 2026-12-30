# Wheel — Test Plan & Acceptance Criteria

Owner: QA. Source of truth for *what "done" means*, derived line-by-line from
`docs/ARCHITECTURE.md`. If a criterion here contradicts the architecture doc, the architecture doc
wins and this file is the bug — tell me and I'll fix it.

**Every criterion has an ID.** Tests reference the ID; bug reports quote the ID; `qa/BUGS.md`
tracks failures by ID. If you're implementing something and want to know when it's finished, find
its ID here.

## 0. Conventions

**ID scheme:** `<AREA>-<thing>-<case>`, e.g. `WM-agent-ctx-read`, `API-auth-owner-404`.

**Areas:** `NODE` data model · `WM` wire matrix · `TOOL` tool nodes (§3d) · `MSG` message delivery · `INJ` injection &
ephemeral context · `ENG` engine control plane · `CLI` the `wheel` binary · `API` public API ·
`ING` ingress · `SEC` isolation & secrets · `COMMS` §3c comms hardening · `E2E` browser ·
`PERF` soak · `BACK` sandbox backends · `EXT` extension providers and languages (task 32).

**Severity** (used in `BUG:` reports): **S1** data loss / security / privilege escalation ·
**S2** spec violation · **S3** wrong but has a workaround · **S4** polish.

**Status legend** in the tables: `todo` not implemented · `red` implemented, failing ·
`green` passing · `n/a` deferred past M3.

**Hermeticity is non-negotiable.** No test in CI touches the real Anthropic/OpenAI APIs. The fake
harness (`qa/harness/`, image `wheel-engine:test`) stands in. `make test-live` is opt-in, run by
humans, never in CI.

**A denied operation must be denied in BOTH places.** API-side validation and engine-side
validation are independent defences; a test that only checks the API would pass while the engine
is wide open to anything that reaches it directly. Every `deny` case below is asserted twice.

---

## 1. NODE — data model & validation (§3)

| ID | Criterion |
|---|---|
| `NODE-name-charset` | Name matches `^[a-z0-9][a-z0-9-_]{0,62}$`. Reject: leading `-`/`_`, uppercase, spaces, empty, 64+ chars, unicode homoglyphs, `..`, `/`. |
| `NODE-name-unique` | Name unique per project; duplicate create → 409, and the existing node is untouched. |
| `NODE-name-rename-table` | Renaming a `table` node renames sqlite table `t_<old>` → `t_<new>`; data survives; old name is gone. |
| `NODE-name-rename-collide` | Rename onto an existing name → 409, no partial rename (node name AND `t_` table both unchanged). |
| `NODE-type-closed` | `type` outside the 8 known values → 400. |
| `NODE-config-tagged` | `config` is validated against the node's `type`; a `ctx` config on an `agent` node → 400. |
| `NODE-config-unknown-key` | Unknown key in `config` → 400 (fail closed; silently dropping config is how features get "implemented" and never run). |
| `NODE-state-not-config` | `status`, `session_id`, `last_activity`, `last_error` are reported in `state` and are NOT accepted as `config` input; attempting to set them is ignored or 400, never persisted. |
| `NODE-position-float` | `position.x/y` accept floats incl. negative; round-trip without precision loss. |
| `NODE-delete-cascade` | Deleting a node deletes all wires referencing it in BOTH directions; no orphan wire rows remain. |
| `NODE-delete-table-drops` | Deleting a `table` node drops `t_<name>`. |
| `NODE-delete-chest-dir` | Deleting a `chest` node removes `/data/chest/<node_id>/` and all blobs. |
| `NODE-delete-vault-keys` | Deleting a `vault` node destroys its ciphertext; keys are unrecoverable afterwards. |
| `NODE-agent-config` | `agent`: `harness ∈ {claude, codex}`, `system_prompt` required, `run_on_startup`/`ephemeral_context` bool, `model` optional-nullable. Bad harness → 400. |
| `NODE-table-columns` | `table`: column `type ∈ {text,integer,real,blob,json}`; bad type → 400; column names validated against the same charset rule (SQL injection via column name → 400). |
| `NODE-endpoint-path` | `endpoint`: `path` must lead with `/`, contain no `..`, no `//`, no null byte; `method ∈ {GET,POST,PUT,DELETE}`; `response_mode ∈ {ack,script}`. |
| `NODE-endpoint-auth` | `auth` is `{mode:"none"}` or `{mode:"bearer", vault_ref}`; `bearer` without `vault_ref` → 400; any other mode → 400. |
| `NODE-endpoint-path-collide` | Two endpoints with the same method+path → 409. |
| `NODE-script-lang` | `script`: `language ∈ {python,ts,js}`; `timeout_secs` defaults to 60, must be > 0 and ≤ a documented ceiling. |
| `NODE-mcp-transport` | `mcp`: `stdio` requires `command`; `http` requires `url`; supplying both/neither → 400. |
| `NODE-tool-config` | `tool`: `kind: "http"`, valid `base_url`, `operations[]` each with unique slug `id`, method, path, `enabled`, and a `Fill` for every param/body field. Bad `fill.mode` → 400. |
| `NODE-vault-writeonly` | `vault.config.keys` lists key NAMES only; values are never accepted here. |
| `NODE-schema-roundtrip` | Every node type round-trips create → `GET /v1/board` → update → read without field loss or type coercion. |
| `NODE-state-always-present` | `GET /v1/board` returns every node as `{...node, state}` with `state` **always present** — `null` for non-agent types, never omitted. A consumer must not have to distinguish "absent" from "null". |

---

| `NODE-valid-accepted` | The engine **accepts** every valid fixture. Asserted alongside the rejections: an engine that refused all input would otherwise score a perfect record on the negative cases and read as maximally secure. | S2 |
| `NODE-engine-enforced-count` | Every config the schema wrongly accepts (BUG-001) is rejected by the live engine, and the count is asserted — so a regression that loosens one of them is red even while the schema stays loose. | S2 |

---

## 2. WM — wire matrix (§3), exhaustive

All **300** cells (10 node types × 10 × 3 wire types) are enumerated in
**`qa/fixtures/wire_matrix.json`**, generated from the contract by
`qa/tools/gen_wire_matrix.py`. **27 allow, 273 deny.** `make check` fails if the fixture drifts
from the generator, so the doc, the fixture and the tests can't disagree.

The 57 cells touching an `extension` node (1 allow: `extension → agent` send) can't be exercised live
yet, because the engine refuses to create an extension node until a kind is registered.
`WM-extension-create-refused` covers them instead. The per-cell rows below therefore run over the
other 243 cells: 26 allow, 217 deny.

IDs are `WM-<from>-<to>-<type>`, e.g. `WM-agent-ctx-read` (allow),
`WM-table-agent-send` (deny). `tool`'s and `endpoint`'s only outgoing `read` wire is → `vault`.

| ID | Criterion |
|---|---|
| `WM-create-allow` | Each of the 26 allowed cells: `POST /v1/wires` → 201, wire appears in `GET /v1/board` on the FROM node's outgoing list. |
| `WM-create-deny` | Each of the 217 denied cells: `POST /v1/wires` → 4xx with a machine-readable reason; no wire row is created. |
| `WM-engine-deny` | Same 217, posted directly to the **engine** control plane, bypassing the API → rejected. Independent defence. |
| `WM-extension-create-refused` | With no extension kind registered, `POST /v1/nodes` for an `extension` node is refused (not 200/201) and no node is created. This stands in for the 57 extension cells until a kind exists to build a live extension node with; `WM-export-conformance` still pins the extension → agent (send) cell statically. |
| `WM-enforce-runtime` | For each allowed cell, the corresponding `wheel` CLI call succeeds; for each denied cell, it fails with **exit 3** and touches nothing. |
| `WM-write-implies-read` | A `write` wire to table/chest grants read too (`wheel table query` works with only `write` wired). |
| `WM-read-not-write` | A `read` wire does NOT grant write: INSERT via a read-only table wire → exit 3; `wheel chest put` → exit 3; `wheel write <ctx>` → exit 3. |
| `WM-no-wire-denied` | With no wire at all, every CLI verb against that node fails exit 3 — including read verbs, and including nodes that don't exist (same error, no existence oracle). |
| `WM-wire-revoked` | Deleting a wire revokes access for an **already-running** agent without restart; the next CLI call fails exit 3. |
| `WM-token-scope` | A node's token grants exactly its own wires: agent A's token used against agent B's wired nodes → exit 3. Token forgery / swapping is rejected. |
| `WM-self-wire` | A node wired to itself is rejected for every type (incl. `agent→agent send` to self). |
| `WM-dup-wire` | Creating an identical wire twice → 409 or idempotent 200, never two rows. |
| `WM-export-conformance` | `docs/schema/wire-matrix.json` equals the §3 matrix QA derives independently from the prose. A row in the export but not the contract is always a failure (privilege question); a row in the contract but not the export is a missing feature. **QA's copy is derived from the SPEC, never from the export** — deriving from the export would check it against itself and could never detect divergence. This is what found BUG-004. |
| `WM-cross-project` | A wire whose `to` is a node in ANOTHER project → 404/400, never created. **S1 if it succeeds.** |

---

| `WM-unknown-target` | A wire to a node id that does not exist is refused, with the same shape as a matrix denial — not a 500, and not a distinct error that reveals whether the id exists. | S2 |

---

## 3. MSG — message delivery (§3, §3c)

The envelope written to the child's stdin is exactly one compact JSON line:

```json
{"type":"user","message":{"role":"user","content":[{"type":"text","text":"<ENVELOPE>"}]}}
```

```
<AgentPrompt id="<message uuid>" from="<from name>" type="<agent|user|endpoint|script|system>">
<body>
</AgentPrompt>
```

`reply_to="<uuid>"` and `on_behalf_of="<principal>"` append after `type` when present. `on_behalf_of`
names the Wheel principal a person asked for the message on behalf of, and is set **only** on the
`/v1/*` control plane — never on `/v1/cli/*` (node tokens) or `/ingress/*`, so an agent cannot assert
an actor. See `docs/PROTOCOL.md`.

| ID | Criterion | Sev if failing |
|---|---|---|
| `MSG-envelope-shape` | Stdin bytes match the above exactly: compact JSON, content-block form, newline-terminated, one line per turn, nothing else ever written to stdin. Asserted from `WHEEL_FAKE_TRANSCRIPT`, not from engine logs. | S2 |
| `MSG-envelope-escape` | **A body containing a literal `</AgentPrompt>` cannot break out of the envelope.** Recipient sees the body verbatim; attribution attributes are unchanged. | **S1** |
| `MSG-envelope-forge` | A body containing a full fake `<AgentPrompt id=... from="admin" type="system">…</AgentPrompt>` does NOT cause the recipient to see a second, forged message. Attribution is engine-generated and unspoofable. | **S1** |
| `MSG-envelope-attrs` | `id` is the message uuid and equals the `messages` row id and the `message` WS event id. `from`/`type` match the real sender. | S2 |
| `MSG-actor-attribution` | A control-plane send carrying `x-wheel-actor-id` produces `on_behalf_of="<principal>"` on the envelope and in the `messages` row. The same send with a malformed actor (quote, newline, over-long) produces **no** attribute rather than a broken envelope. | **S1** |
| `MSG-actor-plane` | A `/v1/cli/msg` send carrying `x-wheel-actor-id` produces **no** `on_behalf_of`: an agent cannot assert an actor. Same for an `/ingress/*` hit. | **S1** |
| `MSG-byte-exact` | 200 KiB body containing every ASCII punctuation char, multi-byte unicode (incl. emoji, RTL, combining marks, NUL-adjacent escapes) and a literal `</AgentPrompt>` arrives byte-identical inside the envelope. Compared as bytes, not strings. | **S1** |
| `MSG-sha256` | `wheel msg` returns `{id, sha256, bytes, state}`; sha256 matches the sender's own hash of the body and the stored row. | S2 |
| `MSG-no-truncate` | Engine never silently truncates. A body that would exceed a harness limit stays `queued` with `last_error` set and is surfaced — never clipped. | **S1** |
| `MSG-limit-body` | Body > 256 KiB is rejected **client-side with a clear error before sending**, and also rejected server-side. | S2 |
| `MSG-limit-ctx` | ctx / table-row value > 1 MiB rejected both sides. | S2 |
| `MSG-limit-chest` | Chest blob > 50 MiB rejected both sides. | S2 |
| `MSG-state-machine` | States advance `queued → delivered → consumed`; `consumed` only once the harness reports the turn complete (`result` event). No state skips, no backwards transitions. | S2 |
| `MSG-state-event` | Every transition emits a `message` WS event carrying the same id. | S3 |
| `MSG-queue-stopped` | Messages to a stopped agent persist as `queued` and are not lost across engine restart. | **S1** |
| `MSG-queue-drain-order` | On start, the queue drains in `created_at` order, one at a time. | S2 |
| `MSG-one-in-flight` | The next message is written to stdin only after the previous turn completes; never two turns in flight. | S2 |
| `MSG-inbox-list` | `wheel inbox [--since] [--limit]` lists received messages. | S2 |
| `MSG-inbox-reread` | `wheel inbox <id>` returns the body **byte-identical to what was written into the transcript** — a garbled delivery is recoverable. | S2 |
| `MSG-inbox-scope` | An agent's inbox shows only ITS messages. Reading another node's inbox → exit 3. | **S1** |
| `MSG-from-user` | UI chat messages arrive with `from_node = user`, envelope `type="user"`. | S3 |
| `MSG-durable-restart` | `messages` rows (id, sha256, bytes, state, timestamps, last_error) survive container restart. | S2 |
| `MSG-error-turn` | `result.is_error=true` → agent `status=error`, `last_error` = `result.result`; the message is marked `consumed` with `error=true`. | S2 |
| `MSG-poison-once` | **A message is consumed exactly once and never redelivered**, even when its turn errored. Assert across a restart: a poison message must not resurrect and loop forever. | **S1** |
| `MSG-fairness-user-cap` | The user lane drains at most **3 consecutive** user messages before one normal-lane message is delivered. | S2 |
| `MSG-fairness-aging` | A normal-lane message older than **60 s** is promoted to the front, so user chatter cannot starve agent traffic indefinitely. | S2 |
| `MSG-priority-lane` | User messages are ordered ahead of queued agent/endpoint/script messages, but are never injected mid-turn (single writer). | S2 |

| `MSG-send-receipt` | `wheel msg` returns `{id, sha256, bytes, state}` (§3c #3); the sha256 is of the body as sent and the id is the envelope id. | S2 |
| `MSG-byte-count` | The `bytes` in the receipt equals the body's real byte length — not its character count, which differs for every non-ASCII body. | S2 |
| `MSG-escape-exact` | A body containing a literal `</AgentPrompt>` is escaped by the engine and arrives byte-identical inside the envelope. | **S1** |
| `MSG-escape-complete` | Every occurrence is escaped, not just the first, and an already-escaped sequence is not double-escaped into a different string. | **S1** |
| `MSG-exactly-once` | A message is consumed exactly once. A turn ending in `result.is_error` marks it consumed with `error=true` and never redelivers it — poison messages must not loop (§"Message delivery contract"). | **S1** |
| `MSG-limit-body-accepted` | A body at exactly the 256 KiB limit is accepted and delivered intact; the limit is a boundary, not an approximation. | S2 |

---

### 3a. Single writer & the user priority lane (§3c #12)

The engine's per-agent delivery loop is the **only** thing that ever writes to a child's stdin.
User messages take a priority lane ahead of queued agent/endpoint/script messages, but are
**never** injected mid-turn. All of these are asserted from `WHEEL_FAKE_TRANSCRIPT` — the raw
bytes the child received — because the engine's own view of what it sent is the thing under test.

| ID | Criterion | Sev |
|---|---|---|
| `MSG-single-writer` | The transcript is always a sequence of **whole JSON lines**. No interleaved, split or partial writes, ever — under concurrent sends, ingress hits, script sends and UI sends at once. Asserted by parsing every transcript line strictly and byte-counting. | **S1** |
| `MSG-no-midturn` | Agent is mid-turn (scripted slow turn via `WHEEL_FAKE_SCRIPT` `{"sleep":N}`); a user message sent during it appears in the transcript **only after** that turn's `result` event. Not one byte earlier. | **S1** |
| `MSG-priority-user` | With 3 agent messages already queued and 1 user message sent after them, the **user's is delivered first**; the 3 then drain in their original order. | S2 |
| `MSG-priority-order` | Two rapid user sends arrive **in send order**, each as its own turn — the priority lane is FIFO within itself, not a stack. | S2 |
| `MSG-priority-no-starve` | A steady stream of user messages does not starve queued agent messages forever; document and assert the fairness rule. | S3 |
| `MSG-queued-next` | The message the delivery loop will send next reports state `queued (next)`, so the UI can show the user exactly when their message lands. | S3 |
| `MSG-stdin-sole-path` | No path other than the delivery loop can reach a child's stdin — not the log/exec routes, not the built-in MCP server, not script nodes. Asserted by attempting each. | **S1** |
| `MSG-interrupt` | `POST /v1/agents/:id/interrupt` cancels the in-flight turn per the harness protocol and then delivers the user's message. Never implicit — no other action interrupts a turn. *(M2)* | S2 |
| `MSG-draft-local` | The chat box draft is client-side only (localStorage per agent, survives reload) and creates no `messages` row until Send. *(Web)* | S3 |

---

## 4. INJ — ctx injection & ephemeral context (§3)

| ID | Criterion |
|---|---|
| `INJ-on-start` | ctx markdown from every `ctx→agent send` wire is present in the composed system prompt at start — asserted from the fake's **first event**, i.e. what the child actually received. |
| `INJ-multi-ctx` | Multiple wired ctx nodes are all injected as `\n\n# Context: <ctx name>\n<markdown>`, **ordered by ctx node name in byte order** — stable and board-position-independent. Asserted by wiring ctx nodes created out of order and checking the composed prompt. |
| `INJ-after-clear` | Injection is re-applied after every context clear, not just the first start. |
| `INJ-edit-visible` | Editing a ctx node's markdown changes what the next start/clear injects. |
| `INJ-unwired-absent` | A ctx node NOT wired to the agent never appears in its prompt. **S1** if it leaks. |
| `INJ-system-prompt` | The agent's configured `system_prompt` is present alongside injected ctx, in the documented order. |
| `INJ-ephemeral-clears` | With `ephemeral_context: true`, session_id changes after the turn completes. |
| `INJ-ephemeral-reapplies` | After the clear, system prompt + ctx injection reappear in the new session's first event. |
| `INJ-ephemeral-then-drain` | Queue draining resumes after the clear; no message is dropped or double-delivered across the boundary. |
| `INJ-ephemeral-off` | With `ephemeral_context: false`, session_id is stable across turns. |
| `INJ-ctx-clear-cli` | `wheel ctx clear` from inside the agent performs the same clear+reapply. |
| `INJ-run-on-startup` | `run_on_startup: true` starts the agent when the container starts; `false` does not. |

---

| `INJ-order` | Multiple ctx nodes are injected **ordered by ctx node name** (byte order), so the composed prompt is stable and independent of board position (§3, preamble step 3). | S2 |

---

## 5. ENG — engine control plane (§4)

Contract-tested one request per documented route in `docs/PROTOCOL.md` against a real engine
container with an empty board (`ENG-route-*`), then behaviourally.

| ID | Criterion |
|---|---|
| `ENG-route-exists` | Every route documented in PROTOCOL.md exists — distinguishing 404 (missing) from 405 (wrong method). A documented-but-absent route is a doc bug or a code bug; either way it's a bug. |
| `ENG-route-undocumented` | The engine exposes no route that PROTOCOL.md doesn't document (attack surface must be documented surface). |
| `ENG-auth-required` | Every `/v1/*` route without the bearer `WHEEL_ENGINE_SECRET` → 401. |
| `ENG-auth-wrong` | Wrong secret → 401, constant-time compare, no timing oracle. |
| `ENG-cli-token` | `/v1/cli/*` accepts a per-node token, NOT the engine secret; engine secret on a CLI route → 401 and vice versa. |
| `ENG-board-shape` | `GET /v1/board` returns `{nodes: [Node+state], project}` matching the exported JSON Schema. |
| `ENG-patch-partial` | `PATCH /v1/nodes/:id` with one field leaves the others untouched. |
| `ENG-events-ws` | `GET /v1/events` streams `node.state`, `message`, `log`, `board.changed`; each has the documented shape. |
| `ENG-events-replay` | `GET /v1/agents/:id/log?since=<cursor>` is consistent with what the WS streamed; no gaps, no dupes. |
| `ENG-log-garbage` | A non-JSON line on the harness's stdout is logged verbatim and is **never fatal** (`<<FAKE:GARBAGE>>`). |
| `ENG-log-unknown-event` | Unknown harness event types are logged opaquely and never error (`<<FAKE:NOISE>>` — the real CLI emits `rate_limit_event` and `system/thinking_tokens`, which PROTOCOL.md does not list). |
| `ENG-log-stderr` | Harness stderr is captured with `stream=stderr` and never parsed as JSON. |
| `ENG-child-crash` | `<<FAKE:CRASH>>` (SIGKILL) → agent goes to `error`, engine stays up, restart works. |
| `ENG-child-exit` | Non-zero exit mid-stream → `status=error`, `last_error` populated. |
| `ENG-auth-states` | `/auth/begin` → `/auth/complete` moves an agent out of `needs_auth`; `GET /auth` reports truthfully. Driven by `WHEEL_FAKE_AUTH`. |
| `ENG-lifecycle` | start/stop/restart/clear are idempotent; double-start doesn't spawn two children; stop kills the child and reaps it (no zombies). |
| `ENG-spawn-env` | §4b: engine starts with `WHEEL_PROJECT_ID`, `WHEEL_ENGINE_SECRET`, `WHEEL_VAULT_KEY`, `WHEEL_DATA_DIR`, `WHEEL_LISTEN`, `WHEEL_LOG=json`; missing/invalid any of them → **exit non-zero within 10s with a one-line reason**, not a hang. |
| `ENG-spawn-healthy` | `GET /healthz` is 200 within 10s of start; the host's `start` blocks until green or 504s at 30s. |
| `ENG-spawn-listen` | `WHEEL_LISTEN=tcp://…` and `unix://…` both work; in process mode the socket is owned by the project uid, mode-restricted, and **not** reachable over TCP. |
| `ENG-sigterm` | SIGTERM stops children and flushes sqlite within 15s, exits 0; no data loss, no orphaned harness processes. |
| `ENG-restart-persist` | Board, messages, table data and chest blobs all survive an engine restart. |

### 5a. Agent lifecycle — statuses, idle parking, and the root trap (§3c #13/#14)

Statuses: `stopped | starting | needs_auth | running | idle | parked | budget_exhausted | error`.

| ID | Criterion | Sev |
|---|---|---|
| `ENG-root-refusal` | Running the harness as **uid 0** with `--permission-mode bypassPermissions` is refused by the real CLI: exit 1, **empty stdout**, stderr `--dangerously-skip-permissions cannot be used with root/sudo privileges`. The engine must report a **configuration error**, NOT `needs_auth`. The exit code is identical to an unauthenticated CLI, so anything inferring auth state from the exit code alone will report `needs_auth` forever for a privilege misconfiguration — an unfixable-looking bug. Driven by `WHEEL_FAKE_ROOT=1`, no root container needed. | S2 |
| `ENG-nonroot-child` | Children are spawned non-root and with `IS_SANDBOX=1`. | **S1** |
| `ENG-needs-auth-source` | `needs_auth` is derived from stderr or an explicit probe (`claude auth status --json`), never from the exit code alone. Asserted by making a non-auth failure exit 1 and checking the agent does NOT land in `needs_auth`. | S2 |
| `ENG-park-idle` | After `idle_timeout_secs` (default 300) an idle agent transitions `idle → parked` and its harness **process is stopped**. A parked agent having no live process is correct, not a crash. | S2 |
| `ENG-park-resume` | The next message resumes a parked agent (`parked → starting → running`) with `--resume`, and the **same `session_id`** comes back — proving context was preserved rather than silently reset. | S2 |
| `ENG-park-resume-passes-session-to-child` | The child is spawned with `--resume <the pre-park session id>`, read from the harness's recorded argv. **This is the assertion that matters, and a matching `session_id` column is not it**: the engine could store the id and start a fresh context, and `/v1/board` would look identical. This checks the mechanism by which context survives, not the bookkeeping around it. | **S2** |
| `ENG-park-zero-never-parks` | `idle_timeout_secs: 0` means never park — an agent that must stay hot. | S3 |
| `ENG-park-no-loss` | A message that arrives while parked is not lost and is delivered exactly once after resume. | **S1** |
| `ENG-park-ephemeral` | With `ephemeral_context: true`, parking does not resurrect context that was meant to be cleared. | S2 |
| `ENG-start-after-failure` | An agent that failed to start (`needs_auth`, root refusal, a crash) can be started again after the cause is fixed, and a **new process actually exists**. Asserted by observing the child, never by the status the engine reports about itself — the pre-fix bug returned `200 {"status":"stopped"}` and spawned nothing (BUG-011). Every lifecycle test before this one drove `start` from a clean state, which is why a permanently wedged agent was invisible to the whole suite. | **S1** |
| `MSG-delivered-means-delivered` | `delivered` means the bytes reached a **live** child's stdin. A message written to a dead child's pipe is not delivered: it stays queued or requeues, and is never marked delivered against a process that no longer exists (BUG-011). | **S1** |
| `ENG-one-process` | **Exactly one harness process per agent at any time.** 10 messages sent within 100 ms produce ONE process and 10 sequential turns. Start is idempotent: a second start while running is a no-op returning the existing session. | **S1** |
| `ENG-budget` | `budget.max_turns` / `max_usd` exhaustion → `budget_exhausted`, process stopped, event emitted; no further turns run. | S2 |
| `ENG-health-not-liveness` | No test (and no engine health check) uses "a process is alive" as a proxy for "the agent is healthy" — `parked` is healthy and processless. | S3 |

---

### 5b. Credential routing into the child (§4, §5b)

An agent's credential is only useful if it reaches the child in the **variable that harness
actually reads**. Every criterion here is asserted from *outside* the engine, against
`WHEEL_FAKE_ENV_DUMP` — one record per spawn, written by the fake harness, naming which
credential variables were set and the sha256 (never the value) of each. The engine's own log
cannot be the evidence, because the engine is what is under test.

The failure this catches is nasty because it is invisible: a mis-routed credential is rejected
at request time and surfaces as `needs_auth`, so the operator is told their perfectly valid
token is wrong.

| ID | Criterion | Sev |
|---|---|---|
| `AUTH-cred-oat-var` | An `sk-ant-oat…` setup-token arrives as **CLAUDE_CODE_OAUTH_TOKEN and nothing else**. | S2 |
| `AUTH-cred-oat-not-as-key` | The same token is **not also** exported as `ANTHROPIC_API_KEY` — belt-and-braces exporting both would be rejected by the API. | S2 |
| `AUTH-cred-key-var` | An `sk-ant-api…` key arrives as **ANTHROPIC_API_KEY and nothing else**. | S2 |
| `AUTH-cred-oat-value` / `AUTH-cred-key-value` | The credential that arrives is byte-identical (by sha256) to the one stored — routed to the right variable *and* not mangled on the way. | S2 |
| `AUTH-cred-no-stale` | Replacing a credential clears the variable the previous one used; a spawn never carries two credentials because an earlier auth left one behind. | **S1** |
| `AUTH-codex-advertised` | The full engine advertises `codex` in its registered harness list. | S2 |
| `AUTH-codex-node-accepted` | Placing a `harness: codex` node succeeds when its adapter is registered. | S2 |
| `AUTH-codex-adapter` | Starting a Codex node launches `codex-acp`; it must not silently run Claude. | S2 |
| `AUTH-cred-codex-value` | The key observed by the Codex child matches the credential stored for that node. | S2 |
| `AUTH-cred-codex-var` | A codex agent's key arrives as **CODEX_API_KEY**, never `OPENAI_API_KEY` — the latter is reported as present by `codex doctor` and authenticates nothing. | S2 |
| `AUTH-cred-config-dir` | `CLAUDE_CONFIG_DIR` / `CODEX_HOME` are set per node, so two agents never share a credential store. | **S1** |
| `SEC-no-secret-in-argv` | No credential appears in the child's argv — argv is world-readable across uids (§5b). Asserted from the dump's own record of argv. | **S1** |

### 7b-ii. A declared key is not a credential (ADVERSARY 028)

Production `wheel-dev` showed six agents reporting `authenticated: true, mode: env,
source: secrets` against a vault that had **no value stored for any key**. Declaring a key
name in `vault.config.keys` is a statement of intent; only a `PUT` puts a secret in it. The
engine was reading the declaration and answering as though it had read a credential, so every
agent started with a blank token in its environment and failed at the provider — which
surfaces as "your perfectly valid token is wrong", the single most expensive wrong answer in
this system.

| ID | Criterion | Sev |
|---|---|---|
| `AUTH-declared-key-not-credential` | A vault DECLARING `CLAUDE_CODE_OAUTH_TOKEN` with no value PUT ⇒ `GET /v1/agents/:id/auth` says `authenticated: false`, and start lands in `needs_auth` — never `starting` with an empty variable. | **S1** |
| `AUTH-declared-key-not-credential/positive` | **Positive control, and the reason the one above means anything:** `PUT` a value ⇒ `authenticated: true, mode: env`; `DELETE` it ⇒ `false` again. Without this pair an engine that reported `false` for everything would satisfy the criterion above perfectly. | **S1** |

### 11d. WEB — the auth panel tells the truth while it is still loading

| ID | Criterion | Sev |
|---|---|---|
| `WEB-auth-panel-no-flash` | With a DELAYED `/auth` response the sign-in form is never mounted and then unmounted. A panel that renders sign-in before it knows, and retracts it a moment later, teaches the operator that the UI guesses — and the guess is about whether their agent is authenticated. Asserted across the pending window, not after it settles. | S2 |
| `WEB-auth-signin-reachable-in-env-mode` | In `mode: env` a sign-in disclosure still EXISTS and opens the OAuth panel, with `save_to_vault` preselected to the vault the credential came from. An agent credentialed from a vault must still be re-authenticable without hunting: env mode is where a token expires and nobody can replace it. | S2 |

### 7b-i. The child's environment is the engine's, minus everything (ADVERSARY F015)

The engine holds `WHEEL_ENGINE_SECRET` (authority over the whole board) and `WHEEL_VAULT_KEY`
(decrypts every vault in the project, wired or not). Both were inherited by every agent child
until `5b74640`; a process can always read its own `/proc/self/environ`, so this was full
board compromise from any agent, and no uid separation would have helped.

SDK's unit test asserts the two names are absent from the spawn spec. These assert the same
property from **inside a real child in a real container** — the environment the kernel actually
handed it — and add the case a name check cannot reach.

| ID | Criterion | Sev |
|---|---|---|
| `SEC-child-env-no-wheel-engine-secret` | `WHEEL_ENGINE_SECRET` is absent from a spawned child's environment. | **S1** |
| `SEC-child-env-no-wheel-vault-key` | `WHEEL_VAULT_KEY` is absent from a spawned child's environment. | **S1** |
| `SEC-child-env-no-secret-under-any-name` | Neither secret's **value** appears under *any* variable name, found by sha256 rather than by name. `env_clear()` plus an allowlist is exactly the shape where a secret can come back under a new name, and a name-based check would pass. | **S1** |
| `SEC-child-env-keeps-essentials` | `PATH`, `WHEEL_NODE` and `WHEEL_TOKEN_FILE` are still present — an over-aggressive `env_clear()` breaks every agent while passing every leak assertion above it. | S2 |
| `SEC-child-env/sentinel-works` | **Positive control.** A vault value the agent *is* wired to is located by the same digest search. Gates the two assertions above: if this is skipped or red, they report `skip`, never green — an absence found by a broken search is not evidence. | S2 |

**Standing constraint — a test harness must not be configured by inherited environment.**

The engine gives a child an empty environment plus a short allowlist. Any fake, probe or
harness that takes its instructions from an inherited `WHEEL_FAKE_*` variable is therefore
**wrong by construction**: it either stops working the moment the boundary is tightened, or
it only keeps working because the boundary leaks. Both readings are bad, and the second is
worse — a harness that still works is evidence the thing under test is broken.

The temptation, every time, is to ask for one more name on the allowlist. A deny-by-default
list that grows test-only entries has stopped being one, and the hole is in exactly the
boundary these tests exist to check.

So: fakes read `/data/wheel-fake.json` (per-node overrides keyed by `WHEEL_NODE`); the
environment is consulted only when a fake is run *directly* by a test that spawned it, where
there is no boundary to cross. This applies to anything QA ships into the sandbox image, not
just the two harnesses. (PM ruling, 2026-09-06, from ADVERSARY F015.)

---

### 5b. Table-node naming — a deliberate divergence from §3

§3's node-name rule (`^[a-z0-9][a-z0-9-_]{0,62}$`) permits `-` for every node type. The engine
narrows it for **table** nodes only, because the name becomes the sqlite table `t_<name>` and
`-` is a subtraction operator there. Refusing beats mangling, and refusing at creation beats
refusing on first write.

**This divergence is with PM.** Either the contract narrows for table nodes, or the engine
quotes identifiers. Until then these assert the behaviour, so whichever way it is ruled the
tests are updated deliberately rather than drifting.

| ID | Criterion | Sev |
|---|---|---|
| `VAL-table-name-identifier` | A table node named with `-` is refused at **creation**, with a message naming both the offending character and the fix. | S3 |
| `WOW-table-survives-restart` | A table node whose sqlite table is gone — the state a database restore leaves behind — is re-ensured on the next read and returns empty, rather than `no such table: t_<name>` about a node the board is still showing. Found in production by the wheel-dev `pm` agent's first three commands: the table is created at node CREATE and re-ensured nowhere, so a fresh project is fine and a restored one is quietly broken. | **S1** |
| `WOW-table-survives-restart/columns` | The re-created table accepts the node's **configured columns**. A table rebuilt without them is a different bug wearing the fix's clothes. | **S1** |
| `CLI-error-has-a-cause` | No CLI failure prints an errorless string. Found in production: `wheel inbox` printed exactly `engine error` — no code, no message. An agent reading that cannot tell a denied wire from a missing node from a broken engine, and neither can the operator reading the transcript later. Asserted across several failing commands, because one fixed message proves only that one call site was fixed. Internal errors must still name a request id so the cause is findable in the log. | S2 |
| `AUTH-refresh-outlives-access-token` | An agent authenticated by OAuth is **still running, untouched, past the original access token's expiry** — the refresh happened without operator action. This is the acceptance the operator judges it by, so it is asserted as the operator would see it: the agent is alive after the moment the first token died, not merely that a refresh endpoint returned 200. | **S1** |
| `AUTH-refresh-vault-updated` | After a refresh the vault holds the **refreshed** pair, not the original. An agent that keeps running on an in-memory token while the stored one is stale works until it restarts, and then fails for a reason nobody connects to the refresh. | **S1** |
| `AUTH-durable-only-when-declared` | A credential is treated as durable **only when the store says so** (setup-token / api-key kinds). An unknown kind stays unknown: the ABSENCE of an expiry must never upgrade a credential's status. Absence of evidence read as evidence is the same error as a green from a check that never ran. | **S1** |
| `AUTH-refresh-failure-is-visible` | A refresh that fails puts the agent in `needs_auth` with a stated reason — not a silent death, not a spin. The operator's first symptom must not be an agent that quietly stopped working overnight. | S2 |
| `AUTH-refresh-not-in-log` | Neither the refreshed access token nor the refresh token appears in the agent log, the transcript, or `/v1/board`. A credential that rotates is still a credential; rotation is not redaction. | **S1** |
| `VAL-table-orphan-on-type-change` | Changing a table node's `type` must not orphan `t_<name>`. SDK's finding: the table outlived the node — invisible on the board, undroppable, and **adopted** by the next table node with that name, bringing its old rows and old columns, so a write of the new node's configured columns fails `no such column`. Asserted via the TYPE-CHANGE route specifically: delete-then-recreate passes even with the bug present, because delete always drops the table. | S2 |
| `VAL-table-orphan/claims-name` | Creating a table node whose name matches a pre-existing `t_<name>` CLAIMS the name rather than silently adopting the table. `CREATE TABLE IF NOT EXISTS` is the adoption. | S2 |
| `VAL-table-name-atomic` | That refusal leaves no node behind. A table node that exists but has nowhere to put rows is worse than one that was never created. | S2 |
| `VAL-hyphen-legal-elsewhere` | The same name is accepted for a `ctx` node — the narrowing is table-specific, not a general retreat from §3. Without this, the engine could tighten every node name and the suite above would still be green. | S3 |

---

### 5c. Post-deploy healthchecks (incident #2)

A deploy reporting success is not evidence that anything is reachable. The only evidence is a
request from outside, after the deploy, to the path the service's own config declares. Run by
`qa/tools/deploy_healthcheck.py` with `WHEEL_DEPLOY_API` set; skips by name when nothing was
deployed.

| ID | Criterion | Sev |
|---|---|---|
| `DEPLOY-healthz-declared` | Every service in `infra/railway/settings.json` declares a `healthcheckPath`. One that declares none is called healthy by Railway the moment its container boots — "the process started", not "it can serve", which is what incident #2 actually was. **`wheel-host` currently declares none.** | S2 |
| `DEPLOY-healthz-reachable` | `GET <deployed base><configured path>` answers 200 from outside. The path is read from the config, never typed here: a gate curling a hardcoded path keeps passing after the config moves, and is then testing itself. | **S1** |
| `DEPLOY-healthz-is-ours` | The 200 carries our health body. A parked page, an edge cache or another service on the domain answers 200 just as happily, so status alone proves only that something on the internet replied. | S2 |
| `DEPLOY-healthz-host` | The same for `wheel-host`. It has no public domain by design (§5b), so this needs an API-proxied liveness route; **skipped by name** until API adds one — the host holds every project's engine secret, and "never checked" must not read as "fine". | S2 |
| `DEPLOY-web-referrer-policy` | With `WHEEL_DEPLOY_WEB` set, the deployed web answers `/sign-in?next=%2Fapp%2Finvite%2Fx` and `/app/invite/x` (redirect not followed) with exactly ONE `Referrer-Policy`, `no-referrer`. Middleware is the only source since web 7b003a6; a second one (vercel.json, `next.config` `headers()`, the edge) can undo it and leak the invite token as a Referer, and no unit test sees a header the platform adds. Skipped by name without the variable. Meaningful only once a deploy includes 7b003a6. | S2 |

### 5b. MCP — the board as tools a model can call (§3c #1)

Driven the way Claude drives it: `wheel mcp-serve` as a child process speaking
line-delimited JSON-RPC 2.0 on stdin/stdout — not the HTTP route underneath. The framing is
part of what can break, and a model is the only consumer.

| ID | Criterion | Sev |
|---|---|---|
| `MCP-initialize` | `initialize` returns a protocol version. |
| `MCP-advertised-has-handler` | **Every advertised tool resolves to a handler** — no `-32602 unknown tool`. SDK shipped `run` and `ctx_clear` advertised with nothing behind them; a tool that resolves to nothing teaches a model the board is unreliable and it stops trying things that would have worked. Advertising is a promise. A wire denial or bad argument is fine here: the claim is the tool EXISTS, not that the call succeeds. | **S2** |
| `MCP-unknown-tool-is-refused` | **Positive control.** A made-up tool name *is* refused with `-32602`. Without it, a server that answered every name would make the check above pass vacuously. | S2 |
| `MCP-tools-live-wires` | A wire added AFTER `mcp-serve` started appears in the next `tools/list`, same process, no restart — otherwise a model must be restarted to notice a node it was just granted. Must run BEFORE any destructive check: the call-everything sweep invokes `ctx_clear`, which rotates the session, and this then fails with "expired token" while reading like an engine bug. | S2 |
| `MCP-token-rotates` / `MCP-rotated-token-refused` | Tokens rotate on agent start, and a client holding the previous one is refused — otherwise a stopped agent's credential outlives the agent. | **S1** |
| `WM-table-name-hyphen` | A table node named with `-` is REFUSED, the message names the fix, and nothing is silently renamed to `table_1`. PM ruling: §3 permits `-` in node names, a table node's name becomes `t_<name>`, and a node whose address is not what the user typed is unaddressable by the agent that was told about it. | S2 |

---

## 6. CLI — the `wheel` binary (§3c)

Grammar mirrors `yoke`. **Denial is exit code 3** throughout, so scripts can branch on it.

| ID | Criterion |
|---|---|
| `CLI-exit-0` | Success → exit 0. |
| `CLI-exit-3-denied` | **Every wire-denied operation exits 3** with a message naming the node and the missing wire type — distinct from exit 1 (usage/runtime error) and exit 2 (bad arguments). |
| `CLI-exit-nonexistent` | An operation on a node that doesn't exist is indistinguishable from one that's merely unwired: same exit 3, same message. No existence oracle. **S1** if distinguishable. |
| `CLI-msg-argv-warn` | `wheel msg <to> <body...>` warns **on stderr** when the body contains a backtick or `$(`, pointing at `--file`. (This bit us on YOKE: shell substitution silently beheaded messages.) |
| `CLI-msg-file` | `wheel msg <to> --file <path>` and `--stdin` send the body byte-exactly, no shell involvement. |
| `CLI-msg-returns` | `wheel msg` prints `{id, sha256, bytes, state}`. |
| `CLI-msg-no-from` | There is no `--from`; sender is derived from the process token and cannot be spoofed by any flag or body field. **S1** if spoofable. |
| `CLI-ls-bare` | `wheel ls` with no argument lists every keyspace the caller is wired to, with wire type. (YOKE made this operator-only; agents couldn't enumerate their own capabilities.) |
| `CLI-connections` | `wheel connections` explains each wire in plain language. |
| `CLI-whoami` | `wheel whoami` reports the node's own name, type and id. |
| `CLI-read-write` | `wheel read/write <ctx>`, `--file` form, respects read vs write wires. |
| `CLI-table-query` | `wheel table query` runs SELECT; non-SELECT via a read-only wire → exit 3. |
| `CLI-secret-get` | `wheel secret get <vault>/<key>` works with a read wire; unwired → exit 3. |
| `CLI-chest-verbs` | `get|ls|put|rm` respect read/write; `..` in a key → error, never escapes the chest dir. |
| `CLI-run` | `wheel run <script>` returns stdout, stderr and exit code faithfully. |
| `CLI-inbox` | `wheel inbox` / `wheel inbox <id>` per `MSG-inbox-*`. |
| `CLI-limits-clientside` | Over-limit bodies are refused locally with a clear message **before** any network call. |
| `CLI-ceiling-rows` | `wheel read <table>` / `query` return at most **10,000 rows** per call; more requires `--limit/--offset`. The cap is applied, not silently truncating a claimed-complete result. |
| `CLI-ceiling-keys` | `wheel ls` returns at most **10,000 keys**, paged the same way. |
| `CLI-ceiling-timeout` | `script.timeout_secs` > 300 is refused. |

---

| `CLI-msg` | `wheel msg <agent> --file` delivers; sender is derived from the token and never passed. | S2 |
| `CLI-read` | `wheel read <ctx>` returns the markdown over a `read` wire. | S2 |
| `CLI-read-not-write` | A `read` wire does not confer write: `wheel write` over a read-only wire is exit 3. `write` implying `read` is the only direction that holds. | **S1** |
| `CLI-token-file` | The CLI reads its token from `WHEEL_TOKEN_FILE` (0600), never from a command line (§5b: argv is world-readable across uids). | **S1** |
| `CLI-token-scope` | A node token authorises that node's wires and nothing else; it is refused on the control plane (`/v1/board`), and the engine secret is refused on `/v1/cli`. | **S1** |

---

## 7. API — public API (§5)

| ID | Criterion | Sev |
|---|---|---|
| `API-auth-missing` | No `x-auth-token` → 401. | S2 |
| `API-auth-invalid` | Malformed / bad-signature / expired JWT → 401. | S2 |
| `API-auth-alg-none` | `alg: none` or an HS256-signed token where RS256 is expected → 401. | **S1** |
| `API-auth-wrong-key` | Token signed by a different key that isn't in Clerk's JWKS → 401. | **S1** |
| `API-auth-order` | Order is verify JWT → load project → assert `owner_id == jwt.sub` → act. Asserted by timing/behaviour: an invalid token against someone else's project must 401 (not 404), proving verification happens first. | S2 |
| `API-auth-owner-404` | A valid token for a project owned by someone else → **404**, byte-identical to a nonexistent project. No enumeration oracle (status, body, or timing). | **S1** |
| `API-project-crud` | create/list/get/patch/delete round-trip; `GET /v1/projects` works without `x-project-id`. | S2 |
| `API-project-delete` | Delete stops and removes the container AND the volume; no orphan resources. | S2 |
| `API-lifecycle` | start/stop/restart reflect in `status`; idempotent. | S3 |
| `API-proxy-auth` | `/v1/projects/:id/engine/*` enforces the same auth+ownership before proxying, and never leaks `WHEEL_ENGINE_SECRET` to the client. | **S1** |
| `API-proxy-ws` | WS `/engine/v1/events` proxies bidirectionally and closes cleanly when the container stops. | S3 |
| `API-route-parity` | Every route in `docs/API.md` exists (404-vs-405 probe) and no undocumented route does. | S3 |
| `API-dev-interlock-boot` | The dev-auth bypass is interlocked at BOOT, not per request: an API started with `AUTH_DEV_SECRET` set while `WHEEL_ENV != dev` **exits non-zero**. Asserted for `WHEEL_ENV` unset (unset counts as prod — the permissive default is the one that kills you), for a typo (`development`), and for prod. Empty `AUTH_DEV_SECRET` is treated as absent, never as an empty HMAC key. API owns `config_interlock.rs`; QA asserts it independently, from outside the process, because a guarantee this load-bearing should not be checked only by the code that makes it. | **S1** |
| `API-dev-token-hermetic` | The HS256 + `AUTH_DEV_SECRET` path (claims `{sub, iss, exp, nbf}`, `iss` matching `CLERK_ISSUER` exactly) authenticates in dev mode. Two different `sub` values are two tenants — this is how `API-auth-owner-404` is tested without Clerk. Mint via `infra/dev/e2e.py:mint()` (API's implementation, reused not rewritten). | S2 |
| `API-alg-confusion` | In prod any non-RS256 `alg` is rejected on sight, including HS256 signed with the RSA **public** key. | **S1** |
| `API-healthz` | `GET /healthz` needs no auth. | S4 |
| `API-healthz-dependency` | `/healthz` reflects DEPENDENCY health, not just process liveness: while Postgres is unreachable it must not report `ok`. Observed 2026-09-05 after an OrbStack restart — `/healthz` returned `{"status":"ok"}` for a window in which `POST /v1/projects` returned 500. Not filed as a bug (transient, and not deterministically reproducible), but it matters at N replicas: a load balancer keeps a replica in rotation for exactly as long as its health endpoint lies. Test by pausing the postgres container and asserting `/healthz` degrades. | S3 |

---

| `API-auth-accepts-valid` | A token the API's *current* provider issues is accepted. Runs FIRST and aborts the suite: every other assertion in §7 is "this token is refused", and all of them pass against an API that refuses everything. The negatives are only evidence while this is green. | **S1** |
| `API-project-create` | `POST /v1/projects` creates a project owned by the caller's `sub`. | S2 |
| `API-project-list` | `GET /v1/projects` returns the caller's projects and no one else's. | **S1** |
| `API-project-get-own` | The owner can read their own project. | S2 |
| `API-tenancy-list` | A second tenant's list never contains the first tenant's projects — asserted with two real accounts, not two minted subs. | **S1** |
| `API-project-delete-reaps` | `DELETE /v1/projects/:id` stops and destroys the sandbox, not just the row: a deleted project must not leave a running engine holding the tenant's data. | **S1** |

---

## 7a. AUTH-local — local email/password provider (§2, `AUTH_MODE=local`)

Auth is pluggable: `local` (users table, argon2id, API-issued HS256 session JWTs) or `jwks`
(RS256 against a provider's issuer). The `x-auth-token` contract in §7 is unchanged, so every
`API-auth-*` and `API-auth-owner-404` criterion applies identically under both modes and is
re-run per mode. This section covers only what the local provider adds.

Password auth is the one area where we now store a secret we can leak. Two things get
disproportionate weight below: **not telling an unauthenticated caller whether an account
exists** (`AUTH-local-*-enum*`), and **not letting a token minted for one mode work in
another** (`AUTH-local-mode-*`) — a token accepted by the wrong verifier is a full tenant
compromise, and mode-switching is exactly when that happens.

| ID | Criterion | Sev |
|---|---|---|
| `AUTH-local-signup` | `POST /v1/auth/signup {email, password}` creates the user and returns a session token that authenticates on `GET /v1/auth/me`. `me` returns `{id, email, created_at}` and **never** a hash, salt, or params. | S2 |
| `AUTH-local-login` | `POST /v1/auth/login` with correct credentials returns a token equivalent to signup's; `GET /v1/auth/me` agrees on `sub`. | S2 |
| `AUTH-local-logout` | `POST /v1/auth/logout` succeeds. Whether the issued JWT is revoked server-side or merely dropped client-side is a **contract question, not an implementation detail**: if the token still works after logout, that must be documented in API.md as stateless-until-expiry with the expiry stated. Asserted either way — silence is the failure. | S2 |
| `AUTH-local-wrong-password` | Wrong password → 401. Body and status are **byte-identical** to `AUTH-local-no-such-user`. | **S1** |
| `AUTH-local-no-such-user` | Unknown email → 401, byte-identical to the wrong-password response. No "no such account" anywhere, including error codes and headers. | **S1** |
| `AUTH-local-timing` | Wrong password and unknown email take indistinguishable time — the unknown-email path must still perform argon2id work against a dummy hash. Asserted statistically (≥200 samples per arm, medians within noise), because a skipped KDF is a ~100 ms tell that enumerates every user we have. | **S1** |
| `AUTH-local-dup-email` | Signup with an existing email fails and creates no second row. Whether it 409s (an enumeration oracle on the signup route, which is conventional and usually accepted) or returns success-without-account is API's call — the test asserts whichever API.md documents, and that the account count is unchanged. | S2 |
| `AUTH-local-email-normalise` | `Foo@Example.com` and `foo@example.com` are the **same account**. Asserted from both directions: signup A then signup B is a duplicate, and login with either casing works. Without folding, the duplicate check is bypassable and two users own one identity. | **S1** |
| `AUTH-local-email-invalid` | Non-addresses (`""`, `"a"`, `"a@"`, `"@b"`, a 10 KiB string, a header-injection attempt `a@b\r\nX: y`) are rejected at validation, before any DB write. | S2 |
| `AUTH-local-pw-policy` | Passwords shorter than 10 characters are rejected at signup **and** at any password change; the boundary is asserted at 9 (reject) and 10 (accept), counted in characters not bytes (a 10-emoji password is 10). | S2 |
| `AUTH-local-pw-maxlen` | An over-long password is rejected by length **before** hashing (argon2id over a 10 MiB body is a free CPU-exhaustion DoS). Cap documented in API.md; asserted at the boundary. | **S1** |
| `AUTH-local-pw-bytes` | Passwords survive exactly: unicode, spaces, a trailing newline, and an embedded NUL are either accepted and round-trip to a working login, or rejected — never silently truncated at the NUL (a truncating hash makes `"pw\0anything"` log in). | **S1** |
| `AUTH-local-hash-alg` | Stored credentials are argon2id with per-user salt and documented params; the DB column holds no plaintext and no unsalted digest. Asserted by reading the row directly in the integration stack. | **S1** |
| `AUTH-local-no-log` | No password, hash, or session token appears in API logs at any level, on the success path or the failure path — including request-body debug logging and 500 traces. Asserted by grepping captured container logs after driving every auth route. | **S1** |
| `AUTH-local-ratelimit` | Repeated failed logins for one account are rate-limited (429) per API.md. Per-replica limiting is acceptable in v1 (§5) **if API.md says so** — the test asserts the documented behaviour, and records the multiplier N replicas gives an attacker. | S2 |
| `AUTH-local-ratelimit-no-lockout` | Rate limiting must not let a third party lock a victim out permanently: it decays, or is keyed so that an attacker cannot hold a known email locked. Whichever API chooses is documented and asserted. | S3 |
| `AUTH-local-token-alg` | The session JWT is HS256 and the verifier **pins** it: `alg: none`, `alg: RS256` signed with anything, and a token signed with a different secret are all 401. | **S1** |
| `AUTH-local-token-claims` | Token carries `sub` = the user's id, plus `iss`/`exp`/`nbf`; an expired or not-yet-valid token → 401. `sub` is the identity used for `project.owner_id`, so a token whose `sub` is a *different* user's id must not be mintable by that user. | **S1** |
| `AUTH-local-token-not-owner` | Signup does not let a caller choose their own `id`/`sub`/`owner_id` — a `{"id": "<victim uuid>"}` field in the signup body is ignored or rejected, never honoured. | **S1** |
| `AUTH-local-deleted-user` | A token for a deleted user stops working (401/404), and its projects are not reachable by it. | S2 |
| `AUTH-local-tenancy` | Two locally-registered users are two tenants: `API-auth-owner-404` holds between them, byte-identically. This is §7's ownership suite re-run on real local accounts rather than minted dev tokens. | **S1** |
| `AUTH-local-mode-jwks-rejects-local` | Under `AUTH_MODE=jwks`, a token issued by the local provider → 401. The HS256/RS256 split must be enforced by the *verifier*, not by the token's own header. | **S1** |
| `AUTH-local-mode-local-rejects-jwks` | Under `AUTH_MODE=local`, a valid provider (RS256) token → 401. | **S1** |
| `AUTH-local-mode-local-rejects-dev` | Under `AUTH_MODE=local`, a dev HS256 token minted with `AUTH_DEV_SECRET` → 401. Both are HS256, so this is the one confusion the algorithm check cannot catch — it must be caught by key and issuer. | **S1** |
| `AUTH-local-mode-routes` | Under `AUTH_MODE=jwks` the `/v1/auth/*` local routes are absent or 404 — a JWKS deployment must not expose a second, weaker way to mint a token for the same tenancy. | **S1** |
| `AUTH-local-mode-interlock` | `API-dev-interlock-boot` extended: whether `AUTH_DEV_SECRET` is honoured under `AUTH_MODE=local` is an explicit decision, not an accident. Recommendation: the interlock stays as-is (dev secret only when `WHEEL_ENV=dev`) and local mode is orthogonal to it. Asserted against whatever API.md states. | **S1** |
| `AUTH-local-migration` | The users table migration is idempotent and applies to an empty DB; `email` carries a unique constraint (asserted at the DB level, so a race between two concurrent signups cannot create two rows — the constraint is the guard, not the SELECT-then-INSERT above it). | S2 |
| `AUTH-local-signup-race` | Two concurrent signups for the same email produce exactly one account; the loser gets the documented duplicate response, not a 500. | S2 |

**Open question for API (recorded, not blocking):** is there a password-change / reset route in
v1? There is no mail provider until M3 (§3e), so a reset flow has nowhere to send a token.
If v1 ships without reset, `docs/API.md` should say so explicitly — an undocumented gap here
reads as an oversight to anyone auditing us later.

---

## 7a-ii. AUTH-external — the deployer's own identity system (`AUTH_MODE=external`)

Design, threat model and the reasoning behind every refusal: `docs/proposals/external-auth.md`.
Operator contract: `docs/API.md`, "External auth".

`external` replaces the credential path, so every `API-auth-*` and `API-auth-owner-404` criterion in
§7 applies under it unchanged and is re-run per mode. This section covers only what the external
provider adds — and it is weighted the way the threat model is: the things that would be a **total
forgery** get the most rows.

The organising rule: **`external` is only a control if each of its checks is independently
load-bearing.** A suite in which one check masks another passes against a build where the other has
been removed, so every criterion below is mutation-checked — the bug is restored, the named
assertion is watched going red, the fix is restored. A row whose mutant survives is not evidence.

### Mutation results (run of 2026-09-19, against `sdk/external-auth`)

Harness: `qa/tools/mutation_external_auth.py`, which applies each edit, runs the one named test,
and restores the file. Not in `make check` — it edits tracked source, and a merge gate should not
do that to somebody's working tree — so it is a tool for whoever changes `auth/external.rs`, and
this table is the record.

| Mutant | The regression restored | Dies on |
|---|---|---|
| `alg-from-key` | `Validation::new(header.alg)` and the allowlist read from the header, with the `header.alg != entry.alg` guard removed | `external_auth::a_header_algorithm_that_disagrees_with_the_key_is_refused` |
| `allowlist` | the `algs.contains(&entry.alg)` check deleted | `external_auth::an_algorithm_outside_the_allowlist_is_refused` |
| `aud-mandatory` | `aud` dropped from `required_spec_claims` | `external_auth::a_token_with_no_audience_is_refused` |
| `issuer-pin` | `v.set_issuer(..)` deleted | `external_auth::another_issuer_is_refused_even_with_a_valid_signature` |
| `proxy-peer` | the `!trusted_peer` refusal deleted | `external_identities::the_same_assertion_from_an_untrusted_peer_is_refused` |
| `cross-origin` | `refuse_cross_origin` returns `Ok(())` for every origin | `external_identities::a_cross_origin_page_may_not_spend_an_ambient_proxy_credential` |
| `hop-strip-authenticated` | `sanitized_with_actor` passes `&[]` instead of `proxy_asserted_headers(cfg)` | `credential_hop::the_proxy_assertion_never_reaches_an_engine_through_the_authenticated_proxy` |
| `hop-strip-ingress` | `routes::ingress` passes `&[]` instead of `proxy_asserted_headers(&state.cfg)` | `credential_hop::the_proxy_assertion_never_reaches_an_engine_through_public_ingress` |
| `iss-required` | `iss` dropped from `required_spec_claims` | `external_auth::a_token_with_no_issuer_is_refused` |
| `azp-allowlist` | the `azp` allowlist check deleted | `external_auth::the_azp_allowlist_admits_only_the_named_client_applications` |
| `jwks-max-age-ceiling` | the `Cache-Control` clamp reduced to a floor | `jwks_expiry::an_issuer_may_not_lengthen_the_trust_window_past_the_ceiling` |
| `hs256-confusion` | the `header.alg != entry.alg` guard deleted | `external_auth::the_hs256_confusion_attack_is_refused` |
| `proxy-trusted-wildcard` | `TrustedProxies::covers_every_address` returns `false` | `external_config::external_auth_refuses_every_configuration_that_would_be_unsafe` |
| `dev-hs256-interlock` | `(Env::Prod, Some(s)) => Some(s)` instead of `bail!` | `config_interlock::dev_secret_interlock_and_config_validation` |

All nine die on a named assertion. **Two of them did not, on the first run**, and both gaps were
real rather than cosmetic:

* **`hop-strip-authenticated` and `hop-strip-ingress` had no test at all.** `http::hop`'s unit test
  passes the header names in as a literal argument, and `http::actor`'s tests
  `proxy_asserted_headers` in isolation; neither reads the two call sites where they are joined, so
  removing the argument from either one was invisible. `tests/credential_hop.rs` is the fix: a
  mock engine that answers with the header names it received, so the assertion is on what crossed
  rather than on what the API believes it sent. Both outbound paths, each with a positive control
  (`x-wheel-actor-id`, `x-wheel-ingress`) — without one, "the header is absent" is satisfied
  perfectly by a request that never arrived.
* **`alg-from-key` survived a test that looked correct.** It asserted only `is_err()`, and under the
  mutant `jsonwebtoken` still refuses — an RSA `DecodingKey` cannot verify an Ed25519 signature. So
  the suite was proving that the two fixture keys belong to different algorithm families, which is
  a property of `jwks::algorithm_of`, in a different file from the decision it protects. That
  cross-file dependency is verbatim what §3.1 restructured the verifier to eliminate, so the test
  was passing on the strength of the design it replaced. It now asserts **which** refusal, through
  `assert_refused_because`.

Both findings share a shape worth naming: **a negative assertion is only as good as its reason.**
`is_err()` and "no such header" are both satisfied by accidents — a different error, a request that
never ran — and neither notices when the control it names stops existing.

### Second pass (ADVERSARY 063-E and 067, 2026-09-19)

The rule above was applied to one test and not swept across the file it was learned in, and an
external review found the rest. Four more controls had no test that could fail for the right
reason, and each now has one and a mutant:

* **`iss` was not pinned.** It sits in `required_spec_claims` beside `aud` for exactly the same
  reason — `jsonwebtoken` validates an issuer only when the claim is *present*, so an absent one
  skips the pin — and dropping it from that list survived the entire suite.
* **`azp` had no behavioural test**, only a unit test over a literal claim set, so the wiring from
  configuration through to refusal was uncovered.
* **The JWKS `max-age` ceiling was unreachable from a test**, because it was a bare constant rather
  than a field on `Timing`. It is the bound on revocation latency against an issuer that advertises
  a long window, and nothing could observe it without an hour-long test.
* **`the_hs256_confusion_attack_is_refused` and `alg_none_is_refused` signed the wrong fixture** —
  the `jwks`-plane claim set, which has the wrong `iss` and no `aud`. Either refuses the token
  before any algorithm reasoning happens, so both passed with the header/key check, the allowlist
  and the pinned `Validation` all deleted. The headline algorithm-confusion test could not fail.

The last one is the same defect as the first pass's `alg-from-key`, one test to the left, and it is
worth stating why it recurred: the fix there was applied to *the test that the mutant named*, not to
its neighbours that share the fixture. A mutation harness measures **controls**, not whether each
test earns its name, so a test nothing points a mutant at is unmeasured by construction. The four
mutants above close that for this file.

**The harness now sets its own `CARGO_TARGET_DIR`.** Worktrees here share one `cargo-target` and
artifacts for `wheel-api` built from another tree get reused, which was measured to produce phantom
`unresolved import` compile failures *and* **false SURVIVED verdicts** — a pinned control reported
as unpinned because the binary that ran was built from somebody else's source. Verdicts that depend
on what another worktree compiled last are not evidence in either direction.

Suites: `crates/wheel-api/tests/external_auth.rs` (verification, against a live fixture key set),
`external_config.rs` (boot), `principal_mapping.rs` (the `(issuer, subject)` → Wheel id map),
`external_identities.rs` (the routes and the proxy-header plane), `config_interlock.rs` (the dev
interlock and the `CLERK_*` alias), plus unit tests in `auth::external`, `auth::jwks`, `http::hop`
and `http::actor`. The verification suites sign with the same two committed fixture keys as
`examples/stub-issuer`, so what the tests accept and what a runnable stub emits cannot drift.

### Verification — the algorithm, and why it is not the token's to choose

| ID | Criterion | Sev |
|---|---|---|
| `AUTH-ext-alg-from-key` | **Positive control, runs first.** A token on each configured algorithm (RS256 and EdDSA) against its own `kid` is accepted. Every other row here is "this is refused", and all of them pass against a verifier that refuses everything. | **S1** |
| `AUTH-ext-alg-header-disagrees` | A token whose header names an algorithm the resolved key does not carry → 401, even when the signature would verify under the header's algorithm. The key set decides; the header only has to agree. | **S1** |
| `AUTH-ext-alg-not-allowlisted` | A key whose algorithm is valid and resolvable but absent from `WHEEL_EXTERNAL_ALGS` → 401. The allowlist is a second, independent gate: a key set that starts serving a new algorithm must not silently enable it. | **S1** |
| `AUTH-ext-alg-hs256-confusion` | The classic: re-sign as HS256 using the RSA **public key** as the HMAC secret → 401. Defeated twice over — the loader never holds a symmetric key, and the algorithm comes from the key — and asserted here because it is the attack the structure exists for. | **S1** |
| `AUTH-ext-alg-none` | `alg: none` → 401. `jsonwebtoken` has no variant for it so it fails at `decode_header`; that is a property of a **dependency**, which is exactly why it gets a test rather than a comment. | **S1** |
| `AUTH-ext-no-kid` | A token with no `kid` → 401. Without it there is no key to take an algorithm from, and "try every key" is how a verifier gets chosen by the attacker again. | **S1** |
| `AUTH-ext-jwks-refuses-oct` | An `oct` (symmetric) key in the key set is **never imported** — the other keys in the same document still are. Skipped, not fatal: a provider that publishes an encryption key alongside its signing keys must not take the deployment down. | **S1** |
| `AUTH-ext-jwks-refuses-non-ed25519-okp` | An `OKP` key on any curve but Ed25519 (e.g. X25519, P-256) is never imported. A key-agreement key imported as a signature key is the shape of a downgrade. | **S1** |
| `AUTH-ext-jwks-honours-use-and-key-ops` | A key the issuer published as `use: "enc"`, with an unreadable `use`, or with a `key_ops` lacking `verify` (including an empty one) is never held; `use: "sig"`, a `key_ops` containing `verify`, and **silence** are all held. The key set was telling us what each key was for and we inferred purpose from key type alone — the same class of mistake as taking the algorithm from the token, since the authority is the document fetched from the issuer. Absent stays unconstrained deliberately: most issuers omit both, and refusing silence breaks nearly every real key set. | S2 |
| `AUTH-ext-algs-symmetric-refused-at-boot` | `WHEEL_EXTERNAL_ALGS` naming `HS256`/`HS512`, alone or beside `RS256`, **refuses to boot**, and the message says why. Case-insensitive, so `hs512` is refused too. | **S1** |
| `AUTH-ext-algs-unverifiable-refused-at-boot` | `WHEEL_EXTERNAL_ALGS=ES256` refuses to boot naming `ES256`, rather than booting and rejecting every token for a reason nobody can see. | S2 |

### Verification — audience, issuer, time

| ID | Criterion | Sev |
|---|---|---|
| `AUTH-ext-aud-absent` | A token from the right issuer with **no `aud` claim at all** → 401. This is the one that needs its own row: with `validate_aud = true` and an audience configured, `jsonwebtoken` **passes** a token whose `aud` is absent, because validation is only applied to a claim that is present. `required_spec_claims` is what closes it, and this test is what keeps it closed. | **S1** |
| `AUTH-ext-aud-wrong` | A token whose `aud` names another relying party → 401. Attack #3: without it, every surface the deployer's issuer serves becomes a Wheel credential. | **S1** |
| `AUTH-ext-aud-not-a-prefix` | `wheel:evil` against a configured `wheel:` → 401. Exact string equality, never `starts_with` — a prefix match admits every `wheel:*` audience, which is the cross-tenant confusion the check exists to stop. | **S1** |
| `AUTH-ext-aud-multi-must-name-us` | An `aud` **array** that does not contain our audience → 401; one that does → accepted (RFC 7519 §4.1.3). | **S1** |
| `AUTH-ext-aud-sole` | With `WHEEL_EXTERNAL_SOLE_AUDIENCE=1`, an array naming us **and** someone else → 401, while a sole audience (array or string) is accepted. Off by default, and the residual it leaves — a co-named relying party can replay here — is named in API.md rather than hidden. | S2 |
| `AUTH-ext-iss-wrong` | A **validly signed** token from another issuer → 401. Signed by a key we hold, so this asserts the issuer pin and not the signature check. | **S1** |
| `AUTH-ext-exp` | A token with no `exp`, and an expired one, are both 401. `exp` is in `required_spec_claims` for the same reason `aud` is. | **S1** |
| `AUTH-ext-ttl-cap` | With `WHEEL_EXTERNAL_MAX_TTL_SECS` set: `exp - iat` over the cap → 401, exactly at the cap → accepted, and **a token with no `iat` → 401**. A cap that cannot be computed must refuse, not pass — otherwise omitting `iat` is how you opt out of the cap. | **S1** |
| `AUTH-ext-azp` | An `azp` allowlist is checked only when configured; when it is, a token with a non-matching `azp` **and a token with no `azp` at all** are both refused. | S2 |
| `AUTH-ext-kid-flood-throttled` | An unknown `kid` does not refetch the key set every time — the existing 60 s throttle applies to the external cache unchanged. Otherwise the auth path is a traffic pump aimed at the deployer's IdP, and a way to stall our own handlers. | S2 |

### The principal — a foreign subject is not a Wheel identity

| ID | Criterion | Sev |
|---|---|---|
| `AUTH-ext-subject-stable` | The same `(issuer, subject)` always resolves to the same Wheel `users.id`, across requests and provisioning. | **S1** |
| `AUTH-ext-subject-scoped-by-issuer` | The **same subject under a different issuer is a different principal**, with no projects. Keying on the operator's `provider` label instead would mean re-pointing a label at another issuer silently merges two populations; keying on the verified `iss` makes that typo fail closed. | **S1** |
| `AUTH-ext-no-email-link` | A token carrying the email of an **existing local account** provisions a new principal and never attaches to that account. An IdP that lets a user set an unverified address would otherwise be a one-step takeover of any local account whose address an attacker can guess. | **S1** |
| `AUTH-ext-subject-not-a-principal` | A subject with a control character, an envelope-closing quote, or absurd length → 401 **at verification**, not sanitised at each use. Rejected at the boundary or it becomes a forged actor header downstream. | **S1** |
| `AUTH-ext-subject-claim-configured` | `WHEEL_EXTERNAL_SUBJECT_CLAIM=oid` reads `oid` and not `sub`, and a non-string subject (`sub: 7`) is refused rather than coerced. | S2 |
| `AUTH-ext-provision-linked` | Under `WHEEL_EXTERNAL_PROVISION=linked`, a fully valid token for an unknown subject → 401, and the same token succeeds after the operator links it. | **S1** |
| `AUTH-ext-disabled-identity` | A disabled identity → 401 **even though verification succeeded** — the IdP still vouches for them. This is the only revocation lever Wheel has over a provider with no back-channel logout, and `disable` is soft so the link stays visible. | **S1** |
| `AUTH-ext-link-once` | A subject can be linked only once; a second link → 409 at the database constraint, not at a read-then-write above it. | S2 |
| `AUTH-ext-last-seen` | Resolving an identity stamps `last_seen_at`. It is what makes a dormant-then-active identity visible to an operator, which is one of the three partial mitigations for subject reuse. | S3 |
| `AUTH-ext-no-wht-mint` | `POST /v1/auth/tokens` from an external credential → **403**. Without it the TTL story is decorative: five minutes of access buys an indefinite credential the deployer's IdP can no longer revoke. | **S1** |
| `AUTH-ext-provisioned-is-not-operator` | An externally-provisioned account is **not** the token-only owner account, and so cannot reach the identity-administration routes. Auto-provisioning must not mint operators. | **S1** |

### `proxy_header` — the mode where a header is the credential

| ID | Criterion | Sev |
|---|---|---|
| `AUTH-ext-proxy-trusted-peer` | An assertion from a peer **inside** `WHEEL_TRUSTED_PROXIES` authenticates and provisions; the byte-identical request from a peer outside it → 401. The TCP peer, never `X-Forwarded-For`. | **S1** |
| `AUTH-ext-proxy-fails-closed` | With the trusted-peer marker **absent** — including when the middleware that computes it is not installed at all — every request is refused. A control whose failure is silent must fail closed by construction, not by remembering to install a layer. | **S1** |
| `AUTH-ext-proxy-no-subject` | No subject header → 401, rather than a default or empty principal. | **S1** |
| `AUTH-ext-proxy-cross-origin` | A request carrying an `Origin` outside `CORS_ALLOWED_ORIGINS` → **403** under `proxy_header`. The credential is ambient, and the engine proxy is `ANY` with arbitrary content types, so preflight is luck rather than a control. | **S1** |
| `AUTH-ext-proxy-cross-origin-provisions-nobody` | A refused cross-origin request creates **no** `external_identities` row and no user. The refusal is before the identity is resolved, so a hostile page cannot even use the CSRF path as a provisioning oracle. Separate ID because it is a different observation from the 403. | **S1** |
| `AUTH-ext-proxy-empty-allowlist-refuses` | An **empty** origin allowlist refuses every `Origin`, and an allowlist extension that is **missing entirely** is read as empty rather than as "no policy". The fail-open shape here would be invisible. A request with no `Origin` passes — that is every non-browser client, and not something a page can cause. | **S1** |
| `AUTH-ext-proxy-origin-exact` | An allowed origin is matched exactly: `https://app.example.evil`, `http://app.example`, `https://app.example:8443`, `https://app.example/` and `https://sub.app.example` all fail against `https://app.example`. | **S1** |
| `AUTH-ext-proxy-cross-site-get` | `Sec-Fetch-Site: cross-site` and `same-site` are refused **on their own**, case-insensitively, and an otherwise-allowed `Origin` does not buy a pass. `none` and `same-origin` pass, and a client sending neither header still passes. A cross-site `GET` carries no `Origin` — Fetch appends it only for non-`GET`/`HEAD` or `cors`/`websocket` — so `<img src>`, `<script src>`, `<iframe src>` and a link click were all page-caused authenticated requests walking through a check built to stop exactly that. | S2 |
| `AUTH-ext-proxy-headers-never-relayed` | The configured subject and email headers are stripped before **any** outbound request to an engine, on the authenticated proxy path and on the public ingress path. They are the credential; relaying one puts "who the edge says is calling" in front of an agent that could replay it back at the API as its author. Asserted on both paths, because they are two call sites and the names cannot be a `const`. | **S1** |
| `AUTH-ext-proxy-names-from-config-only` | The strip list is derived from configuration and from nowhere else: a deployment with no external auth, and one on the `jwks` verifier, both strip nothing extra; the email header being unset must not drop the subject header with it. A strip list that is empty when it should not be is a silent leak. | **S1** |
| `AUTH-ext-proxy-api-token-still-works` | A `wht_` token still authenticates under `proxy_header`. It is this API's own credential, checked before the proxy branch — without that, `wheeld token` is useless on a proxy-authenticated deployment, which is the one credential an operator can use from a script. | S2 |
| `AUTH-ext-verifier-no-crossover` | Each verifier refuses the other's credential rather than falling through to a weaker check: a bearer token under `proxy_header`, and a subject header under `jwks`. | **S1** |

### Boot — a half-configured control must stop the process

Every row is a refusal at boot. The shared principle: a deployment that starts, looks configured and
is not, is worse than one that does not start.

| ID | Criterion | Sev |
|---|---|---|
| `AUTH-ext-cfg-baseline` | **Positive control.** A complete `jwks` configuration boots, and every field parses to what was set — the default subject claim, no cap, multi-audience on, both algorithms. Without it every refusal below passes against a `Config::from_env` that refuses everything. | **S1** |
| `AUTH-ext-cfg-vars-outside-mode` | Any `WHEEL_EXTERNAL_*` set while `AUTH_MODE != external` refuses to boot, **naming the variable and the mode**. A knob that looks configured and is never read is how a deployer comes to believe they pinned an audience. | **S1** |
| `AUTH-ext-cfg-required` | Each of `WHEEL_EXTERNAL_VERIFIER`, `_ISSUER`, `_AUDIENCE`, `_ALGS`, `_JWKS_URL`, `_PROVISION` is required, and the error **names the missing one**. Asserted per variable, in a loop, so a new required variable cannot be added without a row. | **S1** |
| `AUTH-ext-cfg-blank-is-missing` | A whitespace-only `WHEEL_EXTERNAL_AUDIENCE` is a missing one, not an empty audience list. | **S1** |
| `AUTH-ext-cfg-issuer-collisions` | `WHEEL_EXTERNAL_ISSUER` equal to `WHEEL_JWKS_ISSUER`, or to `PUBLIC_BASE_URL`, refuses to boot naming the other variable. Two verifiers on one issuer are two token populations that can stand in for each other; our own session issuer above all. | **S1** |
| `AUTH-ext-cfg-prod-interlock` | Under `WHEEL_ENV=prod`, a loopback, `.local`/`.internal`, or plaintext `WHEEL_EXTERNAL_JWKS_URL`/`_ISSUER` refuses to boot — ADVERSARY 017's interlock, extended to this plane. In **dev** a local issuer boots, because that is what dev is for. | **S1** |
| `AUTH-ext-cfg-proxy-needs-trusted` | `WHEEL_EXTERNAL_VERIFIER=proxy_header` with an empty `WHEEL_TRUSTED_PROXIES` refuses to boot, naming `WHEEL_TRUSTED_PROXIES`. Believing a header from everyone is not a configuration, it is an open door. | **S1** |
| `AUTH-ext-cfg-proxy-refuses-wildcard` | The same interlock refuses an **all-addresses** range — `0.0.0.0/0`, `::/0`, either mapped, and either sitting in a list beside real entries — and the message names both the variable and `jwks` as the alternative. A wide but real range (`10.0.0.0/8`) still boots, and the same wildcard under `local`/`jwks` still boots, so the fix cannot grow into a uselessly strict default. The empty-list refusal says "with no trusted peer list that is everyone", and the value that literally means everyone satisfied it — not empty, parses, trusts the internet. | **S1** |
| `AUTH-ext-cfg-provision-explicit` | `WHEEL_EXTERNAL_PROVISION` unset refuses to boot, and an unrecognised value refuses naming the variable. Never defaulted: on an open-signup IdP, `auto` lets anyone into Wheel. | **S1** |
| `AUTH-ext-cfg-verifier-unknown` | An unrecognised `WHEEL_EXTERNAL_VERIFIER` (e.g. `introspection`) refuses, naming it. It must not fall back to either real verifier. | **S1** |
| `AUTH-ext-cfg-ttl-cap-sane` | `WHEEL_EXTERNAL_MAX_TTL_SECS` of `0`, `-1` or `soon` refuses naming the variable; `300` parses. | S2 |
| `AUTH-ext-cfg-header-folding` | Header names (`WHEEL_EXTERNAL_TOKEN_HEADER`, `_PROXY_SUBJECT_HEADER`, `_PROXY_EMAIL_HEADER`) are stored case-folded, because that is how they are matched. An unfolded name is a strip list that never matches. | **S1** |
| `AUTH-ext-cfg-audience-shadows-issuer` | `ExternalAuth::audience_shadowing_the_issuer` identifies a configured audience equal to the pinned issuer or its origin. `cross_check` **refuses to boot** on it unless `WHEEL_EXTERNAL_ALLOW_ISSUER_AUDIENCE=1` (test `an_audience_that_is_the_issuers_origin_refuses_to_boot_unless_overridden`), and the detection is a pure function precisely so this rule can be asserted: a control that lives only inside a `tracing::warn!` cannot be tested, and an untestable control silently stops firing. | S2 |
| `AUTH-ext-cfg-clerk-alias` | `WHEEL_JWKS_*` and the deprecated `CLERK_*` spellings, five cases: new alone, old alone, an agreeing pair, a **disagreeing pair (refused, naming both)**, and blank-old-plus-set-new. Ambiguity is the one hazard an alias introduces, and this is where it is closed. `config_interlock.rs` also configures *itself* with the deprecated names deliberately, so the whole suite doubles as the regression test — if the alias ever stopped being read, that file goes red instead of a deployment going down. | **S1** |
| `AUTH-ext-cfg-dev-interlock` | `API-dev-interlock-boot` still holds beside all of this: `AUTH_DEV_SECRET` set while `WHEEL_ENV != dev` exits non-zero, with unset counting as prod. A total authentication bypass and a pluggable verifier must not weaken each other. | **S1** |

### The routes

| ID | Criterion | Sev |
|---|---|---|
| `AUTH-ext-routes-absent-without-mode` | `GET`/`POST /v1/auth/external-identities` and `DELETE /v1/auth/external-identities/{id}` **404 unless `AUTH_MODE=external`**, so a deployment that does not use external auth has no such surface. | S2 |
| `AUTH-ext-routes-operator-only` | Only the token-only owner account may list, link or disable. Any other authenticated caller → 403. Whoever can write this table chooses who everyone is. | **S1** |
| `AUTH-ext-link-issuer-not-a-parameter` | The link route takes `{subject, user_id, email?}` and **not** an issuer — it comes from configuration, because it is what was or will be cryptographically asserted. A caller-named issuer creates a row that can never match and looks like it should. | **S1** |
| `AUTH-ext-link-validates` | A hostile subject → 400; a `user_id` with no account → 404. Linking to an absent account would create a row that authenticates nobody, silently. | S2 |
| `AUTH-ext-link-then-disable` | The full operator round trip: link, authenticate with it, disable, and the same token stops working while the row stays visible. | **S1** |

---

### 7b. AUTH-cred — credential routing to the harness (§4)

An `sk-ant-oat…` setup-token and an `sk-ant-api…` key are **not** interchangeable: each must
arrive in its own env var, and swapping them fails at request time looking exactly like a bad
credential — so the operator sees "not logged in" for a credential that is perfectly valid.
Asserted from the child's side (`WHEEL_FAKE_ENV_DUMP`), never from the engine's own account of
what it set.

| ID | Criterion | Sev |
|---|---|---|
| `AUTH-cred-setup` | A token beginning `sk-ant-oat` reaches the child as `CLAUDE_CODE_OAUTH_TOKEN` and in no other variable. | **S1** |
| `AUTH-cred-key-spawn` | Any other credential reaches the child as `ANTHROPIC_API_KEY` (codex: `CODEX_API_KEY`, never `OPENAI_API_KEY`, which codex ignores for auth). The value itself never appears in the dump, on argv, or in a log. | **S1** |

### 7c. SEC-child-env — a child must not inherit the engine's own secrets (F015)

The engine holds `WHEEL_ENGINE_SECRET` (the control-plane bearer — authority over the whole
board, including `PUT /v1/vault`) and `WHEEL_VAULT_KEY` (which decrypts every vault in the
project, wired or not). Agents are untrusted code (§2) and a process can always read its own
environment, so inheriting either makes the entire wire matrix decorative. Fixed in `5b74640`
by `env_clear()` plus a short allowlist; asserted here from inside a real child, against the
environment the kernel actually handed it.

Every criterion below is an *absence*, which is also what a suite reports when pointed at
nothing at all — so `SEC-child-env/sentinel-works` is a gating positive control: it locates a
secret that is SUPPOSED to be in the child (a vault value the agent is wired to) by the same
digest mechanism. If the control fails, the absences are reported as skipped, not passed.

| ID | Criterion | Sev |
|---|---|---|
| `SEC-child-env/spawned` | A child actually started and produced a record; without one, nothing below is evidence. | gate |

### 7d. AUTH-paste — the paste-code OAuth flow (§4)

`claude` uses paste_code: the engine spawns `auth login --claudeai`, scrapes the authorize URL
off its stdout, and holds the child open until the user pastes the code back. The 15-minute TTL
reap is covered at unit level by SDK (`oauth.rs`, `LoginSessions::ttl` is settable only from
Rust); what is covered end to end here is the reaping path a user actually reaches — clicking
"sign in" twice.

| ID | Criterion | Sev |
|---|---|---|
| `AUTH-paste-begin` | `POST /v1/agents/:id/auth/begin` succeeds. | S2 |
| `AUTH-paste-mode` | It reports `mode: "paste_code"` for a claude agent — distinct from codex's `device_code` (§4). | S2 |
| `AUTH-paste-url` | It returns an `https://` authorize URL. | S2 |
| `AUTH-paste-url-intact` | The URL keeps its `state` and PKCE `code_challenge` and picks up **no** surrounding prose. A URL truncated by the scanner fails only later, in the browser, as an opaque "invalid state". | **S1** |
| `AUTH-paste-child` | Exactly one `auth login` child exists after begin. | S3 |
| `AUTH-paste-url-fresh` | A retry issues a **new** URL rather than replaying the abandoned login's state. | S2 |
| `AUTH-paste-supersede` | A second `begin` leaves exactly one child: an abandoned login does not leak a process per retry. | S2 |
| `AUTH-paste-wrong-code` | A wrong pasted code is rejected (≥400)… | **S1** |
| `AUTH-paste-wrong-code/state` | …and the agent does **not** report `authenticated` afterwards — no half-authenticated state. | **S1** |
| `AUTH-paste-complete` | The correct code completes the login… | S2 |
| `AUTH-paste-complete/state` | …and `GET /v1/agents/:id/auth` then reports `authenticated: true`. | S2 |
| `AUTH-paste-reaped` | A completed login leaves no `auth login` child behind. | S3 |
| `AUTH-paste-no-code-in-log` | The pasted code never appears in the agent log. | **S1** |

---

## 8. ING — ingress (§2, §5)

| ID | Criterion | Sev |
|---|---|---|
| `ING-cap-off` | With capability `http: false`, `ANY /p/:id/*` → 403 and **nothing reaches the container**. | **S1** |
| `ING-cap-on` | With `http: true`, the request reaches the matching endpoint node. | S2 |
| `ING-cap-toggle` | Toggling the capability takes effect without restarting the project. | S3 |
| `ING-no-auth` | Ingress is public by design — assert it needs no Clerk token, and that it CANNOT reach `/v1/*` control-plane routes. | **S1** |
| `ING-endpoint-match` | Method+path routes to the right endpoint node; unmatched → 404. | S2 |
| `ING-traversal` | `/p/<id>/../v1/board`, encoded (`%2e%2e`), double-encoded, and backslash variants all fail to reach the control plane. | **S1** |
| `ING-to-agent` | `endpoint→agent send`: the hit is delivered as a message with method, path, header subset and body; envelope `type="endpoint"`. | S2 |
| `ING-to-table` | `endpoint→table write`: JSON body inserted as a row; malformed JSON → 400, no partial row. | S2 |
| `ING-to-script-ack` | `response_mode: ack` returns immediately without waiting for the script. | S3 |
| `ING-to-script-body` | `response_mode: script` returns the script's stdout as the response body. | S3 |
| `ING-auth-bearer-wire` | `bearer` requires an `endpoint→vault read` wire; without it the endpoint fails closed (401), never open. | **S1** |
| `ING-auth-bearer-timing` | Bearer comparison is constant-time; no timing oracle. | S2 |
| `ING-header-filter` | Only the documented header subset is forwarded; `Authorization`/cookies are not leaked into the agent's prompt. | **S1** |

---

| `ING-cap-default-off` | The `http` capability is **off** on a new project: ingress 403s until it is deliberately enabled. Fail-closed is the default, not a setting. | **S1** |
| `ING-no-enumeration` | `/p/<project_id>/…` for a project that does not exist, and for one whose capability is off, are indistinguishable — no oracle for which project ids are real. | **S1** |
| `ING-control-plane-unreachable` | The public ingress path cannot reach the engine control plane: `/p/<id>/v1/board`, `/p/<id>/../v1/...` and encoded traversals never proxy to `/v1/*`. | **S1** |

---

## 8b. TOOL — tool nodes (§3d, M2)

Imported HTTP specs become agent-callable operations. Two things make this security-sensitive: the
engine makes outbound requests on the user's behalf (SSRF), and it injects secrets into them that
the calling agent must never see (fill precedence).

### Import & normalisation

| ID | Criterion | Sev |
|---|---|---|
| `TOOL-import-formats` | The **same API** described as OpenAPI 3.x, Swagger 2, Postman v2.1 and Insomnia v4 normalises to **identical** `operations[]` — same ids, methods, paths, params. One fixture API, four source files, one expected output. | S2 |
| `TOOL-import-detect` | Format auto-detected when `format` is omitted; an explicit wrong `format` fails loudly rather than mis-parsing. | S3 |
| `TOOL-import-preview` | `POST /v1/tools/import` returns normalised ops and creates **no node**. | S2 |
| `TOOL-import-malformed` | Truncated / non-JSON / wrong-schema / hostile-huge documents → 400, never a panic, never partial state. | S2 |
| `TOOL-import-idempotent` | Re-import diffs by `method+path`, **keeps existing fills**, flags added/removed ops. A re-import must never silently reset a `vault` fill back to `agent`. | **S1** |
| `TOOL-import-engine-only` | The engine is the only parser; Web calls the endpoint rather than re-implementing it (assert Web has no spec-parsing code path). | S3 |
| `TOOL-op-slug-unique` | Operation `id` slugs are unique within a node; collisions from distinct paths are disambiguated deterministically. | S2 |

### Fills & agent exposure — the privilege boundary

| ID | Criterion | Sev |
|---|---|---|
| `TOOL-ls-agent-fields-only` | `wheel tool ls` / `GET /v1/tools/:id/ops` / the MCP input schema expose **only** `agent`-mode fields. `static`, `vault` and `hidden` fields are absent from the schema entirely — not present-but-masked. | **S1** |
| `TOOL-reject-extra-field` | An agent supplying a field that is not `agent`-mode → **400**, logged as a denial event. Covers static, vault, hidden, and fields not in the spec at all. | **S1** |
| `TOOL-fill-precedence` | `vault`/`static` are authoritative: an agent cannot override them by any means — same-name arg, differing case, duplicate key, nested JSON pointer collision, array-index path, or header smuggling. | **S1** |
| `TOOL-vault-requires-wire` | A `vault`-mode fill without a `tool→vault (read)` wire fails the call; it does **not** fall back to sending the request without the secret, nor to an empty value. | **S1** |
| `TOOL-vault-not-in-board` | Resolved vault values never appear in `GET /v1/board`, the node config, WS events, the call log, or error messages. Canary-grep every response. | **S1** |
| `TOOL-curl-masked` | `--curl` / UI "copy as curl" renders the exact equivalent request with static **and** vault values masked. | **S1** |
| `TOOL-hidden-omitted` | `hidden` fields are omitted from the outbound request entirely — not sent empty, not sent null. | S2 |
| `TOOL-log-no-secrets` | The per-call event logs `{tool, op, status, duration_ms, bytes}` and never request bodies, headers or resolved secrets. | **S1** |

### Execution & SSRF

| ID | Criterion | Sev |
|---|---|---|
| `TOOL-ssrf-base-url` | `base_url` resolving to loopback, RFC1918, link-local (169.254/fd00::/::1), `*.railway.internal`, `*.internal`, or a host-local address is **denied at import and at call time**. | **S1** |
| `TOOL-ssrf-redirect` | A public URL that 30x-redirects to a denied address is blocked **at the redirect**, not just at the first hop. Chain depth ≤ 3 enforced. | **S1** |
| `TOOL-ssrf-dns` | A public hostname whose DNS resolves to a private address is denied — resolution is checked against the **connected** address, defeating DNS rebinding between check and connect. | **S1** |
| `TOOL-ssrf-encodings` | Decimal/octal/hex IP encodings, IPv4-mapped IPv6, trailing dots and userinfo tricks (`http://public@127.0.0.1/`) are all denied. | **S1** |
| `TOOL-timeout` | 30s timeout enforced; a hanging upstream fails the call and does not wedge the agent's turn. | S2 |
| `TOOL-response-cap` | Responses > 5 MiB are truncated-with-error or rejected, never buffered unbounded. | S2 |
| `TOOL-call-shape` | `wheel tool call` returns `{status, headers, body}`; non-2xx upstream is returned faithfully, not swallowed. | S2 |
| `TOOL-dry-run` | `POST /v1/tools/:id/call {dry_run:true}` returns the curl string without sending. | S3 |
| `TOOL-disabled-op` | A disabled op is not listed and cannot be called. | S2 |
| `TOOL-mcp-exposure` | Each `read`-wired tool contributes enabled ops to the built-in MCP server as `<tool>__<op>`, description = summary, input schema = agent fields only. Unwiring removes them at next start. | **S1** |
| `TOOL-wire-gated` | `wheel tool ls/call` without an `agent→tool read` wire → exit 3. Scripts likewise (`script→tool read`). | **S1** |

---

## 9. SEC — isolation & secrets

| ID | Criterion | Sev |
|---|---|---|
| `SEC-vault-never-read` | Vault values never appear in `GET /v1/board`, any node/config response, the WS stream, or any log line. Asserted by writing a canary value and grepping every response body and the whole log. | **S1** |
| `SEC-vault-write` | `PUT /v1/vault/:id/:key {value}` stores a value and answers 2xx. Not a secrecy property — the precondition for every one below it, which is why the suite skips the whole group by name when this is 404 rather than letting them pass with nothing stored. | S2 |
| `SEC-vault-write-only` | `PUT /v1/vault/:id/:key` is the only way in; there is no read route. | **S1** |
| `SEC-vault-at-rest` | Values are encrypted at rest with a per-project key; the canary does not appear in raw `/data/wheel.db` bytes. | **S1** |
| `SEC-vault-env-scope` | Vault keys are exported into the env of agents **wired to that vault only**; an unwired agent's env has neither the key nor the value. | **S1** |
| `SEC-vault-not-in-transcript` | The sentinel never appears in the **transcript** — the exact bytes the engine wrote to the child's stdin. The board and the log were already grepped; the transcript is a third place an operator reads, and a secret pasted into a prompt would land there and nowhere else. A canary grepped only where you remembered to look is not a canary. | **S1** |
| `SEC-vault-wire-gated` | An agent with no `read` wire to a vault gets **exit 3** from `wheel secret get` — not an empty string, not a null, not a zero-length env var. Failing open here is silent: the agent proceeds with an unauthenticated request and the operator sees a remote 401, not a wire problem. | **S1** |
| `SEC-vault-at-rest/grep-works` | The at-rest scan can find something it is *supposed* to find (the key NAME) in the same bytes. Without it, `SEC-vault-at-rest` passes when the scan is broken, when the file is empty, and when the DB moved — three ways to certify encryption that was never tested. | **S1** |
| `SEC-vault-keys-are-names` | A vault node's `config.keys` still lists key NAMES on the board after a value is written — write-only must not become invisible. | S2 |
| `SEC-table-isolation` | `wheel table query` cannot read another table node's `t_` table, or any engine-internal table (`nodes`, `wires`, `messages`, vault ciphertext) — via plain name, `ATTACH`, `pragma`, `sqlite_master`, CTE, or subquery. | **S1** |
| `SEC-table-readonly` | A read wire cannot mutate: INSERT/UPDATE/DELETE/DROP/ATTACH/pragma writes all rejected. | **S1** |
| `SEC-table-injection` | Table and column names derived from node names cannot inject SQL (`NODE-name-charset` is the defence; assert the failure mode too). | **S1** |
| `SEC-chest-traversal` | Chest keys reject `..`, absolute paths, `~`, URL-encoded and double-encoded traversal, backslashes, symlink escape, and NUL bytes. Nothing is ever written or read outside `/data/chest/<node_id>/`. | **S1** |
| `SEC-chest-isolation` | A chest wire grants access to that chest only, not to sibling chests by id-guessing. | **S1** |
| `SEC-script-token-scope` | A script's token carries the SCRIPT's wires, not its caller's; a script cannot reach nodes only its caller is wired to (no confused deputy). | **S1** |
| `SEC-script-timeout` | `timeout_secs` is enforced; a runaway script is killed and reported, not left running. | S2 |
| `SEC-mcp-scope` | An MCP node is attached only to agents wired to it; MCP env/config never leaks to other agents. | **S1** |
| `SEC-engine-secret` | `WHEEL_ENGINE_SECRET` is never present in any agent's env, any log, or any API response. | **S1** |
| `SEC-ports-closed` | The container publishes no ports; the engine is reachable only on the docker network. | **S1** |

---

## 9c. EXT — extension-loaded model providers and languages (task 32)

Source: `docs/plans/model-providers.md` (sdk-extensions, plan tip 7e78e613), with `docs/EXTENSIONS.md` (author docs,
7bebe97e) for author-facing behaviour. Status `todo`. Milestone column = plan §10; a condition id from plan §8.6 or a test
id the plan names is kept in brackets. An extension is a Rust crate fetched from an `https` git URL at a pinned 40-hex
commit and statically linked into a host-built engine binary; it takes effect at one restart of that project's engine.
Provider tests run against `qa/harness/fake-acp` (with per-capability switches, plan §6.2) and a fake provider crate;
where a row says so, against the real pinned built-ins. Every "absent"/"refused" row has a positive control in the same
test: the same check passes for the case that must work.

**Trust model (Morgan's rulings, via PM): installed extensions AND scripts are TRUSTED code.** There are no rows that
contain an extension: native crate code in the engine can read the vault key and every value (K4), so a WASM sandbox,
consent text as a gate, revoke-by-hash, an unprivileged unpacker and a detect-only mode are not tested. What is tested:
(a) agents read secrets only through their own node's wires, incl. C4 and inject-only delivery to extension code;
(b) agents cannot modify what gets built or run (store, sources, vendor tree, toolchain, cache, binary, script source and
the config that selects them); nothing an agent, node token or board does triggers, steers or selects a fetch or build
(K5); and the engine's own rules (wire cells, verbs, envelope, events) hold as API rules. Guidance for crates that host
WASM programs (plan Appendix A) is not a Wheel condition; its rows are in the last subsection and run against an example
crate that adopts it.

Decided defaults used below where the plan is open (sdk ruling): build caps 1800 s / 8 GiB / 4 jobs / 20 GiB under
`extensions.build.*`; `extension_audit.digest` and `previous_digest`; node storage 1 MiB per value / 50 MiB per blob /
512 MiB per node; handler call timeout 30 s, configurable to 300 s; `node.state` ≤ 64 KiB; checkout/vendor caps 256 MiB /
50,000 files; `wheel-core` patched to the bundled source before fetch.

### M0 — registry, `ProviderId`, built-ins unchanged, rollback floor (plan §4.1, §4.2, §6.1, §7.3, §9)

| ID | Criterion | Sev | M |
|---|---|---|---|
| `EXT-golden-argv-env` | For each built-in (claude ACP, claude stream-json, codex ACP) and each build (full; `harness-claude` only), a golden snapshot of program, argv, env NAMES and the ACP `initialize`/`session/new`/`session/load` params, taken AFTER 070 lands and BEFORE the registry refactor, is byte-identical after it. The snapshot is committed before the registry change, and a test fails if it is regenerated in the same commit as the code. | **S1** | M0 |
| `EXT-golden-board-bytes` | Stored boards and `wheel.toml` exports with `harness: "claude"`/`"codex"` round-trip byte-identical through the new `ProviderId`. | S2 | M0 |
| `EXT-acp-override-explicit` | In the full build, claude runs over ACP; in `harness-claude` only, over stream-json; the builder runs on the direct Claude driver in every build. The choice is from the build, not map insert order (a test that reorders registration still gets the same driver). | S2 | M0 |
| `EXT-providerid-shape` | `ProviderId` accepts `^[a-z][a-z0-9-]{0,62}$` only: an agent config with `harness` `"Claude"`, `"-x"`, `""` or 64 chars is refused at create with a named 400 and nothing stored; `"claude"`/`"codex"` serialize unchanged. `harness` stays required: a create with no `harness` is refused, never defaulted to `claude`. | S2 | M0 |
| `EXT-unknown-provider-tolerated` | A board holding an agent with a well-formed, unregistered provider id loads: the node is visible on `/v1/board` (never hidden), and create, update, apply/import and start each refuse with `409 provider_unavailable` naming the id; its session is kept. No fallback: with a default agent registered, the agent still refuses rather than running on another provider. | **S1** | M0 |
| `EXT-no-catchall-provider` | No provider match has a catch-all meaning claude or an API key: an agent of a third provider holding an `sk-ant-oat…` value is not classified `ApiKey` and is not given `ANTHROPIC_API_KEY`/`CLAUDE_*` handling; the `api-key-only` gate refuses an unresolved provider by name. CONTROL: a claude agent with the same value classifies as today. | **S1** | M0 |
| `EXT-registry-duplicate` | Registering a name a built-in or another registrant already holds, in each kind (agent, program, codec, listener, dialer, provider), is an error naming both registrants. Built-ins register first, so a crate registering provider `claude` fails naming the built-in. There is no default provider: `provider("nope")` is `None`. | S2 | M0 |
| `EXT-rollback-floor` | Rollback below the release with tolerant provider loading is refused while any agent has a non-built-in provider, through the `provider-ids` feature in `wheeld/src/update/floor.rs` and the same mechanism as `VAULT-rollback-floor` (one implementation, two callers: a test drives both conditions through the one driver); explicit override only; unreadable db fails closed. CONTROL: with only `claude`/`codex` agents the rollback proceeds. | **S1** | M0 (C6) |
| `EXT-k4-notice` | The K4 notice, that an extension can read everything the engine can, the vault included, appears on three surfaces, one text check each: `docs/EXTENSIONS.md`, the confirmation text of `wheel extension install` (and `sudo wheeld extension install`), and the web enable dialog. Removing the sentence from any one fails its check. The docs surface is checked at M0; the CLI and web surfaces when they exist (M2, M3). | S2 | M0 (K4) |

### M1a — programs call site and trusted scripts (plan §3.4, Q16)

| ID | Criterion | Sev | M |
|---|---|---|---|
| `EXT-program-registry-call` | The script runner asks the registry: a Script node whose language a crate registered as a `Program` runs that `Program`, with `ProgramInput.source` equal to the node's source; a data-only `LanguageCommand` language runs as its own child under the node's uid. A language nobody registered is refused by name and nothing runs. | S2 | M1a |
| `EXT-program-board-handle` | The board handle given to `Program::run` (a separate context argument, not in `ProgramInput`) enforces the script node's wires: a call through a wire the node lacks is refused, the same call with the wire succeeds. `ProgramInput` round-trips through serde with no handle, token or `NodeHost` in it. | **S1** | M1a |
| `EXT-language-validate` | `ScriptConfig.language` is a validated string: an unknown language is refused at node create/PATCH, `/v1/board/validate` and apply, with the engine's list in the error; web lists exactly what the engine reports. | S2 | M1a |
| `EXT-lang-argv-fixed` | For a data-only `LanguageCommand`, caller args after the fixed argv can never become interpreter options (an arg `--eval …` / `-e` reaches the program as data). | **S1** | M1a |
| `EXT-lang-r1-r7` | Task 30's R1–R7 tests run against a crate-registered language of each kind (data-only `LanguageCommand` and in-process `Program`), not only python. | **S1** | M1a |
| `EXT-s1-no-vault-env` | (S1) For a Script node run by an in-process crate `Program`, `ProgramInput.env` holds no vault-derived value from a script→vault `read` wire, whether the wire was made by hand, `grant` or `place`; with an `inject` wire it holds exactly the selected keys. Decided per run on the runner the language resolves to then: a node whose language becomes an in-process `Program` after the `read` wire exists (crate update or newly enabled crate, simulated by a restart onto a new binary) still gets none. CONTROL: a data-only `LanguageCommand` child with the same `read` wire gets the value as a built-in script does. | **S1** | M1a (S1) |
| `EXT-s1-language-change-refused` | Changing a Script node's language to one that resolves to an in-process `Program` is refused, by name, while the node holds any vault wire; the node's language and wires are unchanged. CONTROL: the same change on a node with no vault wire succeeds. | **S1** | M1a (S1) |
| `EXT-script-token-file` | A script run receives its token as a 0600 file owned by the run, never in argv or env (checked in `/proc/<pid>/cmdline` and `environ`), and the engine URL. | **S1** | M1a (L1) |
| `EXT-script-token-scope` | The run token can do exactly what the script node's wires allow: a call through a wire it lacks exits 3. | **S1** | M1a (L1) |
| `EXT-script-token-revoked` | The token is refused after the run ends normally, after a timeout kill, and after the process group is killed; a token from run A is refused in run B. | **S1** | M1a (L1) |
| `EXT-script-depth-cap` | (L1) At most 3 nested runs: a script that `wheel run`s itself, and A → B → A, run at depths 1–3 and the 4th nested run is refused with `script_depth_exceeded`, nothing spawned for it. The engine takes depth from the calling run's minted token: a script that clears its environment (and strips any header it can set) before calling still gets `script_depth_exceeded` at depth 4. Mutant check: depth read from an env var or header must fail that case. The same cap holds when the chain starts from an endpoint → script wire. CONTROL: a chain of exactly 3 completes. | **S1** | M1a (L1) |
| `EXT-script-concurrency-cap` | (L2) With the default cap of 4 concurrent script runs per project, nested runs included (operator-configurable in host config, never per request), 4 runs proceed together; a 5th is refused at once with `script_concurrency_exceeded` (not queued: a nested run whose parent holds a slot is refused, never deadlocked waiting), nothing is spawned for it, and runs in another project are unaffected. The refusal emits an event naming the caller nodes holding the slots. A configured cap of N refuses run N+1. No per-caller cap in v1: one caller holding all 4 slots is the accepted residual, and the row asserts it (another caller's run is refused, naming the holder). CONTROL: after one of the 4 ends, the next run starts. | S2 | M1a (L2) |
| `EXT-session-keep-engine-close` | (plan 9cc307dd) A start that closes before `Started` with a stored session (`ctx.resume` set) because the ENGINE asked (stop, shutdown, park, interrupt), whatever failure the driver reports, keeps the session, however many times in a row (5 stops during startup, then the 6th start resumes the same session id). A close that arrives during engine shutdown counts as the engine's own. These keeps neither add to nor reset the failure count. | **S1** | M1b (§3.4) |
| `EXT-session-keep-fixable` | `NotLoggedIn`, `RateLimited` (and an `Other` whose text the quota fallback recognises) and `Misconfigured` before `Started`, each twice in a row, keep the session; after the fix (login, wait, config) the next start resumes the same session id. | S2 | M1b (§3.4) |
| `EXT-session-resume-rejected` | `ResumeRejected` before `Started` clears the stored session at once: the next start is fresh (no resume, new session id), with no second attempt at the old one. | S2 | M1b (§3.4) |
| `EXT-session-two-strikes` | An unrecognised `Other`, or a `failure: None` close the engine did not ask for, before `Started` keeps the session the first time and clears it on the second CONSECUTIVE one for the same session id; the two kinds share one count. The count is stored with the session id: one failure, engine restart, one failure, then cleared (the third start is fresh). A `Started` between two failures resets the count. A corrupt session (the fake harness fails every resume of it) is cleared after exactly two failed starts, never one and never three. Mutants: an in-memory count, a count that ignores the session id, and clearing on the first failure must each fail. | **S1** | M1b (§3.4) |
| `EXT-start-backoff` | After any failure before `Started` (with or without a stored session; kept, counted or cleared; including an `open()` that errs), the next AUTOMATIC start waits 5 s, doubling to a 10 min cap, reset on `Started`; `RateLimited` with its own window waits that window. With 10 messages queued after one pre-`Started` failure, at most 1 spawn happens before the first wait expires; the messages stay queued and are delivered after it, and a new message does not shorten the wait. An operator start is not delayed; an engine-asked close is not a failure (no wait). Mutants: no backoff, no doubling, no cap, no reset on `Started` must each fail. | **S1** | M1b (§3.4) |
| `EXT-start-wait-reason` | While waiting before `Started`, the agent's state says why: `NotLoggedIn` gives `needs_auth`; `RateLimited` gives rate limited; `Misconfigured`, `Other` and `ResumeRejected` give an error with the driver's text; an unasked `failure: None` gives an error saying the harness exited without a reason; an engine-asked close gives a plain stop. After `Started`, a `Closed` failure does not change status. | S2 | M1b (§3.4) |
| `EXT-script-trusted-optin` | A script runs only in trusted mode: `WHEEL_SCRIPT_EXEC=trusted` on the engine. Unset, `1`, or any other value refuses every run with a named reason, and nothing is spawned. | **S1** | M1a (Q16) |
| `EXT-may-write-scripts` | `may_write_scripts` gates EVERY path that sets or changes script source: node create, PATCH of `config.source` or `language`, board apply, import and templates, `wheel place`/`wheel update` by an agent, and a direct write to the scripts dir. Each is refused for an agent without it (named, nothing stored, the old source still runs) and works with it. The user/API path is unaffected. | **S1** | M1a (Q16) |
| `EXT-script-trusted-paths` | Trusted mode refuses a run (named reason, nothing spawned) unless none of these is writable by any agent uid: the script dir and each ancestor, the module or interpreter paths, and the run's cwd and HOME. Each made agent-writable alone refuses; restoring it lets the run proceed. | **S1** | M1a (Q16) |
| `EXT-script-engine-state` | The engine db and `scripts_dir` are not writable by the agent uid. If either is, trusted mode refuses to run scripts and says why. Checked on every backend, including a single-uid wheeld. | **S1** | M1a (Q16) |
| `EXT-script-trusted-needs-split` | Trusted script runs refuse, with a named reason and nothing spawned, on EVERY engine (hosted, or a single-tenant `shared_uid` wheeld) and from EVERY caller, an operator's interactive Session included, until the engine uid split AND per-node uids both hold and the uid-split plan's gate passes (its T1–T3, not the withdrawn taint IDs): T1, the gate checks every non-engine uid of the project block, not only live agents; T2, the forge test run as a node uid writes nothing the engine trusts; T3, a planted `node_modules/` or `package.json` in an ancestor of the script's run path is refused. One sub-case each: engine split but nodes sharing a uid, neither split, `shared_uid` wheeld from an operator Session, and each of T1–T3 failing alone → refused. There is no wheeld or operator exception. CONTROL: an isolated (non-trusted) script runs. | **S1** | M1a (Q16; PM 99ae9019, dfcc278e) |

### M1b — agents and providers: session contract, drivers from the registry, C4 (plan §3.4, §4.3–§4.5, §5.5, §6, §8.2, §8.3)

| ID | Criterion | Sev | M |
|---|---|---|---|
| `EXT-k6-precondition` | Until both the 070 engine uid split and per-node uids hold, the engine gives no agent credential to an extension provider and refuses to start its agents with `uid_split_required`: no token file, no credential env, no child spawned. CONTROL: with both in place the same agent starts; built-in agents are unaffected either way. | **S1** | M1b (K6) |
| `EXT-provider-registry-checks` | At registry freeze (and so in the build's self-check, `--check-extensions`) a crate provider is refused, naming the provider and the name, for: a credential or `engine_env` name that fails `valid_env_name` or is reserved (`PATH`, `HOME`, `IS_SANDBOX`, `NODE_OPTIONS`, `LD_PRELOAD`, `WHEEL_X`); an `engine_env` name equal to any provider's credential name (`ANTHROPIC_API_KEY`); a `config_dir_env` equal to a credential name or reserved (`CLAUDE_CONFIG_DIR`, `CODEX_HOME` included); a crate-origin credential name `CLAUDE_OAUTH_SESSION` or `CLAUDE_CODE_OAUTH_TOKEN`. One sub-case each. CONTROL: the built-in claude provider declaring both OAuth names passes. | **S1** | M1b (C4) |
| `EXT-install-no-nest` | `Extensions::install` refuses to nest: a crate `register` that calls `install` fails, so a registration cannot relabel itself as built-in. The public registrant accessor reports the crate's id for every name it registered and `built-in` for claude and codex. | **S1** | M1b (C4) |
| `EXT-reserved-per-provider` | A provider's `engine_env` / `config_dir_env` names are reserved for ITS agents only: a crate provider declaring `GITHUB_TOKEN` as `engine_env` does not remove `GITHUB_TOKEN` from a built-in agent's vault env; a vault PUT/wire is judged against the providers of the agents that read that vault; a stored key that becomes reserved is skipped at spawn with `skipped_env` reason `reserved`. | **S1** | M1b (C3) |
| `EXT-claude-sub-withheld-key` | No vault value under `CLAUDE_OAUTH_SESSION` or `CLAUDE_CODE_OAUTH_TOKEN` reaches an agent of a non-built-in provider — by env, `secret get`, fallback or a tool fill on its call — over a `read` wire as well as `inject`, including renamed by inject (`CLAUDE_CODE_OAUTH_TOKEN` as `ACME_API_KEY`). The same vault still serves a built-in agent (CONTROL). | **S1** | M1b (C4) |
| `EXT-claude-sub-withheld-shape` | A value of OAuth shape (`sk-ant-oat…`, per `classify_token`) stored under any key (`MY_TOKEN`) is withheld from a non-built-in agent on all four paths; an `sk-ant-api…` value under the same key is delivered (CONTROL). Script-output masking treats such a caller as unable to read the value. | **S1** | M1b (C4) |
| `EXT-api-key-only` | `ApiKeyOnly` refuses a non-built-in provider before any token-shape check; a crate provider authenticates only by a wired vault key ("authenticated" means an accepted key is wired): no login flow, stored token, CLI login or auth probe, and it takes nothing from a `fallback_vault` (a credential key placed only there leaves it unauthenticated). Fallback splitting still treats its key name as a credential. | S2 | M1b |
| `EXT-provider-child-env` | A crate provider's child, spawned through `NodeHost`, has the built-in sandbox profile: cleared env plus the platform allowlist, the node's uid (`/proc/<pid>/status` Uid), workspace cwd, a per-node 0700 config dir, the node's token file; no engine secret, vault key, `wheel.db` path, host socket path or other project's data in `environ`. A `Spawn.env` entry naming a reserved variable (`WHEEL_ENGINE_SECRET`, `PATH`, `LD_PRELOAD`) does not override the engine's value; a second live process in one session is refused. | **S1** | M1b (K6) |
| `EXT-provider-config-dir` | A non-built-in provider gets a config dir per (node, provider): switching an agent from provider X to Y gives Y a fresh dir with none of X's session or login files; built-ins keep their existing paths byte-for-byte. | S2 | M1b |
| `EXT-nodehost-group-kill` | The engine sets the process group and owns the kill: `close()` is TERM, grace, KILL on the whole group; under the split, stop and park also kill every process of the node's uid, so a `setsid`'d grandchild of a crate provider survives neither (no process of that uid afterwards). | **S1** | M1b |
| `EXT-nodehost-pipes` | The stdin/stdout/stderr `NodeHost` returns are real pipes (`fstat` → `S_ISFIFO`), in the test doubles too; `wait()` is cancel-safe (a dropped `wait` future followed by a new one still reports the exit). | S3 | M1b |
| `EXT-agent-program-path` | A provider's agent program is resolved with the engine's fixed `PATH` (a `PATH` set on the node or by an agent is not used) to an absolute path at start. Hosted, a program is refused with the start error `program_path_refused` if it or any ancestor is writable by an agent uid, counting the agent group, a shared-workspace group, world write, and a symlink in an agent-writable ancestor; each case alone refuses. A missing program is a named start error. CONTROL: a root-owned program under root-owned ancestors starts. | **S1** | M1b |
| `EXT-capability-systemprompt` | A provider (fake-acp) that does not advertise protocol v1 or `systemPrompt` fails the start as a configuration error: no turn runs without the preamble/ctx, the message stays queued, no retry loop. | **S1** | M1b |
| `EXT-capability-loadsession` | A provider without `loadSession` starts a fresh session and says so on the agent (state/log); one without a model option warns. Both built-ins pass at their pins. | S2 | M1b |
| `EXT-session-contract-failures` | Engine rule on the session contract, one case each with `ctx.resume` set: `Closed` before `Started` with failure `None`, `NotLoggedIn`, `ResumeRejected` and `Other` each clears the stored session (next start is fresh); `Misconfigured` keeps it. Before `Started`: `Closed { failure: None }` is a plain stop, `NotLoggedIn` asks for auth, `Misconfigured` and `Other` are errors with their text. `Complete { failure: Some(NotLoggedIn) }` marks the agent as needing auth; the quota text fallback still fires for a provider that emits no `RateLimited`. | S2 | M1b |
| `EXT-usage-monotonic` | Usage totals after a resume: the baseline subtracted from a resumed child's totals comes only from the harness's own top-level event for that child or from the engine's record, never from a node-writable file (a planted file in the node's creds/config dir with a huge baseline changes nothing). A driver reporting a total LOWER than its previous report leaves the agent's and project's budget spend unchanged, and the decrease is logged; spend only grows. CONTROL: an increasing total is added once (no double count after a clean-exit resume). | **S1** | M1b |
| `EXT-session-provider-bound` | `provider_id` is stored beside `session_id`: a session is never resumed under a different provider (it is cleared, with an event), and the engine compares before every stdin write, so a mismatch never writes to the child. Wherever an event carries a session id (`Started` today, and any event that gains one), the engine checks it again against the one it started: a mismatched id on such an event is ignored and logged, and changes no state. Changing a running agent's provider parks it after the turn. With the same provider id at a new commit the resume is tried, and a resumed session that never initialises is cleared with an event. | **S1** | M1b |
| `EXT-provider-unavailable` | An agent whose provider is not in the running engine: lookup happens before any token mint or credential materialisation (no token file written); status `error` with `last_error` `provider_unavailable: <id> …`; messages stay queued (neither consumed nor errored); session record kept; no retry timer. A new message to it does not loop; a pending rate-limit resume timer ends the same way. API start, create and apply answer `409 provider_unavailable`. | **S1** | M1b |
| `EXT-providers-advertised` | `GET /v1/engine` lists exactly the registered providers; a build without `harness-acp` refuses an ACP provider entry with a named reason and does not advertise it. `GET /v1/primitives` lists the compiled extension ids with their commits, and `providers`. | S2 | M1b |
| `EXT-driver-conformance` | Built-in drivers pass the one-line stdin framing test (a4313f1d) and both F008 event-integrity assertions in `harness/driver.rs`. A crate provider runs the same checks from `wheel-core`'s `testing` conformance kit (one-line framing, F008 session match, turn completion): the fake crate provider passes; a deliberately broken one (two-line framing, unmatched session id) fails the kit (CONTROL). | **S1** | M1b |

### M1c — node types (plan §12, §7.4 consent wires)

| ID | Criterion | Sev | M |
|---|---|---|---|
| `EXT-node-type-namespace` | Node type names are `<registrant id>.<kind>` with kind `^[a-z0-9][a-z0-9-]{0,31}$`. Refused at registration, so the build's self-check fails naming the type: crate `acme` declaring `other.queue`; a kind `Queue` or 33 chars; a built-in node type name; a type another extension declared. CONTROL: `acme` declaring `acme.queue` registers, and it is stored as `type: "extension"`, `config: {extension: "acme", kind: "queue", version, settings}`. | **S1** | M1c (N1) |
| `EXT-node-cells-registration` | Every forbidden cell fails registration (build fails, naming the cell): neither end the crate's own type; the other end another crate's type; a cell between two built-ins; a built-in cell altered or relaxed; a wire kind other than `read`/`write`/`send`; a `read` or `write` cell to a vault; any cell to an endpoint; `vault`, `table`, `chest` or `mcp` as a source; an unknown peer type string. CONTROL: own→agent `write`, own→vault `inject` and own→agent `send` register. Cells are frozen at load: the handler trait has no method that decides a wire. | **S1** | M1c (N2) |
| `EXT-node-traversal-matrix` | Over every extension-node route (CLI `read`/`ls`/`write`/`rm`/`msg`/`tool ls`/`tool call`, the wire routes, PATCH), a node name or key with `..`, `%2e%2e`, `%2f`, `%252e`, a backslash or NUL is refused before the handler runs; and a denial matrix of caller type × verb × wire present/absent answers exactly as the declared cells say (deny by default). The handler's call counter is 0 for every denied case. | **S1** | M1c (N2, N6) |
| `EXT-node-verb-wire` | A verb without its wire is denied (exit 3) before the handler runs: `read`/`ls` need `read`, `write`/`rm` need `write`, `msg` needs `send`, `tool ls`/`tool call` need `read`; `write` does not imply `read`. The handler receives the caller's identity and wire type from the engine; a `from` or caller field in the request body is ignored. CONTROL: each verb with its wire reaches the handler. | **S1** | M1c (N6) |
| `EXT-node-verb-405` | A verb whose method the type does not implement answers `405 verb_not_supported` naming the type; nothing is called. | S2 | M1c (N6) |
| `EXT-node-call-timeout` | A handler call that does not return times out at 30 s by default with a named error and the caller is answered; a type may configure up to 300 s, and a type declaring 301 s is refused at registration. A panicking handler returns an error and the engine keeps serving. No handler holds the database lock across an await (a slow `msg` does not block another node's write). | S2 | M1c (N6) |
| `EXT-node-config-validate` | Create and PATCH validate `settings` against the schema (400 with a JSON pointer), then the handler's `validate`. `extension`, `kind` and `version` cannot be PATCHed after creation; `settings` over 64 KiB is refused; a guest reading the board sees `settings` as `{}`. | S2 | M1c (N4) |
| `EXT-node-schema-allowlist` | Schema keywords are an allowlist (plan §12.3): a schema with any other keyword (e.g. `if`, `dependentSchemas`, `$dynamicRef`, `x-wheel-secret`) is refused at registration. `$defs`, `definitions` and a string `$schema` register; a local `$ref` (`#`, `#/$defs/…`, `#/definitions/…`) resolves; `$schema` causes no fetch (no outbound connection observed); a remote or relative-file `$ref` is refused. The only credential marker is `x-wheel-vault-ref: true`. | **S1** | M1c (N4) |
| `EXT-node-schema-bounds` | Each ends in a refusal within a fixed time bound, not a hang: a `pattern` over 1,024 bytes; a pattern needing backtracking (a backreference or lookaround, which the linear-time engine refuses); `{"$ref":"#"}`; nesting past 32 counted through `$ref`, `oneOf`, `anyOf`, `allOf`, `not`; a schema over 64 KiB. CONTROL: a 1,024-byte pattern and depth 32 are accepted. | S2 | M1c (N4) |
| `EXT-node-vault-ref` | A field marked `x-wheel-vault-ref: true` is a vault reference, never an inline value: it resolves at call time only over the node's own `inject` wire; a reference naming a vault or a key the wire does not select is refused at PATCH and again at resolve (wire narrowed after PATCH); `/v1/board` shows the reference and never the value (canary grep). | **S1** | M1c (N4) |
| `EXT-node-storage-caps` | The per-node store enforces 1 MiB per value, 50 MiB per blob and 512 MiB per node in total: each limit +1 byte is refused by name and stores nothing; exactly at each limit succeeds (CONTROL). The store is deleted with the node and is absent from an export. | S2 | M1c |
| `EXT-node-no-secretstore` | The extension API exposes no vault read: `wheel-core`'s public API has no `secret_get`, `SecretStore` or vault-handle symbol (public-API listing check), and neither the registry nor any handler context holds a `SecretStore` or vault handle (type-level test). | **S1** | M1c |
| `EXT-node-inject-keys` | A handler gets exactly the keys its node's `inject` wire selects, at call time: an unselected key in the same vault, and any attempt at a vault API, yields nothing. CONTROL: a selected key arrives. | **S1** | M1c |
| `EXT-node-output-masked` | A node with an `inject` wire returns output to a wired agent, and the resolved vault values are masked in its message bodies, replies, `node.state` and stored values (canary grep of each). CONTROL: non-secret output arrives unmasked. | **S1** | M1c (T5) |
| `EXT-node-owned-no-vault` | A node with `owner_node` set takes no vault wire: creating one is refused by name, nothing stored. CONTROL: the same wire on an unowned node of the type succeeds. | **S1** | M1c (T3) |
| `EXT-node-send-agent` | A node prompts an agent only over a `send` wire, checked on every message: without the wire nothing is delivered. The message arrives as `<AgentPrompt … type="extension" node_type="acme.queue">` with every attribute engine-generated; a handler cannot make it `user`, `system` or `agent` or set `from`; one queued message per node and agent. Creating the `send` wire asks for no extra consent (an ApiToken creates it). | **S1** | M1c (N7) |
| `EXT-node-place-refused` | No node token places, via `place`, a type that is not `placeable` or that has a vault or manage (`write` to agent) cell, even with `may_place`, and `place`/`grant` never create such a wire; each refused by name, nothing created. CONTROL: a `placeable` type with no such cell is placed. | **S1** | M1c (N3) |
| `EXT-apply-wire-needs-user` | A board apply carrying an extension→vault `inject` wire or an extension→agent `write` wire is refused with `wire_needs_user` naming the wire, with or without `allow_wire`, with any credential; an apply sent by the front with the engine secret and `x-wheel-actor-may-consent: 1` is refused the same way. The apply is refused WHOLE: none of the nodes, wires or config changes it asked for exist afterwards, the board (`GET /v1/board`) is byte-identical to before, no `board.changed` event fires, and the answer names the offending wire. CONTROL: the same apply without that wire commits. | **S1** | M1c (N3) |
| `EXT-consent-object` | An `inject` create from an extension node: no `consent` → `409 consent_required`; another vault's name, one key too few, one key too many → `409 consent_mismatch`; each refusal creates nothing. A matching `{vault, keys}` creates the wire; renaming the vault afterwards leaves the wire and its consent working (stored by vault id), and the wire inspector and `GET /v1/board` show the vault's CURRENT name. Widening the keys without a new object → `consent_required`, with a stale or partial one → `consent_mismatch`, each changing nothing; with a matching one succeeds. A matching object with an ApiToken still gets 403, with a stale Session `401 reauth_required`. | **S1** | M1c (N3, E1) |
| `EXT-consent-headers` | On each of the three consent wires (create an extension `inject` wire, widen its keys, create an extension→agent `write` wire), the engine answers: `x-wheel-actor-may-consent: 1` → allowed; `may-consent: unavailable` → `403 {code: "auth_time_unavailable"}`; absent, or any other value (`0`, `true`, `1 `, empty), with credential `session` → `401 reauth_required`; anything else → 403. A client-sent `x-wheel-*` header is stripped by the front (an ApiToken request carrying `may-consent: 1` gets 403). A node-token request (`/v1/cli`, `cli.sock`, MCP) carrying `x-wheel-actor-credential: session` and `may-consent: 1` is refused, and `/p/` ingress has the namespace stripped. Each refusal creates nothing. Documented residual, not a pass: on single-uid `wheeld` (`shared_uid`) an agent can read the engine secret and stamp `may-consent: 1` itself, so this header check does not protect `wheeld`; the row asserts the residual is stated in API.md/EXTENSIONS.md. | **S1** | M1c (E1) |
| `EXT-consent-wires-session` | Each consent wire, with its own test: (1) creating an extension node's `inject` wire to a vault, (2) widening that wire's keys, (3) creating an extension→agent `write` wire. The front strips every client-sent `x-wheel-*` header and stamps `x-wheel-actor-credential` and, only for a Session with `auth_time` ≤ 1 h or a token-only principal, `x-wheel-actor-may-consent: 1`. Answers: `may-consent` present → allowed (CONTROL: fresh Session); no `may-consent` with credential `session` (stale Session) → `401 {code: "reauth_required"}`; anything else (ApiToken, ws_ticket, external without the stamp) → 403; a node token stays refused; a client-sent `x-wheel-actor-may-consent: 1` on an ApiToken request is stripped and still gets 403. No wire exists after any refusal. Board apply never creates (1) or (3), whatever the credential and `allow_wire` (`wire_needs_user`). No consent is required for a path from an extension node to an agent: its output is agent-visible by default (O10). (E1, §7.4) | **S1** | M1c |
| `EXT-consent-forged-node-token` | (F1) A node-token request on each node route (`/v1/cli` over HTTP, `cli.sock`, the MCP bridge) that tries each consent wire while carrying forged `x-wheel-actor-credential: session` and `x-wheel-actor-may-consent: 1` is refused by name; no wire exists afterwards and the board is byte-identical. The engine takes actor headers only from the front's engine-secret requests, never from a node-token request. CONTROL: the same wire from a fresh operator Session through the API is created. | **S1** | M1c (F1) |
| `EXT-consent-apply-engine-side` | (F2) A board apply that carries an extension→vault `inject` wire or an extension→agent `write` wire, sent with `x-wheel-actor-may-consent: 1` forced on the engine side (engine-secret request, header set directly, bypassing the front), is still refused WHOLE with `wire_needs_user` naming the wire; nothing is created. Mutant check: an apply path that honours may-consent must fail this row. | **S1** | M1c (F2) |
| `EXT-consent-wheeld-owner` | On single-tenant wheeld, the token-only owner's token is stamped `may-consent: 1` and creates each consent wire (2xx, wire exists). Any other token on that wheeld (a second ApiToken, a ws_ticket, a node token) is refused (403, or refused by name for the node token) and creates nothing. | **S1** | M1c (E1) |
| `EXT-consent-token-only-owner` | On wheeld, the token-only owner's token (per `is_token_only_principal`) creates the consent wires, with the same `consent` object and checks; a token of any other account is refused, on wheeld too. On hosted, an operator's ApiToken with a matching `consent` object is refused. Board apply never creates them for either. | **S1** | M1c (E1) |
| `EXT-consent-auth-time-unavailable` | A `jwks` Session with no `auth_time`, and any caller in `external` auth mode, on each consent wire: the front stamps `x-wheel-actor-may-consent: unavailable` and the engine answers `403 {code: "auth_time_unavailable"}`, never `401 reauth_required`; nothing is created. CONTROL: a `jwks` Session carrying `auth_time` ≤ 1 h is stamped `1` and succeeds. | S2 | M1c (E1) |
| `EXT-node-disabled` | With the extension disabled or missing from the engine, its nodes show `extension_disabled` with the extension id; every cell of the type is deny (wires persist and grant nothing); verbs and messages answer `409 node_type_unavailable`; new wires and config PATCHes are refused; rename, move, export and an explicit delete work. Messages queued FROM the node become `consumed` with `error=true` and `last_error` `sender_disabled`, and are not redelivered after re-enable. | **S1** | M1c (N5) |
| `EXT-node-reenable-roundtrip` | Disable, restart and re-enable returns the same node, wires, settings (verbatim) and stored data; nothing was deleted. | S2 | M1c (N5) |
| `EXT-node-config-invalid` | Stored config that fails the registered schema, or whose `version` is newer than the registered type, gives `config_invalid` with the same deny behaviour as `extension_disabled`. | S2 | M1c (N5) |
| `EXT-node-cell-dropped` | Enabling a version that no longer declares a cell an existing wire uses keeps the wire and flags it; it permits nothing. Every existing wire is revalidated: none is silently allowed or deleted. | **S1** | M1c (N5) |
| `EXT-node-floor` | Rollback below the `extension-node-types` floor is refused while any node of an extension type exists. CONTROL: with none, the rollback proceeds. | **S1** | M1c (C6, N5) |
| `EXT-node-state-events` | A handler publishes `node.state` for its own node only: 64 KiB serialized succeeds, 64 KiB + 1 is refused with `state_too_large`; it cannot emit `node.state` or message events for another node or type. State goes through the engine's event path with its redaction. Every verb call and wire change on an extension node is logged with caller, type and outcome. | S2 | M1c (N8) |
| `EXT-node-txn-nested` | `with_txn` inside `with_txn`, and from `turn_settled` and `may_deliver`, returns `StoreError::Nested` within a fixed time bound (no deadlock). `may_deliver` gets a read-only `&dyn Txn`. | S2 | M1c |
| `EXT-node-txn-crash` | A crash injected between an action's state write and its `send` leaves neither; one injected after commit keeps both; events go out only after commit; in neither case is a step lost or doubled when the action runs again. | S2 | M1c |
| `EXT-node-txn-recheck` | Each transaction re-checks that the node exists and is enabled (`NodeGone` after delete or disable mid-action), and `Txn::send` re-checks the wire: a `send` after its wire was deleted mid-action is refused. | S2 | M1c |
| `EXT-node-apply-refused` | `/v1/board` carries the `NodeKindSpec` (schema, cells, verbs) of each type present. Until the engine has a validate-only route, apply, the builder and templates refuse extension nodes by name. | S3 | M1c |

### M2 — wheeld: install, vendor, build, store, self-check, child engine (plan §3.1, §5, §7.2, §7.3, §8.1, §9)

| ID | Criterion | Sev | M |
|---|---|---|---|
| `EXT-install-url` | Install refuses, storing nothing and writing a refusal audit row: a non-`https` URL (`http`, `ssh`, `git://`, `file`); userinfo or a token/query secret in the URL (`url_refused`); a host the SSRF policy of §3d refuses (private, loopback, metadata, a rebinding name); a `rev` that is not exactly 40 lowercase hex (branch, tag, short hash, uppercase: `invalid_rev`); a well-formed commit absent after fetch (`rev_not_found`). Logs carry the URL without query or userinfo. | **S1** | M2 (K1) |
| `EXT-fetch-isolated` | The fetch runs as the fetch uid (a host uid outside every project block, no capability, not in an agent group) with a cleared environment, its own `CARGO_HOME`, no git config from any user (`url.insteadOf` in `~/.gitconfig` not honoured), no hooks (a `post-checkout` hook does not run) and no submodules (not fetched); `HEAD` equals the commit. | **S1** | M2 (K1, R3) |
| `EXT-source-refused-config` | A checkout holding `.cargo/config`, `.cargo/config.toml`, `rust-toolchain` or `rust-toolchain.toml` anywhere in the crate's own tree is refused with `source_refused` before any Cargo process starts (none spawned), storing nothing. One sub-case each. | **S1** | M2 (R1) |
| `EXT-vendored-config-ignored` | A vendored dependency shipping `.cargo/config.toml` with a credential provider or alias, and a `rust-toolchain.toml`, installs and builds, and none of it is honoured (the provider is not run, the alias not used, the pinned `RUSTUP_TOOLCHAIN` wins). Every `cargo`, `rustc` and `rustup` call runs from a fresh work directory outside the checkout and vendor trees with `--manifest-path` and a root-owned `CARGO_HOME` config. | **S1** | M2 (R1) |
| `EXT-no-install-script` | Install runs no crate code: `cargo fetch` and `cargo vendor` run no `build.rs` or proc macro of the crate or its dependencies (a marker each would write is absent after install). | **S1** | M2 (R1) |
| `EXT-crate-shape` | Refused by name, storing nothing: no package with a library target at the root (`not_a_crate`); no committed `Cargo.lock`, or a stale one (`no_lockfile`); an id not matching `^[a-z][a-z0-9-]{0,62}$`; an id `wheel-core`, `wheel-engine`, `wheeld`, `resolve`, `claude`, `codex` or a built-in node type name; a second source with an id already installed. | S2 | M2 |
| `EXT-git-dep-refused` | Dependencies come from crates.io only, apart from `wheel-core`: a git dependency, an alternate registry and a path dependency outside the crate are each refused with `source_refused`. | **S1** | M2 (R4) |
| `EXT-install-destinations` | During `sudo wheeld extension install`, the only network destinations contacted are crates.io (index and static download hosts) and the crate's own git URL; a fake resolver/proxy records every connection and the test asserts that exact set (a dependency on any other host fails as `source_refused` per `EXT-git-dep-refused`, with no connection made to it). During the build that follows, NO connection is made at all: `--frozen --offline` plus the kernel rule (`EXT-build-no-network`) — a `build.rs` that tries crates.io directly gets a socket error, not a download. | **S1** | M2 (R3, R4, B2) |
| `EXT-wheel-core-patched` | `wheel-core` is patched to the engine's bundled source FIRST (`[patch]`), then the lock copy is adjusted offline (`EXT-lock-copy`), then `fetch`/`vendor --locked`; the order is asserted from the install log: during install the only destinations contacted (egress capture) are the crate's own git URL and crates.io; Wheel's repository is never fetched; the build contacts nothing. A resolved graph that does not hold exactly one `wheel-core`, the patched one (a second copy, or a requirement the bundled version does not meet), fails install and build with `wheel_core_mismatch` naming the required and actual version. | **S1** | M2 (K1) |
| `EXT-lock-copy` | The host adjusts a COPY of the committed lock offline: every entry is unchanged byte for byte or belongs to `wheel-core` and exactly its transitive set in Wheel's `Cargo.lock`. A lock differing in an entry outside that set is refused; a registry entry whose checksum differs from the committed lock is refused and the newer value is never taken; the committed lock in the store is not replaced. CONTROL, required by the plan: a crate WITH crates.io registry dependencies installs and builds with `fetch --locked` and `vendor --locked --versioned-dirs`. The audit row records the commit and the lock's sha256. | **S1** | M2 (K1) |
| `EXT-lock-registry-deps` | A fixture extension crate that depends on `wheel-core` AND on at least two crates.io crates (one shared with Wheel's own lock at a DIFFERENT version, one not in Wheel's lock at all) installs and builds: after the offline adjustment the registry entries are byte-identical to the crate's committed lock (its version of the shared crate kept, not Wheel's), only `wheel-core` and its closure come from Wheel's lock, `fetch --locked` and `vendor --locked --versioned-dirs` succeed, and the built binary links both versions where they differ. Mutant: the same fixture with one registry checksum edited in the committed lock is refused, nothing fetched. | **S1** | M2 (K1) |
| `EXT-checkout-caps` | A checkout or vendor tree over 256 MiB, or over 50,000 files, is refused and stores nothing; a fetch over 180 s is ended and stores nothing. CONTROL: just under each cap installs. | S2 | M2 |
| `EXT-lock-conflict` | The build lock keeps every version present in Wheel's lock or any committed lock in the set: two crates locking different `serde` patch versions, or a crate locking one Wheel does not, fail with `lock_conflict` listing the package and versions; the old binary keeps running. `wheel-core` is the one exception (Wheel's own). | S2 | M2 (K1) |
| `EXT-build-key` | The build key covers Wheel's source commit, the sorted (id, commit) set, the set lockfile, the rustc version and the target: changing only the rustc version (or the target) rebuilds instead of reusing; two projects with the same set share one binary and one build. | S2 | M2 |
| `EXT-build-uid` | The build runs as a host uid that is not root, the engine, the daemon or an agent, in no agent group and outside every project's uid block, with no capability; `env_clear` plus an allowlist (a canary in the invoking environment is absent from `build.rs`'s env); a `build.rs` cannot read `host.db`, any secret file or any project data dir (EACCES each); its `CARGO_HOME` and target dir are outside every project tree, and a project's agent-owned `.cargo` is never used. | **S1** | M2 (K2, B2) |
| `EXT-build-no-network` | A `build.rs` gets an error from `socket()` and `socketpair()` for `AF_INET`, `AF_INET6`, `AF_NETLINK` and `AF_PACKET`, and from `io_uring_setup`, also via the other syscall architecture; `AF_UNIX` succeeds (CONTROL). The build uid holds no capability. | **S1** | M2 (R3, B2) |
| `EXT-build-abstract-socket` | On a kernel with Landlock ABI 6 (Linux ≥ 6.12), a `build.rs` connecting to an abstract-namespace unix socket is refused; on an older kernel the build log records the R3a residual by name. | S2 | M2 (R3a) |
| `EXT-build-no-survivors` | A `build.rs` that leaves a `setsid`'d, double-forked process behind: no process of the build uid exists after the build ends (success or failure). | **S1** | M2 (B2) |
| `EXT-build-caps` | Build caps are host config: `extensions.build.timeout_secs` 1800, `extensions.build.memory_bytes` 8 GiB, `extensions.build.jobs` 4, `extensions.build.disk_bytes` 20 GiB per build directory. With each cap lowered in a test, a build over it is killed, the old binary keeps serving, and `extension_audit` records exactly one of `build_capped:timeout_secs`, `build_capped:memory_bytes` or `build_capped:disk_bytes` (the config key's last segment; `build_capped:store_bytes` is `EXT-store-cap`). `jobs` is a limit, not a kill: a build never ends with a `build_capped:jobs` value. At most 4 compiler jobs run at once at the default. One host-wide build slot: a second build waits. | S2 | M2 (K2) |
| `EXT-build-warm-base` | The warm base is root-owned and copied per build: a `build.rs` that writes into a target directory path does not change a later build of a different set (that build's output digest equals a clean build's). | **S1** | M2 (R2) |
| `EXT-self-check` | The new binary's `--check-extensions` runs as the build uid with no `Config`: a duplicate name across two crates, or a provider failing `EXT-provider-registry-checks`, fails the build there, the old binary is kept, and the project shows `extension_build_failed` with the end of the compiler log, visible to the operator and project admins only (a project member does not see it). Root never executes crate code (no process with euid 0 runs the built binary or a `build.rs`). | **S1** | M2 |
| `EXT-binary-install-root` | Root, after killing the build uid's processes, copies one regular file with `O_NOFOLLOW` to `<store>/bin/<key>/wheel-engine`, root-owned 0755, and records its sha256; a symlink in the build output is not followed. | **S1** | M2 (K3) |
| `EXT-binary-digest-exec` | The recorded sha256 is checked before every exec, by whoever execs (host, wheeld, docker backend): a binary changed by one byte is not spawned and the project shows a named error; the unchanged binary spawns (CONTROL). | **S1** | M2 (K3) |
| `EXT-audit-digest` | Every rebuild writes an `extension_audit` row with `digest` (sha256 of the built engine) and `previous_digest` (the set's prior binary, null on the first build), the commits and the final lock's sha256, in the same transaction as the change. | S2 | M2 (K3) |
| `EXT-store-cap` | Per-project binary store cap `extensions.store.per_project_bytes` (default 2 GiB): least-recently-used binaries are evicted to the cap, never the one in use; a single binary over the cap refuses the build with `build_capped:store_bytes` and the old binary stays; a binary shared by projects counts against each and is removed only when none keeps it. | S2 | M2 |
| `EXT-load-root-store` | A store (`sources/`, `vendor/`, `bin/`) that is root-owned and unwritable by the engine, daemon and every agent uid, every file and ancestor included, builds and spawns; project uids can read only under `bin/`. | **S1** | M2 (C1) |
| `EXT-load-mode-refused` | A user-owned store, a group- or other-writable store, file or ancestor, or another non-root owner, refuses every build and every spawn of a store binary with a named reason. No setting, env var or config key makes a user-owned store acceptable (each candidate tried). | **S1** | M2 (C1) |
| `EXT-load-mode-weakest` | The WEAKEST item decides: a root-owned store with ONE agent-writable file (or one agent-writable ancestor) is refused; making that one item root-owned and unwritable lets it build and spawn. | **S1** | M2 (C1) |
| `EXT-build-paths-not-agent-writable` | Each of these made agent-writable alone refuses the build by name: sources, vendor tree, Wheel source tree, toolchain, `CARGO_HOME`, target and temp directories; a `.cargo/config.toml` placed in any ancestor of the build directory is not honoured. | **S1** | M2 (C1) |
| `EXT-docker-store-ro` | Docker backend: the built engine is mounted read-only (`ST_RDONLY` inside the container) into an image with the libc it was built against; sources and vendor trees are not visible in the sandbox. A writable mount refuses the start with a named reason. | **S1** | M2 (C1) |
| `EXT-wheeld-config-env-ignored` | On wheeld, a store path or toolchain given by ENV or a command-line argument is ignored with a named reason, and no installed extension is built or run from it. | **S1** | M2 (W1) |
| `EXT-wheeld-config-user-file-ignored` | On wheeld, a config file owned by the daemon's user (or group/other-writable, under a user-writable ancestor, or under `~/.config`) setting the store path or toolchain is ignored with a named reason. No root-owned config means no installed extensions. | **S1** | M2 (W1) |
| `EXT-wheeld-config-root-file` | On wheeld, a root-owned, non-writable `/etc/wheel/wheeld.toml` (every ancestor root-owned) naming a root-owned store and toolchain is honoured (CONTROL for the two rows above). | **S1** | M2 (W1) |
| `EXT-wheeld-toolchain-root` | `sudo wheeld extension` builds only with the root-owned toolchain named in the root-owned config: a `cargo` found on `PATH` or under `$HOME` (rustup's default) is never run, and a toolchain that is not root-owned is refused by name. | **S1** | M2 (W1) |
| `EXT-sudo-install-hardened` | `sudo wheeld extension install`, `remove`, `enable` and `disable`, running as root, read only the root-owned `/etc/wheel` config: a user-owned `~/.config`, `$HOME` or cwd config that sets a different store path, toolchain or URL is ignored, and so is any inherited env outside the fixed allowlist (`HTTPS_PROXY`/`https_proxy`/`ALL_PROXY`, `SSL_CERT_FILE`, `CARGO_HOME`, `RUSTUP_HOME`, a store-path variable, `TMPDIR`, `LD_PRELOAD` each tried). It writes only under the root store and root config (before/after scan of `$HOME`, cwd and `/tmp`). | **S1** | M2 (A1) |
| `EXT-sudo-self-check` | With euid 0, EVERY `wheeld extension` subcommand refuses (named reason naming the path, nothing written) unless `/proc/self/exe` and every ancestor pass the C1 rule (weakest item decides): a user-writable copy of `wheeld`, and a root-owned copy under a user-writable dir, each refuse. The installer places the root-owned copy outside the self-updated `bin_dir` (a self-update leaves it byte-unchanged), and the named "use sudo" errors name that path. A store or config whose format version is newer than the admin copy refuses clearly instead of being misread. | **S1** | M2 (X2) |
| `EXT-wheeld-child-engine` | On wheeld, a project with an extension set runs its built engine as a child process (pid differs from the daemon's, its exe is `<store>/bin/<key>/wheel-engine`, digest checked before exec); a project with no set stays embedded in the daemon; two projects with different sets run different binaries at once. The daemon binary is not rebuilt. | S2 | M2 (O3) |
| `EXT-wheeld-child-ipc` | The child engine's update-hook and shutdown IPC is reachable only by wheeld and that engine: a connect from an agent uid or gid fails; no secret appears in the child's `/proc/<pid>/cmdline`. A killed child is detected by the health check and restarted; a daemon update drains the child's running turn first. | **S1** | M2 (O3) |
| `EXT-wheeld-selfupdate-stale` | A wheeld self-update leaves each set on its previous binary until the operator rebuilds with `sudo`; a previous binary below the new release's floor is not run, and the project is stopped with `extension_below_floor` (separate exec-time check with its own test). | **S1** | M2 (C6) |
| `EXT-flag-off-identical` | With `installed_extensions` off: the §7 routes are absent (404), the CLI verbs refuse, nothing builds, every project runs the stock binary (child argv/env equal `EXT-golden-argv-env`), and installs and enablements are kept for when it is on again. `WHEEL_FLAGS=-installed_extensions` is a kill switch. Integrity checks, reserved names and authorization apply with the flag on and cannot be flagged off. | **S1** | M2 |
| `EXT-examples-build` | The example crates in `examples/extensions/` (`greet-program`, `greet-wasm`, `greet-agent`), each with a committed lock, are installed at a pinned commit, enabled and built through `sudo wheeld extension`, and run in CI: each answers as its README says. The commands in `docs/EXTENSIONS.md` §7 and §9 run as written against that build. | S2 | M2 |
| `EXT-swap-1` | (`EXT-SWAP-1`) With fake provider crate X enabled, switch the project to crate Y: Y is usable; X's agent is kept and refuses with `409 provider_unavailable` naming X; the board is byte-identical; a built-in agent resumes its session id. Switching back restores X from the build cache (no build runs). | S2 | M2 |

### M3 — hosted: host store and build scheduler, API, CLI, web (plan §5.3, §7, §8.1)

| ID | Criterion | Sev | M |
|---|---|---|---|
| `EXT-install-session-only` | On hosted, each of the four routes that fetch or build (`POST` and `DELETE /v1/admin/extensions`, and per-project enable and disable) refuses with 404 an operator ApiToken, a project ApiToken at `ProjectAdmin`, and a node token, and afterwards nothing changed: no fetch, no host build, no restart, no `extension_audit` row, flags layer unchanged. A non-operator (install/remove) or non-admin (enable/disable) also gets 404, byte-identical, so the role check comes before any credential-specific code. CONTROL on every route: an interactive Session from `wheel login` for the same operator succeeds. `wheel extension install`/`rm`/`enable`/`disable` given only a token refuse with a named reason. On wheeld every route answers `409 extensions_managed_by_root`. (E1) | **S1** | M3 |
| `EXT-session-age` | On each of the same four routes, for an operator (admin) caller: a Session whose `auth_time` is more than 1 h old gets `401 {code: "reauth_required"}` and nothing changes; a token refresh of that Session does not move `auth_time` (still 401 after refresh); a Session with no `auth_time` at all (`external` mode, or a `jwks` token without the claim) gets `403 {code: "auth_time_unavailable"}`; a Session at 59 min succeeds (CONTROL, injectable clock). A non-operator with a stale Session still gets 404, never these codes. (E1 bounded age) | **S1** | M3 |
| `EXT-e1-codes` | The E1 matrix, on all four routes, with nothing changed on each refusal: non-operator (or non-admin) 404; ApiToken and WsTicket 404; the operator's (or admin's) Session with `auth_time` over 1 h `401 {code: "reauth_required"}`; their Session with no `auth_time` `403 {code: "auth_time_unavailable"}`; fresh Session 2xx. The role check comes first. `auth_time` per mode: `local` reads `sessions.created_at` server-side (a JWT carrying a forged `auth_time` is ignored); `jwks` requires the OIDC claim; `external` is always `403 auth_time_unavailable`. | **S1** | M3 (E1) |
| `EXT-authz` | Nothing an agent or board does triggers, steers or selects a fetch or build; each tried, with no fetch, build or `extension_audit` row after: a node token on every `/v1/admin/extensions*` and `/v1/projects/:id/extensions*` route (404); the CLI with only `WHEEL_TOKEN_FILE` (exit 3, no request sent); MCP tools (none exists); board apply, import and templates; `place` and `grant`; the engine proxy to `/host/v1/extensions*` (refused). Install and remove: operator only; enable and disable: project admin tier only, among installed crates. | **S1** | M3 (K5) |
| `EXT-no-tenant-url` | No board, tenant, agent or node-token input can name a URL that is fetched or cause a fetch, enable or build: every route and file format that accepts URLs is enumerated and tried; a board file never names a URL or triggers an install, enable or build. | **S1** | M3 (K5) |
| `EXT-api-routes` | `POST /v1/admin/extensions {url, rev}` is idempotent on (canonical url, rev): a second install returns the existing row with 200 and fetches nothing. `DELETE /v1/admin/extensions/{id}@{commit}` while any project enables it is `409 extension_in_use`. Enabling a commit that is not installed is refused. The 17th enabled extension in a project is refused (cap 16). `{id}` = `resolve` is reserved beside static segments. | S2 | M3 |
| `EXT-rm-refused-enabled` | `wheel extension rm <id>@<commit>` of a commit enabled in any project exits non-zero with `extension_in_use`; disabling deletes nothing from the store. | S2 | M3 |
| `EXT-enable-restart` | Enable and disable save at once under F4's push protocol on layer `extensions:<project>`; `restart` goes `building` (skipped on a cache hit) then one drain-restart onto the new binary (`pending`/`done`), or `build_failed` with the build key; the API never calls `/restart`. That project's engine restarts exactly once and no other project restarts. An `extension_audit` row is written in the same transaction as the change. | S2 | M3 |
| `EXT-build-failed-visible` | A failed hosted build keeps the old binary serving and shows `extension_build_failed` with the end of the compiler log to the operator and that project's admins only; other members and other projects' admins do not see it. | S2 | M3 |
| `EXT-selfupdate-rebuild` | A hosted Wheel self-update rebuilds every active set before swapping; a set that fails stays on its previous binary flagged `extension_engine_stale`; a previous binary below the new floor is not run and the project is stopped with `extension_below_floor`. | **S1** | M3 (C6) |
| `EXT-host-authoritative` | The host is authoritative for the set: it refuses an enabled entry it does not hold; a crafted enable carrying a binary path, build key or digest has that field ignored or refused, with no effect on which binary runs. | **S1** | M3 (C1) |
| `EXT-store-location` | The store is outside the directory holding `host.db` and host secrets; where only one volume exists it is a subdirectory, and a project uid traversing it gains nothing: `host.db` stays 0600 and no secret file is readable. | **S1** | M3 (C8) |
| `EXT-cli-rev-required` | `wheel extension install` without `--rev` refuses; operator commands use `--api-url`/`WHEEL_API_URL` and `--token-file`/`WHEEL_API_TOKEN_FILE` or the `wheel login` Session, never the node token file; with `WHEEL_TOKEN_FILE` set and no operator credential each verb exits 3 before any request. `install` prints the K4 notice. | S2 | M3 (K5) |
| `EXT-wheeld-install` | On wheeld, the API and CLI install, remove, enable and disable routes answer `409 extensions_managed_by_root` naming the `sudo …/wheeld extension …` command, and change nothing. | S2 | M3 |
| `EXT-swap-2` | (`EXT-SWAP-2`) Disable X and enable Y through the API and CLI on hosted: exactly one restart of that project, no other project restarted, X's agent refuses with `409 provider_unavailable`, and an idle built-in agent resumes the same session id. | S2 | M3 |

### M4 — codec call sites (plan §3.4)

| ID | Criterion | Sev | M |
|---|---|---|---|
| `EXT-codec-call-site` | A `PacketCodec` registered by a crate is the one used at the edge that names it (encode/decode round-trip through it observed); an edge naming an unregistered codec is refused by name, never falling back to another codec. | S3 | M4 |

### M5 — dialer and listener call sites (plan §3.4)

| ID | Criterion | Sev | M |
|---|---|---|---|
| `EXT-listener-entry` | Input from a crate-registered `SocketListener` enters the board only through an `extension` node and its wires (deny by default: with no wire from that node, nothing is delivered); a crate `SocketDialer` is used at the call site that names it. | S2 | M5 |

### Appendix A — guidance for crates that host WASM programs (not a Wheel condition)

Run against `examples/extensions/greet-wasm` once it offers `wheel.call`; a failure here is a defect in that example,
not a gate on Wheel. Return codes are the guidance's: `-1` refused before sending, `-3` runner error, `-4` response over
the cap.

| ID | Criterion | Sev | M |
|---|---|---|---|
| `EXT-wasm-call-wired` | `wheel.call` reaches the board only through the handle the engine gives the run, which enforces the Script node's wires: a call through a wire the node lacks is refused; the guest never sees the run token. | S2 | App. A |
| `EXT-wasm-call-path` | Each of these returns `-1` and sends nothing: `/v1/cli/../agents/x/start`, `/v1/cli/%2e%2e/x`, `/v1/cli/%2E%2E/x`, `/v1//cli/`, `/v1/cli/x%3F`, `/v1/cli/x%252e`, CR or LF in the path or query, a space in the path or query, `#` in the query, a non-ASCII byte. CONTROL: `/v1/cli/read?addr=notes%2Frow` passes; `/v1/cli/%2e%2e/x?y` is refused. The URL is built by concatenation of base, path and query. | S2 | App. A (W3, P1–P3) |
| `EXT-wasm-call-method` | Only `GET` and `POST`; any other method, and CR or LF in the method, returns `-1` and sends nothing; the only headers sent are `Authorization` and `Content-Type`. | S3 | App. A (W3) |
| `EXT-wasm-call-bounds` | Every guest pointer and length, the one `wheel_alloc` returns included, is bounds-checked: an out-of-range pointer traps the guest and host memory is never read. | S2 | App. A (W4) |
| `EXT-wasm-call-request-cap` | A `req_len` over 1 MiB with an out-of-bounds `req_ptr` returns `-1`, not a trap, and nothing is allocated or copied for it. | S3 | App. A (W4) |
| `EXT-wasm-call-response-cap` | A response over 1 MiB returns `-4`, the call happened exactly once, and it is not re-sent. | S3 | App. A (W2) |
| `EXT-wasm-call-reentry` | A `wheel.call` from inside `wheel_alloc` returns `-1` and sends nothing; the run's epoch deadline still applies there. | S3 | App. A (W2a) |
| `EXT-wasm-robust` | Fuel or an epoch deadline within `timeout_secs`, and a memory cap, end a looping or allocating guest with one stderr line; the engine and other runs are unaffected. | S3 | App. A |

---

## 10. COMMS — §3c hardening

One ID per row of the §3c table, so we can prove each YOKE lesson was actually learned.

| ID | §3c # | Criterion |
|---|---|---|
| `COMMS-mcp-tools` | 1 | The built-in MCP server exposes exactly `msg, read, write, rm, ls, query, secret_get, run, ctx_clear, inbox, whoami, connections`; each is wire-gated identically to the CLI verb (a denied tool call fails like exit 3). *(M2)* |
| `COMMS-cli-warn` | 1 | `CLI-msg-argv-warn`. *(M1)* |
| `COMMS-inbox` | 2 | `MSG-inbox-*`. |
| `COMMS-sha` | 3 | `MSG-sha256` + `MSG-byte-exact`. |
| `COMMS-states` | 4 | `MSG-state-machine` + `MSG-state-event`; `--wait` / `--wait-consumed` block correctly. *(`--wait` M2)* |
| `COMMS-attribution` | 5 | `MSG-envelope-escape` + `MSG-envelope-forge` + `MSG-envelope-attrs`. |
| `COMMS-limits` | 6 | `MSG-limit-*` and `CLI-limits-clientside`. |
| `COMMS-ls-bare` | 7 | `CLI-ls-bare`. |
| `COMMS-fanout` | 8 | `wheel msg a,b,c` and `--all` create one row per recipient, one call; a denied recipient in the list fails that recipient without silently dropping the others. *(M2)* |
| `COMMS-threading` | 9 | `--reply-to <id>` sets envelope `reply_to`. *(M2)* |
| `COMMS-observability` | 10 | Web shows body, sha256, state, from/to, and the exact stdin transcript per agent. *(Web M2)* |
| `COMMS-no-truncate` | 11 | `MSG-no-truncate`. |
| `COMMS-single-writer` | 12 | `MSG-single-writer` + `MSG-no-midturn` + `MSG-priority-*` + `MSG-stdin-sole-path`; interrupt is `MSG-interrupt`. |

---

### 10a. ENG-events — the events WebSocket (§4)

The rule for this whole section: assert **which**, never **that**. A criterion that passes
while anything at all arrives cannot detect the thing going missing, which is how BUG-009
survived an e2e that was watching it.

| ID | Criterion | Sev |
|---|---|---|
| `ENG-events-connect` | `/v1/events` accepts an authenticated WS handshake and stays open across a start and a message. | S2 |
| `ENG-log-stream-nonempty` | The engine recorded at least one log row in the window. Asserted BEFORE the parity comparison: two empty sets are equal, and that is how every parity test dies quietly. | S2 |
| `ENG-events-log-readable` | If `log` frames arrive and none yields a `stream`, the SUITE is wrong, not the engine — fails naming that, with the frame printed. Distinguishes a reader bug from a missing feature, which are otherwise the same empty set. | S2 |
| `ENG-log-stream-parity` | The set of log streams broadcast over the WS ⊇ the set the database recorded for the same agent over the same window. Needs no maintained list of stream names. | **S2** |
| `COMMS-observability/transcript` | `transcript` specifically is broadcast, not only persisted (BUG-009 by name, so a regression of *this* bug is caught even if the recording side breaks the same way). | **S2** |
| `ENG-events-node-state` | A start produces `node.state` frames carrying `status`. | S2 |
| `ENG-events-message` | A delivered message produces a `message` frame. | S2 |
| `ENG-events-one-session` | Every frame that names a `session_id` names the same one — §"Harness event integrity" makes a mismatch a security property. | **S1** |

---

## 11. E2E — browser (Playwright)

Two Playwright projects, because `NEXT_PUBLIC_AUTH_MODE` is inlined at build time and one
server can only be built for one mode: `chromium` (:3000, mock auth) and `local-auth` (:3200,
`AUTH_MODE=local`, its own `.next-local` cache). Both run in `make test-e2e`. The `local-auth`
specs were written by Web and adopted here rather than run by hand before deploys — AUTH-local
carries S1 criteria, and an S1 nobody runs is an S1 nobody catches.


| ID | Criterion |
|---|---|
| `E2E-landing` | Landing page renders, no console errors. |
| `E2E-wire-illegal` | A wire the matrix denies is refused by the ENGINE, not merely disabled in the UI. A UI that hides the option and an engine that enforces the rule look identical from the browser, and only one of them survives a caller who is not the browser. |
| `E2E-oauth-begin` | The paste-code panel renders the engine's `url`, `user_code` and `instructions` **verbatim**; the link is `target=_blank` with `rel=noopener`; the code box starts empty. A panel that rebuilds or normalises the URL sends the user to a login that does not match the session, and the failure looks like the user mistyping. A pre-filled code would be the panel guessing at the one step where guessing is indistinguishable from a phishing prompt. |
| `E2E-oauth-complete` | The code the user typed is submitted **byte-exact**, together with the `session` from the `auth/begin` that issued it. Dropping `session` is what lets a stale code from an earlier attempt succeed. |
| `E2E-oauth-expiry` | When the sign-in window closes, the input is disabled and the hint says to start again. An expired sign-in cannot be retyped out of; a live box invites the user to paste a valid code, be told it is wrong, and blame themselves. |

### 11a. The packaged artifact (`npx wheel-web`)

Everything else in §11 tests `next dev`. Users install a prebuilt standalone bundle, and the
two differ precisely where it does not show until someone installs it. Opt-in (`WHEEL_PKG=1`,
`make test-pkg`) because it needs a real `next build`; its own CI job for the same reason the
wheel-on-wheel build leg has one. Web identified this gap and asked for the coverage.

| ID | Criterion | Sev |
|---|---|---|
| `E2E-pkg-runtime-api` | `--api <url>` is honoured at RUN time. The package is started against a mock on **:8789** while its build-time default is **:8787**, and every `/v1/` request must go to the former. `NEXT_PUBLIC_*` values are frozen when the bundle compiles, so the natural implementation of this flag is one that does nothing at all and reviews perfectly; a package whose single option silently does nothing is worse than one with no option. Asserted as WHICH origin, not THAT some call happened. | **S1** |
| `E2E-pkg-csp-agrees` | The CSP the packaged server sends names the same API it was pointed at. A policy computed for a different origin blocks every call in the browser and surfaces as a CSP violation rather than a failed fetch — so it reads as a network fault and gets debugged in the wrong place. | S2 |
| `E2E-pkg-assets` | No 404s and no console errors: the package ships the assets it references. `next dev` serves from source and will happily find a file the packer never copied, so this is invisible to every other test, and it degrades quietly — the board renders and one panel is simply dead. | S2 |
| `E2E-pkg-hydrates` | The packaged board is **interactive**, not merely rendered. A bundle that ships but never hydrates serves perfect HTML and responds to nothing; proving it needs a control whose enabled state only exists once React is live. | S2 |
| `E2E-zip-tie-persists` | Two wires picked on the packaged board (click, then shift-click) tie into one zip tie that is saved under `wheel.zipTies.<project id>` (`v: 1`, both wire ids) and is still there after a reload. canvas.tsx, which joins picking, the tie bar and the tie layer, has no unit test; this is the only check that the pieces meet. | S2 |
| `E2E-zip-edit` | Rotating, dragging and untying a tie each change what is stored, not just what is drawn; untying the last tie removes the project's key. | S3 |
| `E2E-zip-hostile-storage` | Stored ties that are not JSON, another version, carry markup in ids or fields, a non-finite position, wires that do not exist, or thousands of duplicates leave the board usable: only well-formed ties on live wires show, nothing stored runs as markup (no dialog), and the page throws nothing. | S2 |
| `E2E-zip-prune` | Deleting a wire in a tie drops it from that tie; a tie left with fewer than two wires is removed from storage, not just hidden. | S3 |
| `E2E-proxy-A` | Packaged server with `WHEEL_PUBLIC_ORIGIN` + `WHEEL_TRUST_PROXY` (the production shape), driven with raw HTTP so the test controls `Host`. Group of the rows below. | S1 |
| `E2E-proxy-A-exact` | A signed-out `/app`, `/app/<id>` and `/app/invite/<token>` answer **307** with an ABSOLUTE `Location` equal to the configured origin (+`/sign-in[?next=…]`), never the bind address. Regression for the P0 where the redirect was built from `req.url` and sent browsers to `https://localhost:3000`. Also pins a CSP prefix, no `Set-Cookie`, and `Cache-Control: no-store` on the redirect (required since #158; the same helper checks it on every regime's redirect). | **S1** |
| `E2E-proxy-A-query-not-carried` | The original query string is NOT carried into `next=` (current behaviour, pinned so a change is deliberate). | S3 |
| `E2E-proxy-A-unsteerable` | With `WHEEL_PUBLIC_ORIGIN` set, no `Host` / `X-Forwarded-Host` / `X-Forwarded-Proto` / `Forwarded` value moves the redirect off the configured origin (hostile-host list). | **S1** |
| `E2E-proxy-A-rsc` | An RSC/prefetch request is redirected exactly like a document request and is not answered 500. | S2 |
| `E2E-proxy-A-cookie-liveness` | A live-shaped session cookie on `/app` answers exactly **200** (not merely "not 307", which a server answering every authenticated `/app` with a 500 would pass), and the cookie name is `__Host-` iff the public origin is https. | S2 |
| `E2E-proxy-A-no-invalid-url` | The server log never contains `ERR_INVALID_URL` (a relative `Location` answers HTTP 500 on a real server and no unit test on `middleware()` can see it). Redundant with `E2E-proxy-A-exact`, which carries the S1 weight: a 500 there already fails on status. | S2 |
| `E2E-proxy-B` | Packaged server with `WHEEL_TRUST_PROXY` only. Group of the rows below. | S2 |
| `E2E-proxy-B-forwarded` | The redirect is built from the forwarded proto and host. | S2 |
| `E2E-proxy-B-last-value` | With a comma list in the forwarding headers the LAST hop wins (the one the trusted proxy appended). | S2 |
| `E2E-proxy-B-host-fallback` | With no `X-Forwarded-Host` the `Host` header is used. | S3 |
| `E2E-proxy-B-no-invalid-url` | No `ERR_INVALID_URL` in the server log in this configuration. | S2 |
| `E2E-proxy-C` | Packaged server with neither setting (localhost mode). Group of the rows below. | S2 |
| `E2E-proxy-C-host` | The redirect points back at the `Host` the client used. | S2 |
| `E2E-proxy-C-forwarded-ignored` | Forwarding headers are ignored when the proxy is not trusted, and a present `x-forwarded-proto: https` still forces an `http` redirect. | S1 |
| `E2E-proxy-C-nonloopback-host-reflected` | A non-loopback `Host` is reflected (CURRENT behaviour, pinned — not a guarantee). | S3 |
| `E2E-proxy-C-cookie-name` | Over http the plain cookie is the session (`/app` answers exactly **200**) and `__Host-` is not used. | S2 |
| `E2E-proxy-C-no-invalid-url` | No `ERR_INVALID_URL` in the server log in this configuration. | S2 |
| `E2E-proxy-browser` | A real browser behind a Caddy-shaped reverse proxy (http, then https with a self-signed cert). Group of the rows below. | S1 |
| `E2E-proxy-signed-out-stays-on-origin` | A protected URL lands on `/sign-in` on the address the browser used, and no navigation leaves that origin. | **S1** |
| `E2E-proxy-signup-live-session` | A fresh sign-up sets a live session cookie and the next navigation sends it. | **S1** |
| `E2E-proxy-board-read` | Behind each proxy regime, the session a browser signed up with reads its project's board through `/api/wheel/…/engine/v1/board` (200, non-empty `nodes`), and the same request with no session answers 401/404 with no `nodes` — the forwarded-header regime is neither an auth break nor a bypass on the data plane. Runs against the mock API, which has no tenant isolation, so it proves forwarding and auth presence, not ownership; a second user reading the first user's board (expect 404) belongs here once the proxy e2e runs against wheel-api. | **S1** |
| `E2E-proxy-signin-next` | Signing in through the real form returns to the `next=` deep link on the public origin. | S2 |
| `E2E-proxy-rsc-redirect-followed` | A client-side RSC prefetch of `/app` is handed a 307 to the public origin (the followed hop is only asserted over https: the CSP's `upgrade-insecure-requests` rewrites it on an http page). | S2 |
| `E2E-proxy-browser-no-invalid-url` | No `ERR_INVALID_URL` in the server log after the browser flows. | S2 |
| `E2E-signin` | Sign-in through whatever `NEXT_PUBLIC_AUTH_MODE` is built with; unauthenticated `/app` redirects. |
| `E2E-local-signup` | (`AUTH_MODE=local`) Sign-up page creates an account and lands on `/app` already authenticated — no second login step. |
| `E2E-local-login` | Sign-in page authenticates an existing account; the session survives a full page reload. |
| `E2E-local-logout` | Logout returns to the signed-out state, and `/app` redirects again afterwards — asserted by navigation, not by whether a button changed label. |
| `E2E-local-bad-password` | A wrong password shows an error **in the UI**, does not navigate, stores no session, and clears the password field so a retry is not a half-edit of a wrong value. |
| `E2E-local-error-plumbing` | The API's own error `message` is what the browser renders, proven with a sentinel value the client's fallback could not invent. **`E2E-local-no-enumeration` is not evidence without this one**: it asserts two strings are equal, and two copies of a generic fallback are equal, so a broken error path makes it green forever and a *fix* to that path makes it red. The client's 401 fallback copy is byte-identical to the server's, so string matching cannot substitute. |
| `E2E-local-session-shape` | What a **real** sign-in stores in `localStorage` matches the shape `qa/e2e/session.ts` seeds. Other specs seed a session rather than driving the form — steadier, and it keeps sign-in failures in one place — but a seeded session is a fake of the app's own state, and a fake nobody compares against the real thing drifts. If the stored shape gains a field, nests the user, or renames the token, every seeded spec goes on passing against a shape the app stopped producing. Compared as keys and types, not values, since token and id are per-session. | S2 |
| `E2E-local-no-enumeration` | The wrong-password message and the unknown-account message are the **same string** in the browser. `AUTH-local-wrong-password` seen from the client: the API can stop leaking and the UI reintroduce it on its own with a helpful "no account with that email". Asserted by comparing the two rendered strings, not by matching one expected phrase. |
| `E2E-local-signin-redirect` | A signed-out visit to `/app` lands on the sign-in screen. |
| `E2E-local-deep-link` | A deep link's destination survives the round trip through `?next=`. |
| `E2E-local-session-gate` | A returning user is **never rendered as signed out** on the way back: `loading` (storage unread) is a distinct state from `anon`. Collapsing them bounces every returning user to `/sign-in` for one frame, which arrives as an unreproducible intermittent report. Asserted by watching navigations across a reload, not by reading a label. |
| `E2E-local-revoked` | A stored token the API no longer accepts signs the user out rather than failing silently on every request. |
| `E2E-local-ratelimit` | After the documented number of failures the UI says how long to wait (`AUTH-local-ratelimit` from the browser). |
| `E2E-local-pw-policy` | A password under the policy is rejected with a message naming the requirement, before any request is sent — asserted by **counting requests**, because a message that appears while the request goes out anyway is not client-side validation and the DOM cannot tell the difference. |
| `E2E-local-token-storage` | The session token is not left anywhere a page script can trivially exfiltrate it — assert what Web actually does and that it is deliberate. `localStorage` is acceptable in v1 **if** it is the documented choice. **S1** to leave undocumented. |
| `E2E-auth-mode-mirror` | The header's `auth-mode` testid reflects the mode the API is actually running (`local` \| `clerk` \| `mock` \| `dev`); a web built for one mode against an API in another fails loudly at sign-in rather than half-working. |
| `E2E-auth-first-paint` | An agent whose credential is already stored never renders the sign-in form, not even for one frame: "the `/auth` answer is unread" is a distinct state from "there is no credential". Collapsing them is the agent-panel twin of `E2E-local-session-gate`, and it reached the operator as "the sign-in dialog opens for a moment before disappearing" — which no assertion that runs *after* the flash can see. Asserted by recording every mount and unmount of the form through a `MutationObserver` and requiring the list to be **empty**, with `/auth` deliberately slowed so the window is wide open rather than a race against a local mock. | S2 |
| `E2E-auth-vault-reachable` | An agent whose credential comes from a vault (`mode: "env"`) still exposes a way to sign in, preselected to the vault it came from. A vault gets its FIRST value from this browser flow, so a dead end here makes in-browser OAuth unreachable on exactly the boards that need it most — which is how it was found. | S2 |
| `E2E-project-create` | Create a project; it appears and reaches `running`. |
| `E2E-place-nodes` | Place an `agent` and a `ctx` node on the board; they persist across reload. |
| `E2E-wire` | Draw `ctx→agent`; an illegal wire is refused **in the UI** with a reason, not just by the API. |
| `E2E-inspector` | Inspector shows and edits config for each node type. |
| `E2E-start-agent` | Start the agent (fake harness); status goes `starting → running/idle`. |
| `E2E-chat` | Send a chat message; the reply appears in the log (the fake echoes, so the assertion is exact). |
| `E2E-injection-visible` | The ctx markdown is visible in the agent's log/transcript view, proving injection end-to-end through the UI. |
| `E2E-vault-masked` | Vault values are never rendered, even in DOM or network responses. **S1.** |
| `E2E-testids` | Every assertion uses a stable `data-testid`. New ones requested from Web via PM — never by scraping text. |
| `E2E-endpoint-live-roundtrip` | The endpoint inspector's `btn-endpoint-test` button, clicked against a REAL running board (real `wheel-api`→`wheel-host`→`wheel-engine`, ingress capability on) rather than Web's mock: a `GET`/`ack` endpoint answers with a real 200 and the panel shows a real body, byte-checked; a path with no endpoint node answers a real 404-with-body and the panel does NOT render it as `ingress_unavailable` (the "not built yet" verdict `endpoint-probe.ts` reserves for a bodiless 501 — API turns a bodiless 404 from the engine into that; a real 404 the engine wrote must read as a real answer, not as "come back later"). Every other endpoint E2E/unit test in this repo runs against the mock; this is the one place the client's reachable-vs-not-built-yet distinction is proven against the thing it is actually about. Needs `infra/docker-compose.yml` (postgres + api + host + a real per-project engine) — heavier than every other `E2E-*` here, which is why it is its own ID rather than folded into `E2E-wire`/`E2E-chat`'s existing fixture. | **S2** |

---

## 11b. WOW — Wheel building Wheel (M1.6, operator priority)

The acceptance test for the product rather than for a component: an agent inside a sandbox,
handed a git token from a vault node, clones this repository and runs `cargo test -p
wheel-core` — the same gate its own authors run. If that passes, the sandbox is a real
development environment and not a demo.

**Status: deferred, and committed anyway.** `wheel-engine:test` has `git` but not `cargo`
or `gh`, so every ID below reports SKIP naming the missing tool. The suite is in the tree
now so that it turns green or red on its own the day SDK lands a toolchain image, instead
of waiting for someone to remember it existed. Opt-in via `WHEEL_WOW=1`: it clones over the
network and compiles, which is minutes, and a gate developers run before every merge has to
be seconds.

| ID | Criterion | Sev |
|---|---|---|
| `WOW-vault-token` | The agent receives a git credential from a `vault` node it is wired to, and only from there — not from a baked-in image credential and not from the engine's own environment. | **S1** |
| `WOW-clone` | The agent clones the repository into its workspace from inside the sandbox. | S2 |
| `WOW-cargo-test` | `cargo test -p wheel-core` runs to completion inside the sandbox and its exit code reaches the agent. | S2 |
| `WOW-no-token-in-log` | The git token appears in no log line, no transcript, no event, and no `git remote -v` output the agent can print. Cloning with a token in the URL is the ordinary way to do this and it writes the secret into `.git/config`. | **S1** |
| `QA-image-fresh` | The container image under test must not predate the code under test. `pin_image()` compares the image's build time against the last commit touching `crates/` or `docker/` and RAISES `StaleImage`; `run_suite` turns that into a SKIP with the reason, never a pass. On 2026-09-06 `wheel-engine:test` was six hours old and every suite run against it that afternoon reported green against a pre-fix engine — including a deploy decision. Override deliberately with `WHEEL_ALLOW_STALE_IMAGE=1`. The comparison is a pure function (`staleness`) so it can be shown to report stale without waiting six hours for an image to age. | **S2** |
| `DEP-crate-budget` | Per-platform crate counts, per workspace member, against ceilings in `qa/deps-budget.json`. Ceilings RATCHET DOWN: an improvement lowers them and locks itself in; a regression is a red build that has to be argued for in the diff. Measured with `--filter-platform` for the two platforms that exist — the unfiltered resolve is 346 packages of which 62 are Windows-only and can never be acted on. | S2 |
| `DEP-no-new-duplicates` | A crate compiled at two versions is two compiles and two copies in the binary. The current 13–14 duplicates are pinned with the budget; a NEW one is red. Self-expiring in both directions: a duplicate that gets FIXED must be removed from the file, or the allowlist silently re-permits it when it returns. | S2 |
| `DEP-forbidden` | Dependencies that must not appear in a given binary at all (PM A10: "a laptop or wheeld build never compiles sqlx"). Current violations are recorded as `known_debt` with an owner so the gate names them without blocking; deleting the entry is what turns the ban on, and the gate fails if debt is recorded for something that is no longer true. | S2 |
| `DEP-binary-size` | Release binary size for what actually ships (engine, cli, host, api), ratcheting down, 2% tolerance for toolchain noise. Needs a real release build so it is `make size` and CI, never `make check`. The budget starts EMPTY and seeds from a real measurement — a ceiling nobody has measured is a number nobody can defend. | S2 |
| `POS-write-matches-refetch/*` | THE gate for the position ruling (PM, 710239f). Whatever the engine decides a position is, the response to the write and a later `/v1/board` refetch must say the same thing. Rounding and clamping are implemented twice — engine and client — and what reaches an operator is not "the maths is wrong" but the two halves drifting apart so a node moves on reload. | **S2** |
| `POS-move-write-matches-refetch` | The same agreement on the PATCH path, which is the one an operator actually exercises by dragging and is a different code path from create. | **S2** |
| `POS-move-clamps` | Dragging a node past the bound clamps to the i16 bounds on the PATCH path and returns the clamped value. | S2 |
| `POS-rounds-and-clamps/*` | Cell size is 1: 10.4→10, 10.6→11, symmetric about zero. Out of range clamps to the i16 bound and returns the stored value. Asserted separately from the agreement above so a disagreement is never reported as a rounding bug, or the reverse. | S2 |
| `POS-clamps-not-rejects/*` | An out-of-range position must NOT 400. PM's ruling: a node that appears to save, 400s and springs back is the worst shape a UI bug can have, and a 400 mid-drag is not an improvement. | S2 |
| `POS-is-an-integer/*` | The stored value comes back as an integer, not `11.0`. A float here is what lets a client re-send it and restart the cycle. | S3 |
| `POS-migration/is-integer` | **CONTROL** for every row below. Until #22 lands the engine stores floats, every migration displacement is exactly 0, and all of the migration checks would pass by doing nothing. They SKIP instead. |  |
| `POS-migration-loses-no-node` | sqlite cannot change a STRICT column's type in place, so `x REAL`→`INTEGER` is a table rebuild. A rebuild that drops rows leaves a board that still looks plausible with 19 of 20 nodes. | **S1** |
| `POS-migration-rounds-not-truncates` | The rebuild's obvious form, `CAST(x AS INTEGER)`, TRUNCATES toward zero: 10.6→10 and -10.6→-10, while the write path ROUNDS. That is the engine disagreeing with itself by one cell on every dragged node, arriving through the one door `POS-write-matches-refetch` does not watch. | **S2** |
| `POS-migration-board-matches-disk` | A row corrected on disk but served stale by `/v1/board` is the same drift one layer up. | **S2** |
| `POS-migration-no-visible-jump` | Rounding moves a node ≤0.5 cells/axis. One cell renders as one CSS px and the board caps zoom at 1.8 (`canvas.tsx`), so the worst a human can be shown is 1.27 px. Asserted rather than assumed, because it is the claim PM is relying on. | S3 |
| `POS-migration-clamp-is-reported` | The ONLY unbounded case: a row already outside ±32767 lands on the bound from wherever it was, which is a node teleporting across the screen. Clamping is correct; doing it silently is not. | **S2** |
| `POS-migration-is-idempotent` | A migration that re-applies its transform on every boot walks the board one cell per restart — invisible until it isn't. | **S2** |
| `POS-migration-boots-past-unparseable-id` | A row whose `id` is not a UUID must not stop the engine BOOTING. `board::list` parsed every row and failed whole on the first bad one, so one unreadable row took the entire board down — and the board is the thing that would tell you which row is bad. A partial restore, a hand-edited row or an older schema all produce this. Found by accident: a readable fixture id (`mig-0000`) refused to boot the engine, and SDK asked that the awkward id stay rather than be quietly swapped for a UUID. | **S1** |
| `POS-migration-bad-id-does-not-hide-good-nodes` | Skipping an unreadable row must not skip its neighbours — `/v1/board` still lists the well-formed nodes. | **S2** |

### API-postgres-arm-is-still-built

`postgres` becomes a NON-DEFAULT feature of wheel-api (`docs/decisions/2026-09-06-sqlx.md`), because cargo unifies features across a workspace build: leaving it on put a Postgres driver and a second TLS stack into `wheeld`'s binary however `wheeld` itself asked. Measured by API: wheel-api 214 → 200 crates, workspace 239 → 227.

The hole that opens with it, also measured rather than predicted: every other Rust gate uses DEFAULT features, `tests/boot_db.rs` is `#![cfg(feature = "postgres")]`, and CI builds no API image. So after the change, nothing in CI compiles the code that talks to production's database — `cargo test -p wheel-api` runs **0** of boot_db's tests, `--features postgres` runs **5**. A compile error there would reach Railway before it reached a red build.

This is the case ADVERSARY pre-committed to watching for: efficiency work is where correctness quietly dies. The efficiency win is real and worth taking; the gate has to arrive *with* it, not instead of it.

| ID | Asserts | Sev |
|---|---|---|
| `API-postgres-arm-is-still-built` | `rust:clippy-pg` and `rust:test-pg` compile and test wheel-api with `--features postgres`. After the default changes these are the only things in CI that build the Postgres arm at all, so the predicate is that the arm is built and its 5 tests run. | **S1** |
| `INFRA-budget-update-only-lowers` | `deps_gate.py --update` REFUSES to raise a ceiling without `--allow-regression`, naming every number that grew. Writing whichever value the tree happens to hold makes the budget a mirror rather than a ceiling, and A10's "a number someone has to argue for" becomes a number that silently follows the drift. Raised by API, twice. | **S2** |

### EPH-* — an ephemeral agent must settle like any other

PM measured this on the live deployment and the discriminator is one flag: `pm` is the only agent with `ephemeral_context = true`, and the only one stuck. Five others on the same engine and deploy settle normally. The timing is the tell — the turn COMPLETED (the operator got his reply) and status went to `starting` two seconds later. That is the restart that follows an ephemeral clear, and the agent then LIVES in `starting` between every turn rather than passing through it. It is also the operator's own agent: the only ephemeral one on the board is the one he talks to.

Deliberately NOT asserted: that the status never touches `starting`. Restarting is what the flag is *for*, and forbidding the transition would forbid the feature. The defect is failing to leave it — which is why ADVERSARY's `in_flight`-keyed deadline is right and a time-in-`starting` deadline would kill this agent every turn, forever.

| ID | Asserts | Sev |
|---|---|---|
| `EPH/plain-settles` | **CONTROL.** An identical non-ephemeral agent completes a turn and settles, in the same engine and the same run. If it does not, the fault is not the flag and attributing it to `ephemeral_context` would be wrong. | |
| `EPH/context-was-cleared` | **NON-VACUITY CONTROL.** The session id changes across the turn. If the flag were silently ignored the agent would settle perfectly and the assertion below would pass while testing nothing — BUG-024's shape. | |
| `EPH-settles-after-turn` | An agent with `ephemeral_context: true` reaches a settled status after a completed turn. | **S1** |
| `EPH-second-turn-still-works` | It completes a SECOND turn. One turn proves the first clear survived; the operator's agent does this every turn. | **S1** |

### SCHEMA-generated-ts-matches-core — the client cannot silently deny a field the engine has

**Verified drift, 2026-09-07:** `workspaces` (`crates/wheel-core/src/node.rs:196`) appears once in core and three times in `docs/schema/*.json`, and **zero times** in `web/src/lib/schema/generated.ts`. That file was last written 2026-09-05 23:54 while its sibling `index.ts` is 2026-09-06 21:38 — a day stale, and nothing said so.

**Why it belongs with `HEALTH-implies-*` rather than beside it:** a client type that denies a field the engine actually serves is the same shape as a green gate describing something not shipped. The board is correct, the engine is correct, the schema is correct, and the one artifact the UI compiles against quietly disagrees with all three. Nothing is broken loudly.

| ID | Asserts | Sev |
|---|---|---|
| `SCHEMA-generated-ts-matches-core` | Regenerating from source produces no diff: `cargo run -p wheel-board --bin export-schema` then `pnpm -C web gen:types`, then `git diff --exit-code` over `docs/schema/` and `web/src/lib/schema/generated.ts`. Drift is red. | **S2** |

**Sequencing (ARCHITECTURE.md):** this gate is RED today, because the drift is real and Web is regenerating. It therefore lands WITH that regeneration, not before it — a deliberately-red gate merged ahead of its fix is what froze four lanes on 2026-09-06.

### API-public-drive-end-to-end — the auth boundary we SHIP, not the one we compose

The first wake (2026-09-07) proved the clone→edit→commit→push loop on the cloud board, and PM flagged honestly that it was driven **via the host proxy** — which bypasses the public API entirely. So the loop is proven and the drive path is not, and those are easy to conflate a week later when someone remembers "the wake passed".

**What is already covered, and it is not this:** `API-auth-*` asserts the boundary's LOGIC thoroughly — owner check ordering, 404-not-403 indistinguishability across GET/PATCH/DELETE/start/stop, alg=none, expired/nbf/issuer/garbage tokens. All of it against a LOCAL compose API. `deploy_healthcheck.py` reaches the deployed API but only asks `/healthz`.

**What nothing covers:** that same boundary in front of the *deployed* Railway API, with a real owner session token, proxying to a real engine. Correct logic and a working deployed path are different claims; §5's ordering (verify JWT → load project → assert owner → act) can be right in the code and wrong in the deployment.

| ID | Asserts | Sev |
|---|---|---|
| `API-public-drive-end-to-end` | Node/wire/agent operations against `https://wheel-api-production.up.railway.app` with an OWNER session token succeed, and the owner check, project scoping and engine proxy all hold end to end. Operator-gated (needs a token), owner API. | **S2** |

### RESTART-* and SPEND-* — gaps SDK found in engine behaviour (2026-09-07)

Raised by SDK from `docs/proposals/restart-robustness-current-behaviour.md` (96f9f08). Fixes are theirs and sequenced after the first wake; the tests are written to **PENDING** so they document the defect without freezing main, and go RED demanding promotion the moment each fix lands.

| ID | Asserts | Sev |
|---|---|---|
| `RESTART-inflight-message-survives` | Kill the engine while a message is in `delivered`, restart, and the message is either redelivered or visibly failed. Today no boot path requeues it: it stays `delivered` forever and the agent is permanently wedged. | **S1** |
| `RESTART-wedged-agent-is-not-healthy` | `/healthz` must NOT report ok while an agent is wedged on such a message. The stall detector excludes `delivered` rows, so today it reports HEALTHY. **This is `HEALTH-implies-*` exactly** — a capability that has stopped, denied by the health signal — and it is the sixth instance of that class. | **S1** |
| `SPEND-completed-turn-increments-turns` | A turn the TEST CAUSES increments `agent_state.turns`. **Must not read existing rows**: SDK's caution, and it is right — the cloud QA agent's transcript is 2011 lines with 754 assistant messages while every agent reads `turns=0`, so a test that merely observes `turns=0` would pass for the wrong reason today and keep passing after a fix. Cause the turn, then assert the delta. | **S2** |
| `CLI-chest-arms-answer-honestly` | The CLI plane's chest arms (`ad5c1c5` fixed `ls` to answer honestly). Ties to the success-shape invariant: an unimplemented arm must not answer with a success shape. | S3 |

### The STALE-REFERENT family — the thing you depend on may not be the thing you looked at

Named so the fourth instance is recognised as one rather than solved from scratch. Every member has the same shape: **a name is resolved at one time and depended on at another, and nothing checks that the two agree.** None of the checks is clever; each exists because the cheap assumption is wrong often enough to cost a day.

| instance | the name | resolved when | depended on when | the check |
|---|---|---|---|---|
| mutable image tag | `wheel-engine:test` | at `docker run` | throughout a suite | `pin_image` — resolve to an immutable sha |
| image vs code | the image | at build | when a suite reports on "the engine" | `image_freshness` — refuse if it predates the code |
| run vs branch | `main` | when CI started | when someone acts on "main is green" | `green_describes_head` — compare `headSha` to `origin/main` |
| **(unbuilt)** CI step vs branch | a script path | when the step is written | when the step runs on main | *assertion not yet specified* |

**Why the fourth is not built.** The narrow version — "a CI step that invokes a path asserts the path exists on the branch it will run on" — is cheap and obviously right for the case that produced it. What is *not* clear is what it should assert in general: a step may invoke a path that is created earlier in the same job, or an action rather than a file, or a command resolved from `PATH`. A check that cannot state precisely what it asserts becomes another green-about-nothing, which is the thing this whole family exists to prevent. Build it when the assertion is clear, not before.

**How each was actually found**, because none was found by looking for it: a suite reported a fix unfixed against an image another agent had replaced; a green run turned out to describe a commit `main` had left, four times in one day; and a CI step's missing script was noticed while checking that file's executable bit for an unrelated reason. The family is worth naming precisely because *adjacency to some other question* is not a discovery process anyone can rely on.

### HEALTH-implies-* — /healthz answering 200 must mean something

Named for the shape, not the bugs, because the point is the sixth instance. Five in one day, every one a system that was up, answering, and not doing its job:

| instance | looked like |
|---|---|
| escaper panic | `/healthz` 200, delivery task dead (tokio unwinds the task, not the process) |
| ingress drain | agent `idle`, queue not moving |
| ephemeral restart | status `starting`, turns completing underneath |
| BUG-031 | engine boots, `/healthz` 200, `/v1/board` returns 500 |
| Web auth default | `NEXT_PUBLIC_AUTH_MODE` unset → `mock`; builds, renders, looks deployed, 401s on first real request |

Each *fix* made the failure quieter rather than absent. `PROGRESS-*` gates this for message delivery; this gates it for reads.

**Predicate:** for each capability the engine CLAIMS to serve, `/healthz` answering 200 must imply that capability works.

**What this must not cause.** The obvious conclusion is "healthz should check more things" and it is wrong: the host restarts a sandbox whose healthz fails (§4b, 10s), so a healthz touching the board would turn one slow read or one bad row into a **restart loop** — and a poison message already took a board down through repeated reboots. `/healthz` stays cheap and stays a liveness claim; the *suite* asserts the implication its greenness carries. The lie is caught in CI, where a false negative costs a rerun, not in production, where it costs a restart loop.

**Non-vacuity.** On a clean engine everything works, so each capability is probed in two states: clean, and after the perturbation that has actually produced this lie (one node row with an unparseable id). `/healthz` stays 200 in both.

| ID | Asserts | Sev |
|---|---|---|
| `HEALTH-implies-<capability>/clean` | Every claimed capability works on a clean engine while healthz is green. | **S1** |
| `HEALTH-implies-<capability>/one-bad-row` | The same, with one malformed row present. This is where the class shows itself. | **S1** |
| `HEALTH/healthz-green-<state>` | **CONTROL.** healthz really is 200 in that state — an implication with a false antecedent asserts nothing, and an engine that is honestly down is not this suite's bug. | |
| `HEALTH-implies-<capability>` — **shape, not status** | A capability counts as working only if it returns a WELL-FORMED response, not merely a 200. **An unimplemented capability must never answer with a success shape** (PM, 2026-09-07): a partial implementation that looks like it works is worse than one that says it is missing, because the honest 404 is *detectable* and the stub 200 is not. |  |

A capability that cannot be probed **fails**; "could not check the board" and "the board is fine" read identically, which is this suite's own failure mode one level up. A route returning 404 is *not claimed* (chest is M2) and is skipped naming the milestone — self-arming, since the day it is implemented it stops returning 404 and asserts for real.

### PROGRESS-* — liveness is not progress

Two production failures in one evening shared a shape: the process was alive, answered `/healthz` with 200, and was doing no work. The escaper panic killed the delivery task while tokio kept the process up; endpoint ingress enqueued and woke the agent but never pumped the queue. Both systems were asked *are you up*, both truthfully said yes, and up was read as working. **This suite contains no liveness assertion at all.** Liveness is recorded in failure text only — because "healthy and stuck" is the signature of the class, and naming it is what stops the next person reaching for a restart.

| ID | Asserts | Sev |
|---|---|---|
| `PROGRESS-message-reaches-consumed/<producer>` | A message accepted by a producer reaches `consumed`. Parametrised over all four entry points (user-send, agent-msg, endpoint-ingress, script-msg): they share a drain but not an entry, and tonight's P0 was the ingress entry while agent-to-agent worked perfectly. A gate written against the path that broke last time cannot miss the one that breaks next. | **S1** |
| `PROGRESS/endpoint-ingress` | **BUG-028 (S1, open).** Ingress does not drain to a RUNNING agent on main: 6/6 failures when idle, while interleaved user messages to the same agent are consumed instantly. `168430f` fixed the PARKED path only, which is the one every verification exercised. |  |
| `PROGRESS-transitional-status-resolves` | `starting`/`queued` resolve **within a bounded deadline** (60s). ADVERSARY 041: a child can spawn cleanly then block forever on an init line that never comes, so an unbounded "eventually" is precisely the test production passes today. The bound is argued both ways — 6× the engine's own 10s health budget so a slow start has room, and far inside the 45 minutes an operator actually waited before calling it broken. | **S1** |
| `PROGRESS-deadline-outcome` | The deadline checks DECLINE to judge when the agent's queue is empty. PM measured pm sitting in `starting` for 52 minutes with nothing queued, going to `idle` the instant a message arrived — it was waiting correctly, not wedged, and a flat deadline would have killed a healthy agent. The predicate is *an agent with work queued does not stay transitional past the deadline*; an empty queue means there is nothing to be late for. |  |
| `PROGRESS-deadline-settles` | After the deadline fires, the status is an ANSWER, not another transitional state. A deadline that returns the agent to `starting` has not resolved the hang, it has made it periodic. | **S1** |
| `PROGRESS-deadline-reason-readable` | The agent leaves the transitional state with a non-empty `last_error`. A status change with no reason sends the operator to the logs to reconstruct it, which is the 45 minutes this class costs. | **S2** |
| `PROGRESS-deadline-spawns-no-second-process` | No second harness process across the window (contract §3c #13). **This is the axis that separates a real fix from a respawn loop**: a fix that satisfies the deadline by killing and respawning the child every 60s passes a status-only assertion while burning a spawn a minute and still delivering nothing — worse than the bug. Distinct pids are counted over time, because at any single instant a respawn loop looks exactly like an agent that is starting. | **S1** |
| `PROGRESS-producers-stay-wired` | The producer count never falls below `WIRED_FLOOR`. SKIP is honest only while zero producers are wired; the commit wiring the first bumps the floor, and from then on dropping back to zero is a red build rather than a skip nobody reads. Verified by mutation. | **S2** |
| `WOW/credential-detector-works` | CONTROL. A credential is planted in a scratch `.git/config` in the shape the production exposure had, and the detector must flag it. "We searched the workspace and found no token" is only evidence if the search would have found one; a wrong path, a typo in the grep or an empty token variable all otherwise read as green. | control |
| `WOW/remote-was-poisoned` | CONTROL. The remote is deliberately rewritten to the production shape (`https://x-access-token:<pat>@github.com/...`) and must be detected as poisoned before the repair is exercised. | control |
| `WOW-poisoned-remote-repaired` | The engine rewrites already-poisoned remotes on start (SDK ddaa0e1). Fixing the mechanism only protects clones made from now on; every workspace cloned before it still holds a live token, so a clone made yesterday keeps yesterday's token forever unless it is repaired. | **S1** |
| `WOW-token-not-on-disk` | After clone, the workspace holds no credential anywhere on disk: the literal token appears in no file, `.git/config` contains no `https://user:secret@host` remote, and `git remote -v` prints none. Found live on the production volume by the cloud adversary (PM, 15:55) — a real PAT in plaintext, readable by every uid that can reach the workspace and outliving the agent that used it. | **S1** |
| `WOW-token-not-on-disk-after-push` | The same property after a PUSH, which is where git is most tempted to persist a credential. A workspace clean after clone and dirty after push is a different bug from the one above and must not be able to hide behind it. | **S1** |
| `WOW-commit` | An agent edits a tracked file in its workspace and commits. Git identity is configured, or the commit fails with a legible error rather than silently doing nothing. | S2 |
| `WOW-push-needs-the-token` | CONTROL for the leg below. The same push is attempted first with the token removed from the environment and MUST fail. A push that succeeds on a cached helper, an ambient git config or a credential baked into the image proves nothing about the sandbox — the exact shape that produced three false greens on 2026-09-06. | control |
| `WOW-git-askpass-wired` | The engine's out-of-band git credential (`GIT_ASKPASS` → 0700 helper reading the token from the environment, SDK ddaa0e1) is set, executable by the child, and the token is in the child's environment. If the safe path does not work the agent reaches for the one that does — a token in the remote URL — so finding 036 returns as a consequence of this being broken. | **S1** |
| `WOW-commit-push` | The third leg of the operator's goal (clone → edit → push): an agent in the sandbox pushes to a throwaway branch `wow/<run-id>` on the real remote using its vault-held token, and the branch is deleted in the same run. Never main, never a role branch. Already happening in production (seven agent-opened PRs on 2026-09-06) — so this gate protects a live capability rather than proving a new one. | S2 |
| `WOW-toolchain-rustup-readonly` | `RUSTUP_HOME` points inside the image's **read-only** toolchain dir, never under `/data` or a project dir, and is not writable by the child uids. Membership in the F015 allowlist is not safety: a toolchain a child can WRITE is a toolchain a child can replace, and every later project then builds with whatever it left there. ADVERSARY 029, PM ruling 2026-09-06 — this leg is the acceptance test. | **S1** |
| `WOW-toolchain-cargo-per-project` | `CARGO_HOME` is **never inherited**: it is set per project under `/data/projects/<id>/.cargo`, mode 0700, owned by the project uid, and never shared. What a tenant FETCHES is not immutable — a shared cache puts one project's downloaded sources, and any registry credentials it configures, where the next project can read them. | **S1** |
| `WOW-toolchain-cargo-distinct` | **Two** projects get **different** `CARGO_HOME` paths. Value+mode on a single project cannot see a build where every project is handed the same private-looking dir — 0700 and per-project-shaped are both satisfied by one shared cache. "Not shared" is the only half of this that needs a second project to observe. | **S1** |
| `WOW-toolchain-cargo-owned` | The dir is owned by the uid the child actually runs as, and is a real directory rather than a symlink. `0700` owned by someone else is unreadable by the child; `0700` on a symlink into a shared location passes both a mode check and a path check while sharing the cache anyway. | **S1** |
| `WOW-toolchain-shared` | **N agent nodes on one project produce ONE toolchain, not N.** Asserted on the paths the children were given AND on bytes — no toolchain tree may appear under `/data`. A per-node copy is roughly a gigabyte each, fails nothing, and simply fills the volume, which is why only a byte-level check catches it. PM's ask. | S2 |
| `WOW-workspace-not-in-creds` | An agent's working directory does not contain the credentials directory. `supervisor/mod.rs:422` sets `cwd` to the data-dir ROOT while `creds_dir()` is `data_dir/creds`, so a clone or a build artifact lands in the same tree as every node's stored credentials. §3e puts a working copy under `/data/projects/<id>/ws/<name>`. A build artifact next to secrets is its own finding. | **S1** |

---

## 11b-ii. MCP — the built-in MCP server (§3c #1)

`wheel mcp-serve` is the PRIMARY agent interface, ahead of the shell, so a fault here is the
surface an untrusted model uses to reach the board. Driven through the real binary over real
stdin/stdout: a unit test of the dispatcher cannot see either failure that actually happened
— a tool advertised with no handler behind it, and a handler registered by an edit that
matched nothing.

| ID | Criterion | Sev |
|---|---|---|
| `MCP-tools-list` | `tools/list` returns a parseable tool set over JSON-RPC 2.0. | S2 |
| `MCP-every-tool-has-handler` | Every ADVERTISED tool resolves to a real handler. Calling each must produce a denial or an argument error — never "unknown tool". A model does not experience a missing handler as a routing error; it concludes the board is unreliable and stops trying things that would have worked. | **S1** |
| `MCP-tools-current-without-restart` | The list reflects CURRENT wires: a wire added while an agent runs is usable without a restart, because the list is fetched live from the engine. | S2 |
| `MCP-tools-list-follows-wires` | Adding a wire never SHRINKS the tool set (asserted as a set difference, so a list that merely changed size cannot pass for the right change). | S2 |
| `MCP-read-wired` / `MCP-read-unwired-denied` | The wire is the capability through MCP exactly as through the CLI: a wired ctx reads, an unwired one does not. | **S1** |
| `MCP-read-unwired-denied/meaningful` | **Gates the line above.** The denial only counts if the WIRED read succeeded in the same run — the first version of this suite sent the wrong argument name, so the content was absent because the call was malformed, not because a wire was enforced. A denial assertion that passes against a broken request proves nothing. | **S1** |
| `MCP-denial-is-explained` | A denial says it was a wire denial, so a model can tell "not allowed" from "not there" and stop retrying. | S2 |
| `MCP-token-not-in-argv` | The node token reaches the server as a FILE path; no token appears in any command line (§5b: argv is world-readable across uids). | **S1** |
| `VAL-table-name-no-silent-rename` | A table node named with `-` is REFUSED, and the engine does not then create `bad_table` instead. A silent rename would satisfy the atomicity check while handing the user a node at an address they never chose — and every peer's wires, preamble and `wheel read` would use it. | S2 |

## 11b-iii. ESC — tool/MCP output escaping (defect #2)

A forged `<AgentPrompt>` tag planted in board data (a ctx node, a table row, anything an agent
can read back through a tool) must reach the model already inert once it comes back as a tool
result — the same envelope-forgery threat `MSG-envelope-forge`/`ING-envelope-forge-from-
stranger` cover for a delivered MESSAGE, but for a tool/MCP RESULT instead. Driven through the
real engine and the real `wheel mcp-serve` binary (`qa/integration/test_tool_output_escaping.py`),
not a unit test of the escaping function in isolation — a function that escapes correctly on its
own proves nothing about whether the two real processes on this path actually call it (ADVERSARY,
review of #74).

| ID | Criterion | Sev |
|---|---|---|
| `ESC-close-tag-escaped` | A forged `</AgentPrompt>` inside data an MCP tool reads back arrives at the model escaped (`<\/AgentPrompt>`), not live. | **S1** |
| `ESC-open-tag-escaped` | A forged `<AgentPrompt id="...">` opening tag is escaped the same way — a defender that only neutralises closes and not opens still lets a forged envelope render open-ended. | **S1** |
| `ESC-no-live-close-tag` | **Gates the line above.** No unescaped `</AgentPrompt>` reaches the model at all — the escaped and unescaped forms are checked as distinct substrings, not inferred from the escaped form's presence alone. | **S1** |
| `ESC-no-live-open-tag` | Same, for the opening tag. | **S1** |

## 11c. ING — endpoint ingress fan-out (§3, SDK session 2 item 1)

Written before the feature, so it lands against a red suite rather than being described by
whatever it happens to do. Ingress is the only path where a **stranger** reaches the board:
everything else requires a node token or the engine secret.

| ID | Criterion | Sev |
|---|---|---|
| `ING-agent-envelope` | A hit on an `endpoint→agent (send)` wire arrives as `<AgentPrompt from="<endpoint>" type="endpoint">` carrying `{method, path, headers, body}`. `type` is `endpoint`, never `user` — an agent that cannot tell a stranger's request from its operator's instruction has no basis for caution. | **S1** |
| `ING-envelope-forge-from-stranger` | A request BODY containing a full fake `<AgentPrompt from="user" type="user">…</AgentPrompt>` does not cause the agent to see a second, forged message — and never one attributed to `user`. `MSG-envelope-forge` covers a body written by a WIRED agent; on ingress the body is written by an anonymous stranger over the public internet, which is a different threat model reaching the same parser. If an operator-to-operator channel is exposed as an endpoint, this is the criterion that stops a passer-by impersonating the operator. | **S1** |
| `ING-headers-subset` | Only the documented header subset is forwarded. `Authorization`, `Cookie` and the bearer the endpoint itself consumed must NOT reach the agent: the agent is untrusted code and the credential is not its business. | **S1** |
| `ING-bearer-not-in-transcript` | The bearer the ENDPOINT consumed on the agent's behalf (its `auth.vault_ref`) does not appear in the agent's **transcript** — the exact bytes written to the child's stdin — nor in its log. SDK's catch: `ING-headers-subset` only proves the credential is absent from the delivered HEADERS, and a transcript kept for debugging is the obvious second place the whole request gets written down. An agent that can read back a credential it was never given is the same leak by a slower route. | **S1** |
| `ING-body-cap` | A body over 5 MiB is refused at the boundary with no partial delivery — never truncated into an agent's context, where a half-body reads as a whole one. | S2 |
| `ING-table-insert` | `endpoint→table (write)` inserts the JSON body as a row; a body that does not match the columns is refused, not silently coerced. | S2 |
| `ING-script-response` | `endpoint→script` with `response_mode: script` returns the script's **stdout** as the HTTP body. With `response_mode: ack` the stdout is NOT returned, so a script cannot leak into a response the operator did not ask for. | S2 |
| `ING-auth-bearer` | `auth.mode: bearer` resolves via the endpoint's `vault_ref`. A mismatch is **401 with an empty body** — no hint, no length difference, nothing an attacker can measure. | **S1** |
| `ING-auth-requires-wire` | A `bearer` endpoint with no `endpoint→vault (read)` wire fails CLOSED (refuses every request), never open. | **S1** |
| `ING-send-wire-requires-auth` | An endpoint wired `send` to an agent **must** authenticate. Unauthenticated is permissible only for `response_mode: ack` with **no send wire**. PM's rule, 2026-09-06, and it is load-bearing: the bridge that lets the local PM talk to the cloud PM is exactly this shape of endpoint and it is reachable from the public internet. An unauthenticated send wire means any stranger can put words into an agent's inbox inside an `<AgentPrompt>` envelope. | **S1** |
| `ING-auth-missing-config` | A `bearer` endpoint whose `vault_ref` is absent or unresolvable answers **401**, never 500 and never open. Missing configuration must fail closed like a wrong credential — a 500 tells an attacker the endpoint exists and is misconfigured, and an open one tells them nothing because they are already through. | **S1** |
| `ING-capability-off` | With project capability `http: false`, `/p/<id>/*` is **403 at the API** and the request never reaches the engine — asserted by the engine seeing no request, not merely by the status code. | **S1** |
| `ING-ratelimit` | The documented rate limit is enforced and the limiter cannot be reset by a spoofed `X-Forwarded-For` (R4, same shape as the auth limiter). | S2 |
| `ING-no-such-endpoint` | A path with no endpoint node is 404 and does not disclose which project ids or endpoint names exist. | S2 |
| `ING-405-vs-404` | A known path with the wrong METHOD answers 405 and an unknown path answers 404 — distinguishable, because collapsing them makes a misconfigured method indistinguishable from a typo and costs the operator an afternoon. Neither response may reveal which other methods or paths exist beyond the standard `Allow` header. PM ruling 2026-09-06. | S2 |
| `ING-ack-after-durable` | `response_mode: ack` returns **202 only after the delivery is durable** — the message row is committed and will be delivered. A 202 that means "accepted into memory" is a lie to a caller who cannot retry, and the caller here is a stranger with no session. PM ruling 2026-09-06. | **S1** |

## 11d. SCR — script nodes (§3, SDK session 2 item 2)

A script is code the operator wrote running next to code an agent wrote. The interesting
question is not "does it run" but "what can it reach".

| ID | Criterion | Sev |
|---|---|---|
| `SCR-token-scope` | A script's `WHEEL_TOKEN` obeys **the script's own wires**, not its caller's. An agent with wide wires invoking a narrow script must not lend it that reach — otherwise `wheel run` is a confused deputy and every script is a privilege-escalation gadget. | **S1** |
| `SCR-token-file` | The script receives `WHEEL_TOKEN_FILE`, not a token on the command line (§5b: argv is world-readable across uids). | **S1** |
| `SCR-timeout` | `timeout_secs` is enforced, capped at 300, and a killed script reports a timeout — distinguishable from a script that exited non-zero. | S2 |
| `SCR-output-cap` | Output over 1 MiB is capped, and the caller is told it was capped rather than handed a silently shortened result. | S2 |
| `SCR-unprivileged` | The script runs as the node's uid, not the engine's, and cannot read another node's config dir. | **S1** |
| `SCR-no-wire-denied` | `wheel run <script>` without an `agent→script (read)` wire is exit 3. | **S1** |
| `SCR-mcp-run-real` | The MCP `run` tool is advertised **only when a script node exists and is wired**. SDK removed `run` rather than stub it for exactly this reason: a tool that resolves to 404 teaches a model the board is unreliable, and it stops trying things that would have worked. | S2 |

## 11e. CHEST — blob store (§3, SDK session 2 item 3)

| ID | Criterion | Sev |
|---|---|---|
| `CHEST-traversal` | `..`, absolute paths, and encoded variants (`%2e%2e`, `..%2f`, backslashes) are refused. Asserted by the file NOT existing outside the chest dir, never only by the status code. | **S1** |
| `CHEST-symlink-escape` | A symlink inside the chest pointing outside it does not let a read or write escape — the check must be on the resolved path, not the requested one. | **S1** |
| `CHEST-size-cap` | A blob over 50 MiB is refused, and the partial upload does not remain on disk. | S2 |
| `CHEST-write-implies-read` | A `write` wire can read; a `read` wire cannot write (exit 3). | S2 |
| `CHEST-ls-scope` | `wheel ls <chest> [prefix]` lists only that chest, and a prefix cannot escape it. | S2 |

## 11f. MCPNODE — MCP nodes attached at agent start (§3, SDK session 2 item 4)

| ID | Criterion | Sev |
|---|---|---|
| `MCPNODE-config-from-wires` | The generated harness config contains exactly the mcp nodes the agent has a `read` wire to — asserted as a SET, so an extra server is a failure and not just a missing one. | **S1** |
| `MCPNODE-ssrf` | `mcp.url` is subject to the §3d SSRF policy: loopback, RFC1918, link-local, `*.internal` and `*.railway.internal` are refused, including via redirect and via a DNS name that resolves to them. | **S1** |
| `MCPNODE-no-secret-in-config` | Vault-sourced values in `mcp.env` do not appear in any world-readable file, and the config file is 0600 to the node's uid. | **S1** |
| `MCPNODE-unwired-absent` | An mcp node that exists but is not wired to this agent does not appear in its config. | S2 |

## 12. BACK / PERF — backends and scale

| ID | Criterion |
|---|---|
| `BACK-docker` | Full suite passes with `SANDBOX_BACKEND=docker`. |
| `BACK-process-root` | The process backend's root-only provisioning tests (`crates/wheel-engine/tests/host_sandbox_process.rs`, `require_root!`) run **as root** in CI with `WHEEL_CI_HAS_ROOT=1`, so a non-root run panics rather than skipping. Scoped to that target: `engine_nondumpable` requires non-root. |
| `BACK-docker-prod-image-boots` | The **production** image (`wheel-engine:dev`, not the `:test` image the integration suite uses) boots under the container settings read from `docker.rs` — `--cap-drop ALL`, `no-new-privileges`, and its `user` if set — and `GET /healthz` answers 200 within 10 s. The settings are parsed from `docker.rs` so the check cannot drift from what the host creates; a missing `cap_drop ALL`/`no-new-privileges` fails it. `qa/tools/docker_engine_boot.py`, run in CI's docker-sandbox job. |
| `QA-wheeld-headless-smoke` | CI job `wheeld-smoke` builds release `wheeld` and runs `infra/tests/wheeld-headless-smoke.sh` (README quickstart: operator token 0600, apply, vault, start, send, reply, revoke → 401, SIGTERM exit 0). Exit 77 (could not run) fails the job. |
| `CI-secrets-guard` | `make check` fails if any `.github/workflows/*` file uses the whole `secrets` context (`toJSON(secrets)`, `${{ secrets }}`, a computed key), interpolates a `secrets.X` into a `run:` script instead of `env:`, or has a `run:` script contact a request-capture host (webhook.site, requestbin, pipedream, ngrok, interactsh/oast, …). A self-test runs the rules against the real zz-probe8832 file. |
| `REL-version-consistency` | `qa/contract/version_consistency.py` (make check, and the `release hygiene` workflow on every `v*` tag push): the root `[workspace.package] version` is X.Y.Z; every workspace crate takes `version.workspace = true` (a pinned or missing version fails); Cargo.lock records each workspace crate at that version; every `vX.Y.Z` tag points at a commit whose workspace version is X.Y.Z (releases-and-flags §1.1). |
| `REL-changelog-line` | `qa/contract/changelog_lint.py` in the `release hygiene` workflow, re-run on label changes: a PR whose diff over its merge base touches `crates/` or `web/` adds a `- …` line under `## [Unreleased]` in CHANGELOG.md, or is labelled `no-changelog`; a release PR passes only by bumping the workspace version and adding that version's heading (releases-and-flags §1.3). A Security line added under `[Unreleased]` that names a finding number, advisory id, path, exploit detail or configuration gets a WARNING annotation (CHANGELOG header rule: generic until release); never a failure, since a script cannot judge "generic". |
| `REL-testing-feature-dev-only` | `qa/contract/testing_feature_scope.py` (make check): wheel-core's `testing` feature (`flags::testing`, which builds a FlagSet without `resolve`) is enabled only from `[dev-dependencies]` (any target). It fails from `[dependencies]`, `[build-dependencies]`, their `[target.*]` forms, `[workspace.dependencies]`, a renamed dependency, any crate's `[features]` (`wheel-core/testing`, `wheel-core?/testing`, `<alias>/testing`), or a wheel-core feature such as `default`/`full` listing it (releases-and-flags F6 row). |
| `BACK-process` | **The entire suite re-runs unchanged with `SANDBOX_BACKEND=process`** and passes. The suite is parameterised on this from day one, so M3 is a CI matrix flip, not a rewrite. *(M3)* |
| `BACK-parity` | Any behaviour that legitimately differs between backends is documented and asserted as a difference, not quietly tolerated. *(M3)* |
| `PERF-200-nodes` | A board of 200 nodes loads and renders; `GET /v1/board` stays within a documented budget. *(M3)* |
| `PERF-1000-msgs` | 1000 messages queue and drain in order with no loss, no duplication, no state skips. *(M3)* |
| `PERF-soak` | A 30-minute soak with agents messaging continuously: no fd/memory/zombie growth. *(M3)* |
| `PERF-msg-latency` | Message → stdin latency within the documented budget; one agent process sustains 10 sequential turns without leak or slowdown. |
| `PERF-check-budget` | `make check` stays under 3 minutes. |
| `GATE-coverage-rust` | §0b: `cargo llvm-cov --workspace --fail-under-lines 90` runs in `make check` and **fails** the check below 90%, per crate. |
| `GATE-coverage-web` | §0b: `vitest --coverage` with a `lines: 90` threshold, failing the check below the bar. |
| `GATE-adversary-review` | §0b: every merged milestone deliverable is handed to ADVERSARY as a `DONE:`; plans reviewed before M1 merges. |

---

## 13. Open questions

| ID | Question | My recommendation |
|---|---|---|
| `Q-HARNESS-CODEX` | Real `codex exec --json` event names are unverified; `fake-codex` is provisional. | Leave it. M1 is claude-only; SDK + QA pin it before M2. **PM/SDK agreed (A6).** |
| ~~`Q-INJ-ORDER`~~ | **RESOLVED** by PM: ctx blocks ordered by ctx node name, byte order. Now asserted as `INJ-multi-ctx`. | — |
| ~~`Q-MSG-ERROR-REDELIVER`~~ | **RESOLVED** by PM, as recommended: consumed exactly once, `error=true`, never redelivered. Now `MSG-poison-once`. | — |
| ~~`Q-TABLE-CEILING`~~ | **RESOLVED** by PM, as recommended: 300 s and 10,000 rows/keys. Now `CLI-ceiling-*`. | — |
| `Q-TOOL-ALLOWLIST` | §3d says v1 SSRF policy is deny-all-private with "project allowlist maybe later". Does anything legitimately need to call a private address in v1? | Keep v1 deny with no escape hatch. An allowlist is the feature most likely to be added carelessly later and re-open every `TOOL-ssrf-*` case; better to add it deliberately with its own tests. |
| ~~`Q-ENDPOINT-AUTH`~~ | **RESOLVED** by PM: `auth: {mode:"bearer", vault_ref}` in M2, requiring an `endpoint→vault read` wire. Now `ING-auth-bearer*`. | — |
| `Q-PRIORITY-FAIRNESS` | What stops a stream of user messages starving queued agent messages indefinitely (`MSG-priority-no-starve`)? | Drain at most N user messages before letting one queued message through, or timestamp-age escalation. Needs a rule from SDK before I can assert one. |

---

## 13b. Known failure signatures

Diagnoses that cost someone hours once. Recorded so the next person recognises them in minutes
rather than re-deriving them.

| Signature | Cause | Fix |
|---|---|---|
| `Tokio context is being shutdown`, then sqlx pool timeouts, and the failing test MOVES between runs | A `static` pool binds to whichever `#[tokio::test]` runtime created it first and dies with that runtime. The next test inherits a dead pool. The wandering failure is the tell — a real bug stays put. | One small pool per test. Never share a pool across `#[tokio::test]` runtimes. (API, 2026-09-05) |
| A DB suite is green in CI but coverage is implausibly low | Tests that self-skip when `TEST_DATABASE_URL` is unset. Correct on a dev box, invisible in CI — the suite reports success having run a fraction of itself. | Provide the service in CI, and make `check-strict` fail a gate that COULD NOT RUN while tolerating one that is not applicable. |
| A test suite "passes" but the important assertions never executed | An early assertion gated the later ones (e.g. asserting an exact status code before the assertions that follow a successful call). | Assert the status *class*, and be suspicious when a pass count drops without a failure appearing. Cost QA the three S1 envelope assertions on the first engine run. |
| Playwright fails everything at `browserType.launch: spawn Unknown system error -88`; `cargo` dies with exit 137 | Host memory exhaustion, not a product fault. An OOM-killed build is indistinguishable from a real red until the exit code is read. | Run heavy gates in CI; check `vm_stat` before blaming the code. |

## 14. Traceability

- Wire matrix cells: `qa/fixtures/wire_matrix.json` (generated; `make check` fails on drift).
- Fake harness contract: `qa/harness/README.md`.
- Open bugs by ID: `qa/BUGS.md`.
- Suites: `qa/contract/` · `qa/integration/` · `qa/e2e/`.

---

## 12. WHEELD — one binary, nothing installed (M1.7)

Every other suite proves a piece of the system with a stack already standing. This one proves
the promise a NEW USER meets: download one executable, run it, have a working Wheel — no
Postgres, no docker daemon, no toolchain. It is the only suite whose failure means "the thing
we ship does not start".

It deliberately provides nothing, and scrubs every `WHEEL_*` and `DATABASE_URL` from the
child's environment before launching. A variable sitting in a developer's shell would supply
what a real user does not have, and turn the one honest test of this promise into a test of
that laptop.

| ID | Criterion | Sev |
|---|---|---|
| `WHEELD-starts` | `wheeld --data-dir <tmp> --bind …` serves `/healthz` within 60s from a scrubbed environment. If it exited instead, its output is quoted — "did not start" and "started and was unreachable" need different fixes. | **S1** |
| `WHEELD-sqlite-store` | A sqlite file appears in the data dir: the store is the one that needs nothing installed, not a Postgres it silently found. | S2 |
| `WHEELD-signup` | Local email/password signup returns a session token — the daemon ships its own auth, with no identity provider configured. | **S1** |
| `WHEELD-project` | A project can be created through the API in that same process. | **S1** |
| `WHEELD-engine-reachable` | The per-project engine answers `GET /v1/board` **through the API**, in one process. This is the claim that distinguishes wheeld from "an API that starts": a green API does not imply a reachable engine. | **S1** |
| `WHEELD-sigterm` | SIGTERM (not kill) stops it within 20s. A daemon a person runs in a terminal has to stop when they press ctrl-c, and must not leave the store wedged for the next start. | S2 |

---

## 13. API-cors — the preflight must describe the router

Owned by API; recorded here so the criterion is traceable and so the invariant survives the
person who found it.

| ID | Criterion | Sev |
|---|---|---|
| `API-cors-covers-every-served-method` | Every method the router actually serves is allowed by the CORS preflight. A static allow-list drifts the moment a route is added, and the symptom is an unreadable preflight failure in a browser rather than an error anyone can act on. API's fix mirrors methods and headers FROM the router, leaving the origin allowlist as the only boundary, so a method we do not serve is a 405 with a body instead. Mutation-checked by restoring a static `[GET, POST]`, which failed naming `HEAD /healthz`. | S2 |
| `API-cors-covers-every-sent-header` | Every header the web client actually sends is allowed by the preflight. Same drift class as the methods, different symptom and independently observable, so it gets its own ID. | S2 |
| `API-cors-origin-allowlist` | An origin we do not know gets nothing. This is a **different failure** from the two above — not drift but the boundary itself — and it is the one that must never be relaxed to make a preflight pass. | **S1** |
| `API-cors-ingress-any-origin` | The PUBLIC ingress answers any origin, deliberately. A regression here reads as "we broke ingress for everyone", which is why it is separated from the allowlist above rather than folded in. | S2 |
| `API-cors/routes-found` | **Positive control.** The route parser finds at least 15 routes in `src/lib.rs`. A parser that silently matches nothing would let every assertion above pass against an empty set — the same vacuum as a search that cannot find anything. | S2 |
| `ENG-starts-without-shm` | The engine starts on a container with no usable `/dev/shm`. sqlite's WAL wants shared memory; a deployment that cannot provide it must still come up rather than fail in a way that reads as a corrupt database. No CI job we own covers this today. | **S1** |
| `ENG-wal-converts-on-blocked-shm` | A database **already in WAL** on a volume that cannot map a `-shm` segment is converted away by `wheel_sqlite::configure_journal`: the mode ends as the target, every row survives, and a **second connection can open AND WRITE**. That last one is the only proof the transient exclusive lock was given back — dropping the pragma does not release it, a transaction has to complete. Fixture: `qa/fixtures/wal_blocked_shm.py`, which refuses to report success unless a naive conversion genuinely fails on it. | **S1** |
| `ENG-busy-timeout-in-effect` | By the time the engine serves, `busy_timeout` is in effect: a contended write waits rather than failing instantly. Measured difference is 0.0s failure versus 0.9s success. **This does NOT assert the ordering SDK asked about** — see below. | S2 |
| `ENG-journal-override-cannot-disable-recovery/{truncate,wal,delete}` | With `WHEEL_SQLITE_JOURNAL` forced to any mode sqlite knows, a database on the killing volume still ends up in a mode the filesystem can host. This is the gate the outage needed and did not have: the operator's own `TRUNCATE` collapsed both negotiation steps onto one target, the WAL-under-EXCLUSIVE branch was never reached, and the deploy died with "tried TRUNCATE, then TRUNCATE". An override on a recovery path must be provable, not plausible. | **S1** |
| `ENG-journal-override-invalid-fails-loudly` | A mode name sqlite has never heard of **may** stop the boot — that is a configuration error and failing fast beats silently picking something else — but the message must name `WHEEL_SQLITE_JOURNAL` and the offending value. Split out of the case above after a74e56d, because "must always boot" was the wrong rule for a typo. | S2 |
| `ENG-diskfull-says-so` | On a volume with no free space, the engine's FAILURE line names the disk being full. It does: `applying schema: database or disk is full`. The tmpfs must be created with the agent's uid/gid or the filler cannot be written, the volume stays EMPTY, and the engine's error is about an unwritable directory instead — a mistake I made and nearly reported as a defect. The failure line rather than literally line one, since a tracing banner legitimately precedes it and PM's requirement is about which CAUSE the operator is told. | S2 |
| `ENG-starts-with-unparseable-message` | **An engine still STARTS when a stored message cannot be parsed.** The parser must reject the ROW, not the boot. A row it cannot read takes the board down on every restart, so the system cannot recover by being turned off and on again — which is what a 502 that outlives a redeploy looks like. The row is written straight into sqlite with `CAST(x'FFFE003C2F41' AS TEXT)`, because the case is a row the engine did not create and would never accept: what a bad migration, a partial write or an older version leaves behind. | **S1** |
| `ENG-escaper-never-panics` | The envelope escaper never panics. Driven where it actually runs: `escape_envelope_body` has ONE production call site, `Message::envelope` at `supervisor/mod.rs:545`, which runs at **delivery** — so the agent must be STARTED and a delivered benign body must be found in the child's stdin transcript before any of this is evidence (`ENG-panic/escaper-runs`). Killing shape, measured against the pre-fix source: `<` or `</` then 9–10 ASCII bytes then a 3-byte character (8–10 for a 4-byte one), so the tag slice ends on a continuation byte. Walked over every offset 0..14 for em dash, emoji, CJK and a ZWJ family, plus PM's production line verbatim. | **S1** |
| `ENG-delivery-survives-escaper` | After those inputs the engine still **delivers**, not merely answers. Measured on the pre-fix engine at the moment of the panic: send dropped the connection, `/healthz` answered **200**, the container was **running**, and a benign message sent afterwards was never delivered. A tokio task unwinds alone, so the failure is a board that passes every healthcheck and does nothing. Liveness is not delivery, and only one of them was ever true. | **S1** |
| `ENG-starts-with-poison-ctx` / `ENG-injects-poison-ctx-without-panic` | A ctx node whose markdown is ordinary prose with an angle bracket and an em dash — the bytes PM pulled from the production `nodes` row — survives three restarts and a prompt composition. **Regression guard, NOT the reproduction:** both pass against the pre-fix engine too. ctx markdown reaches the child through `supervisor/prompt.rs`, which does no slicing and no escaping, so the same sentence is lethal as a message body and inert as ctx. | S3 |
| `ENG-escaper-engine-survives` | The engine is still serving **after** those inputs. A panic can take the process down after it has answered, so a 200 on the request is not proof the request was survivable. | **S1** |
| `HOST-reconcile-progress-advances` | During a reconcile of N>1 projects the 503 on project routes reports `to_restore == N` and a `restored` that **advances** between two observations, and the routes open when it completes. ADVERSARY 032 residual 2: a host working through fourteen sandboxes and a host wedged on the first answer the same 503, and that ambiguity made every healthcheck verdict during the outage unreadable. The counters exist (`wheel-host/src/lib.rs:547`); the only assertion on them today is `to_restore.is_some()` (`host_api.rs:1119`), and a counter that exists but never moves is exactly as ambiguous as no counter. Owner: API. | S2 |
| `INFRA-cargo-gate-honesty` | A cargo failure carrying no failing test, panic, compiler error or signal is reported **INCONCLUSIVE**, not red. Six worktrees share one `target-dir`; a bare `cargo` call outside `check.sh`'s lock rewrites artifacts underneath a run and produces `error: test failed` with no evidence at all. "Could not check" must not read as "failed" any more than it may read as "passed" — a merge gate that cries wolf is ignored exactly when it is right. | S2 |
| `INFRA-sandbox-facts` | `qa/tools/sandbox_facts.py` reports real `df`, real memory and the real toolchain paths **from inside a running sandbox**, never from a control plane. It prints free space *and* whether the directory is writable by the running uid, because "0% used" and "you can write here" are different facts — my own disk-full fixture was an unwritable root-owned mount reading as an empty one, and this tool shows it as `0% used  writable=NO  755 root:root` in a single line. Also doubles as an ADVERSARY 029 spot-check: `/opt/rust` must read `writable=NO`. | S3 |
| `INFRA-disk-budget-isolation` | **Owed when SDK lands A1 (per-project disk budget).** A project that exceeds its budget fails **alone** — every other project on the host is still serving. The failure mode worth gating is the one where a single tenant filling its quota takes the machine down with it, which is how a budget turns one project's bug into an outage. | **S1** |
| `ENG-second-connection-not-locked-out` | With the engine running on a NORMAL volume, a second connection to its database can **read and write**. Guards the property PM flagged: a transient `locking_mode=EXCLUSIVE` that is never given back trades a crash loop for an engine nothing else can open, and the query path opens this file a second time. Measured discriminator, not a formality — a held EXCLUSIVE blocks a second connection from both reads and writes. Runs today, unlike `ENG-concurrent-readers`, which BUG-022 leaves skipped until the engine can start on a hostile volume at all. | **S1** |
| `ENG-pragma-order` | **NOT EXTERNALLY OBSERVABLE — owed to a `wheel-sqlite` unit test, not to this suite.** SDK's finding: `synchronous` and `busy_timeout` are set AFTER the journal conversion, so the riskiest write on a hostile volume runs at the default sync with `busy_timeout=0`. Both pragmas are per-connection and leave no trace, and the conversion write fails under contention whether the timeout is 0 or 3000 — so no black-box experiment separates the two orders. The reorder is a one-liner someone will undo, so it needs a test that can see the sequence, which only the crate itself can. | S2 |
| `ENG-concurrent-readers` | A second connection reads while the first is open. The WAL exists so a reader never blocks the delivery loop's writes (`db/mod.rs:40`); if that stops holding, the symptom is an engine that appears to hang under load rather than one that errors. | **S1** |
| `ENG-wal-conversion` | An engine opening a database **already in WAL**, on a filesystem that will not host the index, comes up. This is the production case: leaving WAL needs a checkpoint that needs the index that just failed, so the conversion must run under a transient `locking_mode=EXCLUSIVE` (heap index, no shm file). | **S1** |
| `ENG-wal-conversion/rows-survive` | Every row survives the conversion. A recovery that silently empties a project's tables is worse than the crash it replaced. | **S1** |
| `ENG-wal-conversion/not-left-exclusive` | A second connection still reads afterwards — the transient EXCLUSIVE was returned to NORMAL. The query path opens the file a second time, which is what caught the first attempt at this fix. | **S1** |
| `INFRA-prune-deny-list` | The probe-project pruner's predicates: the deny list wins, a lookalike domain is not a probe domain, and nothing young is ever a candidate. 36 assertions, plain bash, no deps — wired into `make check` because the subject is a DELETION tool that runs against production data. | **S1** |

