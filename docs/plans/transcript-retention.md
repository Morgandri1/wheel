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
5. **No removal without the uid split.** The sweep and cache removal refuse to run unless the split is
   live, with no engine-uid fallback for `as_node`. Otherwise the engine would delete, with its own
   privileges, over a tree an agent planted. So single-uid `wheeld` gets measurement and warnings only.
6. **Removal never touches spend accounting.** The budget total is the engine's own, only grows, and is
   never recomputed from what is left in `creds/`. (Finding 071 is separate; this neither depends on
   its fix nor makes it harder.)

## 3. Which sessions are live, parked or superseded (needs sdk-runtime)

Today `agent_state.session_id` holds one id and `clear_session` nulls it, so a superseded session is
forgotten. Needed:

    agent_sessions(node_id, harness, session_id, first_seen, superseded_at NULL, reason NULL, replaced_by NULL)

- Written in the same transaction as every `set_session` and `clear_session`.
- `set_session` **upserts** and sets `superseded_at = NULL`, `reason = NULL`: a superseded id can become
  current again.
- **Clearing an id that has no row inserts one**: the session that was current at upgrade.
- **`agent_state.session_id` wins over this table.** The sweep never removes it, whatever the row says:
  after a rollback and roll-forward the table is stale.
- `superseded_at IS NULL` is the current session, live or parked. Both are protected alike.
- `reason`, one per writer: `ephemeral` (the clears at start and at turn end), `ctx_clear`
  (`clear_context`), `resume_failed` (the never-initialised clear), `replaced` (the harness reported a
  new id, recorded in `replaced_by`) and `harness_changed`.
- **Dependency, sdk-runtime:** changing a node's harness does not clear `session_id` today. sdk-runtime
  adds that write, with reason `harness_changed`, and the test that the old id never reaches the new
  harness.
- The row's `harness` decides which layout the sweep uses, not the node's current one.
- **`resume_failed` is often wrong about the transcript**: the clear fires whenever a child never
  initialised, including an auth error, a crash or a full disk. Age and disk low never take these early,
  and never take a node's newest one. The cap can, last of all (§5).
- **`replaced`**: the current transcript may point into the old id's files (file history, tool results).
  So **the one immediate predecessor** of the current session (its `replaced_by` is the current id) is
  exempt until S0 (§10) settles whether Claude's new transcript is self-contained. Older members of the
  chain are not exempt: an agent controls how often a replacement happens and how big each file is, so an
  unbounded chain would be unbounded growth on the shared `/data`. They age out as usual, and over the cap
  they go after the other superseded sessions and before `resume_failed` ones. An old tool result missing
  on a far-back resume is a degraded read, and we accept it.
- **All removal, caches included,** runs under the node's supervisor slot lock. `list` and `usage` run
  outside it (the walk spawns a helper per directory and would stall delivery); then take the lock,
  re-read the current id, and remove. **The lock is held until the removal has finished**, so no message
  can start a process in the middle of a `remove_tree`. Delivery to that node waits for the whole removal,
  bounded by the walker's caps. That is the price of closing the race: do not shorten the lock. **What the unlocked pass returned is only a list of candidates:**
  under the lock every path is walked again by `as_node`'s descriptor-relative `O_NOFOLLOW` walk (§4),
  and nothing is removed without passing it. Park already holds the lock around `tidy_parked`; a disk-low
  sweep takes it, and removes caches only from a node with no live process.
- Only the engine writes this table. An id comes only from a top-level harness event (F008) and must
  match the pattern in §4.
- It is bounded: a row is deleted once its files are gone, and a node keeps at most 256 superseded
  rows. An agent can mint ids with repeated clears, so past the cap the oldest session is removed early,
  files first and then the row.

