# Plan: retention for `creds/` (task 33)

Status: draft for review (adversary: cross-node reads; sdk-runtime: lifecycle; sdk). Plan only.
Implementation waits for 070 (uid split) to ship.

## 1. Problem, and what to measure first

`creds/` was 2.2 GiB of a 4.6 GiB `/data` (PM, 2026-12-30). It is each node's `CLAUDE_CONFIG_DIR` or
`CODEX_HOME` and `HOME`, so it holds much more than transcripts. One node measured (sdk-harness, names
and sizes only), 144 MiB:

| Part | Size |
|---|---|
| `.codex/.tmp/plugins` (downloaded plugin copy) | 122 MiB |
| `projects/` (Claude transcripts and sidecars) | 13 MiB |
| `plugins/` (caches) | 7 MiB |
| everything else | about 2 MiB |

That node is not typical (it ran codex probes), but transcripts may not be the main cost. **Step 0:**
measure every node by category before choosing caps.

## 2. Rules

1. A live or parked session is never touched. Resume depends on it.
2. Only two things are ever removed: **superseded sessions** and **reproducible caches**.
3. Allow-list, not block-list: a path is removed only if the engine composed it from a rule in §4.
   Login files, settings, `projects/*/memory/` (the agent's own memory) and unknown names are never
   candidates.
4. Decisions come from the engine's database and clock, not from anything in `creds/`.

## 3. Which sessions are live, parked or superseded (needs sdk-runtime)

Today `agent_state.session_id` holds one id and `clear_session` nulls it, so a superseded session is
forgotten. Needed:

    agent_sessions(node_id, harness, session_id, first_seen, superseded_at NULL, reason NULL)

- Written in the same transaction as every `set_session` and `clear_session`.
- `superseded_at IS NULL` is the current session, live or parked. Both are protected alike.
- `reason`: `ctx_clear`, `ephemeral`, `harness_changed`, `resume_failed`, `replaced` (the harness
  reported a new id).
- `resume_failed` and `replaced` get a longer grace: a failure may be transient, and it is not verified
  that a new id's file holds the old history.
- Removal runs under the node's supervisor slot lock and re-reads the current id inside it.

**Sessions older than this table** (today's backlog) have no row. They are eligible only if the id is
not current, the file is older than 30 days, and the operator turns `retain_unknown=false` on. Default:
keep. An agent's own nested `claude` or `codex` runs look the same, which is why this is opt-in.

## 4. Layouts

A session id is used in a path only if it matches `^[A-Za-z0-9_-]{8,64}$`. It is harness-reported, so
it is untrusted.

| | Claude | Codex |
|---|---|---|
| Transcript | `projects/<cwd>/<id>.jsonl` | `sessions/YYYY/MM/DD/rollout-<time>-<id>.jsonl` |
| Sidecars | `projects/<cwd>/<id>/`, `session-env/<id>`, `file-history/<id>` | index rows in `state_*.sqlite` |
| Caches | `plugins/*cache*`, `.cache/` | `.tmp/`, `tmp/` |
| Never | `projects/<cwd>/memory/`, login and settings files | `auth.json`, `config.toml`, the sqlite files |

The Claude transcript and sidecar directory were seen on 2.1.358. **The Codex column is from upstream
knowledge and must be verified against the pinned codex before any Codex removal**, including that a
missing rollout does not break startup through its index. Codex rollouts sit three levels down, past
as_node `find`'s limit of two, so walk with `list`.

**Claude deletes transcripts itself.** `cleanupPeriodDays` defaults to 30 (present in the 2.1.358
binary), so an agent parked for a month can already lose its resume, with or without this plan. Set
3650 in the image's managed settings, which an agent cannot edit, and check the CLI bundled with the
ACP adapter honours it. This can ship first and on its own.

## 5. What is removed, and when

1. **Caches**, at park: `remove_tree` of the cache rows above. Also set `features.plugins=false` for
   codex agents if nothing needs plugins (separate decision: it changes behaviour).
2. **Superseded sessions**, after `WHEEL_TRANSCRIPT_KEEP_DAYS` (default 14; 30 for `resume_failed` and
   `replaced`), counted from `superseded_at`.
3. **Over the per-node cap** (`WHEEL_CREDS_NODE_CAP`, default 512 MiB): that node's superseded
   sessions, oldest first, ignoring the keep period except for the newest one. If nothing is eligible,
   warn `creds_over_cap` with used and cap. Never refuse a spawn and never touch the current session.
4. **Disk low** (`statvfs` on `/data` by the engine, warn below 15 % or 512 MiB free): warn
   `data_disk_low` with free bytes, then apply rule 2 early to the oldest superseded sessions, by
   database age.

A node's reported size drives removals **only in that node**. Under the split an agent can influence
what a helper running as its uid says, so a per-project byte total must never decide what another node
loses. Project pressure uses `statvfs`, which no agent can forge.

## 6. Access under the uid split

Every list, stat, size and removal goes through `as_node` with `run_as` = the owning node: `list`,
`usage`, `stat`, `remove_tree`. No new read of transcript contents is needed, and no result is written
into another node's files or shared state (AN2). Names from `list` are matched against §4 and then the
engine composes the path itself. Errors mean "leave it and log", never "absent".

## 7. Compression

Not in the first version: a superseded session is never resumed, so compressing it only postpones
removal, and no compression crate is in `Cargo.lock` today. If operators want history kept longer:
gzip (`flate2`, pure-Rust backend, counts against the dependency budget), superseded sessions only, as
a new `as_node` op that writes `<name>.gz` as the node, verifies it, then removes the original. The
current session is never compressed.

## 8. UI (web)

Per agent, in `wheel-board` wire types with schema export:
`disk: { total, transcripts, caches, measured_at }`, measured at park and served from the database
(no walk per request). Show the node's size, the cap and the two warnings. Label it as measured inside
the agent's own account. Project free space is shown separately from `statvfs`.

## 9. Tests

- A current session survives every rule, with the agent live and parked, including over cap and disk
  low, and then resumes.
- A clear racing a sweep: the id that becomes current is kept.
- Each `reason` ages out only after its period.
- `memory/`, login and settings files and unknown names survive.
- A hostile id (`..`, `/`, `memory`, empty) composes no path.
- A symlink planted at any candidate is not followed; another node's files are unreachable.
- A node lying about its size changes nothing in another node.
- Two uids (gate test): every access runs as the owning node.
- Claude with managed `cleanupPeriodDays` keeps a 31-day-old parked session.
- Codex starts and resumes after a superseded rollout is removed.

## 10. Order and owners

1. Step 0 measurement and the Claude `cleanupPeriodDays` setting (api for the image, sdk-harness to verify).
2. `agent_sessions` (sdk-core schema, sdk-runtime writes).
3. Sweep for caches and superseded sessions (sdk-runtime), with the layout table (sdk-harness).
4. Caps and warnings, then UI (web).

## 11. Questions

| | Question | Recommendation |
|---|---|---|
| R1 | Delete or keep by default? | Delete superseded after 14 days; keep unknown |
| R2 | Who owns the layout table? | A method on each harness driver, so a new provider must declare its own or get none |
| R3 | Caps per node only? | Yes; project pressure from `statvfs` |
