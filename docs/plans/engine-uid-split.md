# Engine uid split (finding 070)

Status: plan, approved by PM including per-node uids in the same batch. Owner: sdk (integration). Top priority for sdk-runtime and api.

## Problem

On every backend the engine and every agent, script and MCP child run as one uid. The engine's state
(`wheel.db` and its `-wal`/`-shm`, script run dirs) is writable by that uid, and every wire check reads
that state. An agent that writes the database directly can give itself any wire, including a vault
read, and the engine then decrypts the secret for it. Wire enforcement, task 31 inject and
`may_write_scripts` all rest on agents being unable to edit engine state.

## Goal

The engine runs as a uid that no child ever runs as. Each node that spawns children runs them under its
own uid (see "Per-node uids" below); the nodes share one project agent group.

| Path | Owner : group | Mode |
|---|---|---|
| `<data>` (`/data/projects/<P>`) | engine : engine | 0711 |
| `wheel.db`, `-wal`, `-shm`, vault material | engine : engine | 0600 (dir 0700) |
| `scripts/` and each run dir | engine : engine | 0755 dirs, 0644 files, set explicitly (readable by the script, never writable) |
| `creds/`, `run/`, `oauth-staging/`, `scratch/` | engine : agent group | 1730 (sticky, group may create, nobody lists) |
| `creds/<node>` (HOME, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`), `run/<node>` (token, prompt.txt, mcp.json, askpass), `oauth-staging/<node>`, `scratch/<node>` (TMPDIR, `CARGO_TARGET_DIR`) | node uid : agent group | 0700 |
| `ws/` | engine : agent group | 1770 (sticky) |
| `ws/<workspace>`, `CARGO_HOME` | creating uid : agent group | 2770 (setgid, shared through the group) |

There is no agent-writable ancestor of anything the engine owns, and no agent-writable ancestor of a
script run dir.

## Mechanism

1. **Uids.** Each project already owns a block of `UID_STRIDE` (64) uids from `base`. The engine runs as
   `base`. The agent group is gid `base + 1`. Node `n`'s slot gives uid `base + 2 + slot`. The host
   passes `WHEEL_UID_BASE` and `WHEEL_UID_STRIDE` to the engine. The engine refuses to start in process
   or docker mode if they are missing or inconsistent with its own uid.
2. **Privilege to drop.** The engine keeps exactly `CAP_SETUID` and `CAP_SETGID`, ambient across exec,
   and nothing else (contract §2). The host sets them with `PR_SET_KEEPCAPS`, its own uid drop, then
   capset plus `PR_CAP_AMBIENT_RAISE`. `no_new_privs` stays on.
   - Because `CAP_SETUID` is unrestricted, the host also installs a **seccomp filter** before exec:
     - `set*uid` (all variants, -1 allowed where the call permits it) is allowed only for `base` and
       `[base + 2, base + 64)`;
     - `set*gid` is allowed only for `base` and `base + 1`;
     - `setgroups` is allowed only with size 0, or with size 1 holding `base + 1`;
     - anything else returns EPERM.
   - The engine cannot become root or another tenant even with a bug. The filter is inherited by every
     child.
   - Fallback, used only if S0 says seccomp is unavailable on Railway: a root helper per project, reached
     over a socketpair, that only ever spawns into the block. That would be a Morgan-level decision, as
     PM ruled.
3. **The single drop point.**
   - `wheel_kernel::spawn::child_command(program, run_as)` is already the only way a child is built, and
     a test enforces that. It takes the target node's uid, and there is no default.
   - Its `pre_exec` drop:
     1. `setgroups([agent gid])`;
     2. `setgid(agent gid)`, then `setuid(node uid)`;
     3. verify the real and effective ids;
     4. clear the ambient and permitted caps;
     5. umask 007.
   - Without a uid block, which is valid only for single-uid wheeld, the drop is a no-op, and the engine
     reports `isolation: shared_uid` on `/v1/engine`.
4. **Creation without chown.**
   - The engine never chowns anything.
   - The host (root) creates `creds/` and `ws/` with the owners and modes above.
   - A node's own dir is created by a short child already dropped to that node's uid. If the dir exists
     with any other owner, the spawn is refused with a named reason (squatting is a refusal, never an
     adoption).
   - Script run dirs are written by the engine as itself.
5. **Scripts.**
   - A run executes under the script node's own uid.
   - Python runs with `-I`, and node runs without `NODE_PATH`.
   - `HOME` is a fresh per-run dir owned by that uid, outside `scripts/`, and the cwd is the run dir.
   - This is task 26's d54d896 rule, landing here.
7. **Acting as a node (`wheel_kernel::as_node`).** The engine cannot read, write or signal anything a
   node uid owns: kill(2) needs a matching uid or `CAP_KILL`, and `CAP_KILL` is never granted because it
   reaches other tenants. So every such operation goes through one kernel helper. It runs a short child
   via `child_command(<engine binary>, run_as)` with a hidden subcommand, and the binaries dispatch it to
   `wheel_kernel::as_node::serve`. The operations are:
   - `signal_group(pgid, sig)`;
   - `read(path) -> bytes`, `O_NOFOLLOW` on every component;
   - `write(path, mode, bytes)`, with the content on stdin and `O_NOFOLLOW|O_EXCL` to a temp file, then a
     rename;
   - `mkdir(path, mode)`;
   - `remove_tree(path)`;
   - `stat(path)`.

   Every failure is returned as an error and NEVER read as "absent". An unreadable credential refuses the
   spawn; it does not pass a gate (sdk-harness audit item 4). `kill_on_drop` is not used for node
   children. Every stop, interrupt, park, budget stop, timeout and shutdown path calls `signal_group`
   through the helper and then waits. Gate test: with split uids, stopping an agent leaves no process in
   its group.
8. **The working directory.** Rust std calls `chdir` before `pre_exec` closures run, so a cwd in a 0700
   node-owned workspace fails. `child_command(program, run_as)` therefore takes the cwd itself and
   `chdir`s inside the closure, after `setuid`. `Command::current_dir` is not used for node children; the
   existing guard test is extended to enforce that.
9. **Paths stay where they are.** `creds/<node>`, `run/<node>` and `ws/` keep their current paths.
   Claude keys transcripts by cwd, and codex may index session files by absolute path, so moving them
   would break resume. Only ownership changes.
10. **Content instead of shared files.** The engine never reads back a file it wrote for a child.
    `SpawnSpec` carries the prompt and MCP server contents for ACP drivers. The files the CLI child
    reads are written into `run/<node>` through `as_node::write`. This covers the token, prompt.txt,
    mcp.json, askpass.sh, codex auth.json/config.toml and claude `.credentials.json`/`.claude.json`.
    The engine's own copy of the token is its database row.

11. **Migration (existing projects).** On the first start after the upgrade:
   1. The host starts the engine once with `--migrate-uids`. The engine allocates slots for existing
      nodes and writes a 0600 engine-owned manifest `{path → uid}` covering `creds/<node>` and existing
      workspaces, then exits.
   2. The host (root) validates every path. It must be under `<data>/creds`, `<data>/run`, `<data>/oauth-staging`, `<data>/scratch` or `<data>/ws`, reached with
      `O_NOFOLLOW` component by component.
   3. The host then `lchown`s the paths recursively without following links, and sets `wheel.db*` to 0600,
      the db dir to 0700 and `<data>` to 0711.
   4. The host starts the engine normally.

   The step is idempotent and logged, and any failure refuses the start with a named reason. The rollback
   floor (task 31 D1) covers downgrade: an older binary would run children as `base` again. The floor's
   feature probe gains `uid-split`, and a rollback below it needs the logged override.

## Backends

- **Process (prod, first).** As above.
- **Docker.** The container starts as root with `cap_drop: ALL`, `cap_add: [SETUID, SETGID]` and
  the same seccomp profile. The entrypoint drops to `base` with ambient caps. The `docker.rs` note
  says to add the grant back in the same commit as the setuid calls, which this is.
- **wheeld (single uid, no root).** It cannot split, so it stays `isolation: shared_uid`, documented.
  Trusted script mode refuses there.

## Gate tests (adversary 070 conditions 1–4 are acceptance)

- With the engine running as `base` and an agent child spawned, the child can't open `wheel.db*`
  for write, can't create files in `scripts/` or any run dir, and can't create anything in an
  ancestor of either. Each is checked with real syscalls from the child.
- A forged-wire test: an agent-uid process attempts an sqlite write of a wire row. It must fail with
  EACCES, and `secret_get` stays refused. The test is `#[ignore]` until this lands, then mandatory.
- Every spawn site still goes through `child_command` (the existing guard test), and a spawned child
  reports its own node's uid (`base + 2 + slot`), gid `base + 1` and `CapEff == 0`; two agents get different uids, and neither can open the other's `/proc/<pid>/environ`, token file or `creds/<node>`.
- The seccomp filter refuses `setuid(0)`, `setuid(base+2)` and `setuid(<another project's base>)`
  from the engine.
- Script runs: a planted `usercustomize.py` or `.pth`, `~/.node_modules/x` or ancestor
  `node_modules/x` is not loaded.
- Migration: a pre-split data dir starts, is converted, and the board, agents and workspaces still
  work.
- The `uids_prove_isolation` gate is rewritten. "Child uid ≠ engine uid" now proves engine isolation
  only, not child-from-child, so `WHEEL_SCRIPT_EXEC=1` (isolated) must still refuse until per-node
  uids exist. "trusted" requires the uid split plus the checks above.

## Acceptance criteria 5–8 (PM, from adversary's run-verified 070 follow-up)

5. The engine runs with umask 077. `wheel.db`, `-wal` and `-shm` are explicitly 0600 and their directory
   0700. Script run dirs and files are given their 0755/0644 modes explicitly, never via umask. The
   engine refuses to start, with a named reason, if the project dir, the db or `scripts_dir` is owned by
   or writable by any agent uid or the agent group. This is checked at boot and in CI. (sdk-runtime; api creates the dirs
   with the right owners.)
6. No symlink is followed when the engine writes into an agent-owned dir (creds dirs, token files,
   workspaces, script-run inputs). Use `openat` with `O_NOFOLLOW` from a held directory fd, or write from
   a child already dropped to the agent uid. (sdk-runtime; sdk-harness for harness-written files.)
7. `fs.protected_hardlinks=1` is checked at engine start; the engine refuses to start without it.
   (sdk-runtime)
8. The engine stays non-dumpable, and its control socket stays 0600 and engine-owned.
   `WHEEL_ENGINE_SECRET` and the vault key never appear in an agent's env or in any agent-readable
   file. (sdk-runtime; api for the socket path and env handed over at spawn)

QA test: as an agent uid, `INSERT` into `node_tokens` and into `wires` fails with EACCES/EPERM, and no
forged token or wire resolves.

## Per-node uids (phase 2, same release batch; PM ruling)

One shared agent uid would let agent A read agent B's `/proc/<pid>/environ` (injected vault values), token
file and credential dirs, and so use B's wires. Morgan's rule that agents read secrets only through their
own wires needs per-node uids. Everything else (workspaces) stays shared through the project group.

| Id | Who |
|---|---|
| `base` (uid and gid) | the engine |
| gid `base + 1` | the project's agent group; no process runs with uid `base + 1` |
| uid `base + 2 + slot`, gid `base + 1`, slot 0..61 | each node that spawns children: agents, and script nodes for their runs. MCP and tool children run as their agent's uid |

- **Slot allocation.** The engine keeps an engine-owned `node_slots (node_id, slot)` table and allocates
  the lowest free slot on a node's first spawn. When slots run out, the spawn is refused with
  `uid_slots_exhausted`, naming the cap. It never falls back to sharing.
- **Slot reuse.** Deleting a node RETIRES its slot. Retired slots are recycled only by the host's
  root step at the next start of the project:
  1. remove `creds/<node>`;
  2. `lchown` anything else under `<data>` still owned by that uid to `base`, without following links;
  3. mark the slot free in the engine's `node_slots` through the same manifest exchange as migration.

  A new node therefore never inherits an old node's files. Retired slots count toward the cap until they
  are recycled.
- **Dirs.**
  - `creds/<node>` (HOME, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, token file) is 0700 and owned by the node's
    uid.
  - Shared workspaces are owned by the creating uid, group `base + 1`, mode 2770 (setgid). Children get
    umask 007 so group members can write.
- **Seccomp and `child_command`:** see Mechanism 2 and 3.
- **The script gate.** Runs now execute under the script node's own uid, so `uids_prove_isolation` can
  pass for real (child uid differs from the engine's and from every agent's). `WHEEL_SCRIPT_EXEC=1`
  (isolated) becomes meaningful, and the trusted vs isolated rulings still apply.
- **Single-uid wheeld.** It reports `isolation: shared_uid`, and trusted scripts refuse there.

Estimate: plus about one day on top of the shared-uid work, in the same range.

## Ownership and order

| Step | Who | Paths |
|---|---|---|
| S0 spike: Railway grants seccomp + ambient caps under the host's root (`capsh --print`, a test seccomp load) | api, using only access api already has | none |
| S1 drop in `child_command(program, run_as)`; uid block in kernel config; `isolation` on `/v1/engine` | sdk-core (spawn.rs, config.rs), reviewed by sdk-runtime | crates/wheel-kernel |
| S2 host: engine as `base` with ambient SETUID/SETGID + seccomp (block-range filter); `creds/`/`ws/` creation; migration and slot-recycle root step (manifest validation, O_NOFOLLOW, lchown); docker cap_add + profile | api (named editor of `crates/wheel-engine/src/host/**` for this task), reviewed by sdk-runtime | crates/wheel-engine/src/host |
| S3 engine: boot refusal, file modes, `node_slots` allocation/retire, `--migrate-uids` manifest, per-node dir creation via child, script run layout (`-I`, HOME), gate tests, floor feature `uid-split`, `uids_prove_isolation` rewrite | sdk-runtime | crates/wheel-engine (not host/), crates/wheeld, std-extensions supervisor |
| S4 harness: verify claude/codex run with HOME/config under `creds/` as the node's own uid; nothing writes under engine paths | sdk-harness | std-extensions harness |
| Review | adversary (070 conditions), QA (gate tests + process-backend integration) | |
| Release | PM batches it with other engine/host changes (board restart) | |

Base: origin/main 257b727a. Branches: `sdk-core/uid-split-drop`, `api/uid-split-host`,
`sdk-runtime/uid-split-engine`, stacked in that order and integrated by sdk as one range.

Estimate: S0 half a day. S1 half a day. S2 and S3 1.5–2 days each, in parallel after S1. Review and
QA 1 day. About 3–4 working days to a reviewed range, plus about 1 day for per-node uids if ruled in.

Trusted script mode and t31-park wait behind this. The rest of task 31 (inject) can still be reviewed
in parallel, but it means little until this lands.