**Sessions older than this table** (today's backlog) have no row. They are eligible only if the id is
not current, the file is older than 30 days, and the operator turns `retain_unknown=false` on. Default:
keep. An agent's own nested `claude` or `codex` runs look the same, which is why this is opt-in.

## 4. Layouts

A session id is used in a path only if it matches `^[A-Za-z0-9_-]{8,64}$`. It is harness-reported, so
it is untrusted.

**Every other path component is untrusted too**, including the Claude `<cwd>` directory name and Codex's
`YYYY/MM/DD`. A component from `list` is refused if it is empty, `.`, `..`, `memory`, or contains `/` or
NUL. Each step is an `lstat` through the parent's descriptor with `O_NOFOLLOW`, and a symlink at **any**
component drops the candidate.

| | Claude | Codex |
|---|---|---|
| Transcript | `projects/<cwd>/<id>.jsonl` | `sessions/YYYY/MM/DD/rollout-<time>-<id>.jsonl` |
| Sidecars | `projects/<cwd>/<id>/`, `session-env/<id>`, `file-history/<id>` | index rows in `state_*.sqlite` |
| Caches | `.cache/claude-cli-nodejs/`, `.tmp/` | `.tmp/`, `tmp/` |
| Never | `projects/<cwd>/memory/`, `plugins/` (all of it), login and settings files | `auth.json`, `config.toml`, the sqlite files |

**Nothing under `plugins/` is a cache.** Checked on 2.1.358 by installing a local plugin: it lands in
`plugins/cache/<marketplace>/<plugin>/<version>/`, and `plugins/installed_plugins.json` points there, so
removing it removes what a resumed session loads. `plugins/marketplaces/` and `plugins/store/` stay too.

The Claude transcript and sidecar directory were seen on 2.1.358. **The Codex column is UNVERIFIED**: it
is from upstream knowledge. Nothing of Codex's is removed and no cap applies to a Codex node until step S0
(§10) has passed. Codex rollouts sit three levels down, past
as_node `find`'s limit of two, so walk with `list`.

**Claude deletes transcripts itself.** `cleanupPeriodDays` defaults to 30 (present in the 2.1.358
binary), so an agent parked for a month can already lose its resume, with or without this plan.

**Set it to 365.** A year is longer than any park we expect, and it is still a bound: the disk is kept
small by §5, not by this setting, which only has to stay out of the way of resume. "Never" would leave
transcripts that §5 does not recognise growing without limit. The cost: a session idle for more than a
year loses its resume.

It ships on its own, after 070's harness change, in `harness/`:
- the driver passes it with every Claude session, at a level the node's own `settings.json` cannot
  override (stream-json `--settings`; the adapter's session options for ACP);
- the image also sets it in Claude's managed settings, because a `claude` that the agent starts itself
  shares the config directory, gets no driver settings, and would delete the parked transcript at 30 days.

The managed file and its directory are root-owned (0644 in 0755), writable by no node uid.

Tests: both drivers send the value; image test of owner and modes; a nested `claude` keeps a 31-day-old
transcript although the node's `settings.json`, and a `.claude/settings.local.json` written by another
node in a shared workspace, ask for 1 day. The shared case is the cross-node one: without the managed
file, node A could make node B's nested `claude` delete B's parked transcript. Verify on the CLI bundled with the pinned ACP adapter, not only the system one.

**Temp directories of OAuth children.** Login and renewal runs of the harness CLI get
`TMPDIR=<creds dir>/.tmp`, both under `creds/<node>` and under `oauth-refresh/<uuid>`. Both are cache
rows: the sweep empties the directory's contents and keeps the directory. Without a row they would pile
up under rule 3. `oauth-refresh/<uuid>` belongs to the system uid, not to a node, so it is emptied
through `as_node` as that uid, and only while no login or renewal is running in it.

That check and the emptying happen **under the same lock that starts a login or renewal**, for both rows.
Checking first and sweeping afterwards would let a run start in between and lose its live `TMPDIR`.

## 5. What is removed, and when

1. **Caches**, at park, after the supervisor's `signal_all` has reaped every process of the node uid, so
   nothing can swap a path mid-walk or refill the cache: `remove_tree` of the cache rows above. Also set `features.plugins=false` for
   codex agents if nothing needs plugins (separate decision: it changes behaviour).
2. **Superseded sessions**, after `WHEEL_TRANSCRIPT_KEEP_DAYS` (default 14; 30 for `resume_failed` and
   `replaced`), counted from `superseded_at`, subject to the exceptions in §3. `ephemeral` sessions have their own
   keep, `WHEEL_TRANSCRIPT_KEEP_EPHEMERAL_DAYS` (default 2).
3. **Over the per-node cap** (`WHEEL_CREDS_NODE_CAP`, default 512 MiB): **the cap wins over keep periods**,
   because the disk bound is hard. Superseded sessions go oldest first, then older `replaced` chain
   members, then `resume_failed` ones (oldest first within each). Every session dropped inside its keep period, and every chain member, is named in a
   `session_evicted_early` event. The 256-row limit uses the same order and event. The current session and
   its immediate predecessor are never eligible. If nothing is eligible,
   warn `creds_over_cap` with used and cap (rate-limited per node). Never refuse a spawn and never touch the current session.
4. **Disk low** (`statvfs` on `/data` by the engine, warn below 15 % or 512 MiB free): warn
   `data_disk_low` with free bytes (one per engine, rate-limited), then apply rule 2 early to the oldest
   superseded sessions by database age, **never younger than 24 hours**. `/data` is shared by every
   project on the host, so one tenant filling it shortens every project's superseded history, as one
   node does to its siblings. Accepted as Low: only superseded data is affected. Per-project quota is
   the follow-up.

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
the agent's own account. The numbers are `u64` and are never summed into a project figure. Project free space is shown separately from `statvfs`.

## 9. Tests

- An installed plugin survives every rule and loads after a resume.
- A superseded id that becomes current again is not removed; neither is `agent_state.session_id` when
  the table says it is superseded.
- The current session's immediate predecessor survives every rule.
- Many replacements over the cap leave only the current session and one predecessor exempt; the node ends
  at or under its cap when those two fit, and the current session still resumes.
- S0: with a predecessor's files removed, the session resumes **and reads an earlier tool result**.
- The newest `resume_failed` session survives age and disk low. Over the cap it goes last, with a
  `session_evicted_early` event naming it.
- Changing a node's harness never passes the old id to the new one (sdk-runtime).
- A message arriving during cache removal starts its process only after the removal ends.
- A current session survives every rule, with the agent live and parked, including over cap and disk
  low, and then resumes.
- A clear racing a sweep: the id that becomes current is kept.
- Each `reason` ages out only after its period.
- `memory/`, login and settings files and unknown names survive.
- A hostile id (`..`, `/`, `memory`, empty) composes no path.
- A symlink planted at any candidate is not followed; another node's files are unreachable.
- A node lying about its size changes nothing in another node.
- A path swapped for a symlink between the list and the removal is not followed.
- A symlinked `projects/<cwd>` directory is not followed, and hostile component names compose no path.
- An engine without the uid split removes nothing.
- `.tmp/` under a node and under `oauth-refresh/<uuid>` is emptied, and left alone while a login or
  renewal runs.
- A sweep racing a login start (with fakes) never empties that login's `.tmp` while it runs.
- Spend is the same before and after a sweep.
- The history stays within 256 rows under repeated clears.
- Cache removal does not start while a process of the node uid is alive.
- Two uids (gate test): every access runs as the owning node.
- Claude with `cleanupPeriodDays` = 365 keeps a 31-day-old parked session.
- Codex starts and resumes after a superseded rollout is removed.

## 10. Order and owners

0. **S0, verification** (sdk-harness): run a real session of the pinned codex and codex-acp, record
   every file it creates, remove a superseded rollout, then confirm that startup and resume of the current
   session still work. Correct §4 from what is seen. Gates every Codex removal and cap. S0 also checks
   Claude: whether a replaced id's successor is self-contained. `plugins/` stays unremoved: installed
   plugins live there.

   **S0 exit criterion, required before t33 ships:** a recorded answer to whether a new Claude transcript
   needs its predecessor's side files, from the resume-and-read-an-earlier-tool-result test on the
   pinned CLI, and to whether an agent can cause a replacement at will.
   - Self-contained: the predecessor exemption is removed, and replaced ids are cap-eligible.
   - Not self-contained: the exemption stays, for the one immediate predecessor only.
1. Disk measurement by category, and `cleanupPeriodDays` = 365 (sdk-harness for the driver, api for the image).
2. `agent_sessions` (sdk-core schema, sdk-runtime writes).
3. Sweep for caches and superseded sessions (sdk-runtime), with the layout table (sdk-harness).
4. Caps and warnings, then UI (web).

## 11. Questions

| | Question | Recommendation |
|---|---|---|
| R1 | Delete or keep by default? | Delete superseded after 14 days; keep unknown |
| R2 | Who owns the layout table? | A method on each harness driver; a driver without one gets no removal |
| R4 | A shorter keep for `ephemeral` sessions? An ephemeral agent makes one every turn, likely the bulk | **Decided (sdk): yes**, 2 days, its own setting; the 24 h floor still holds |
| R3 | Caps per node only? | Yes; project pressure from `statvfs` |
